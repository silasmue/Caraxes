// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Can a compute channel run on page tables this process writes, take a replayable fault there,
//! and go on once the page is mapped? With an unmodified host driver, next to an unmodified
//! nvidia-uvm, through `/dev/leandro_uvm` (host-module/leandro_uvm).
//!
//! 1. nvidia-uvm: initialize without HMM, register the GPU; a helper channel on COPY3 for TLB
//!    invalidates;
//! 2. an externally owned, fault-capable VA space on our tables; a compute channel in it, its
//!    context buffers mapped with the module's PTEs, bound and scheduled;
//! 3. an inline write and a semaphore release by the compute front end;
//! 4. a shader that reads and writes mapped pages: no fault;
//! 5. a read of an unmapped page: fault, map, invalidate, acknowledge, the right value;
//! 6. the same read again: no fault;
//! 7. a write to an unmapped page;
//! 8. two pages in one launch, one of them without a page table;
//! 9. 64 pages one after the other, for the latency;
//! 10. only with `--stop-open`: a fault nobody repairs, ended by stopping the channel. That takes
//!     4 s, holds up the desktop and leaves Xid 109 and 31 in dmesg;
//! 11. a new channel: a mapped access and a repaired fault.
//!
//! With `--preempt`: does an open fault keep the graphics engine from other contexts? Steps 1 to 5,
//! then a neighbour: a second compute channel in an ordinary VA space of the RM's, which submits a
//! semaphore release every millisecond. Its latency for 300 ms
//!
//! 12. while our channel is idle;
//! 13. while a fault of ours is open, in the default preemption mode;
//! 14. the same with a channel in compute-instruction-level preemption (CILP).
//!
//! The fault is repaired after these 300 ms on every path; the RM would end the channel after 4.3 s.
//! The desktop may stand still for as long as a fault is open.
//!
//! What faults replayably: accesses of the shader cores (SM and TEX: loads, stores, atomics) and of
//! GCC (instructions, constants). The front end's inline write, the QMD fetch, host methods and copy
//! engines do not; steps 5 to 11 therefore launch a shader. An inline write to an unmapped page
//! would end the channel (Xid 31), so the probe never tries one.
//!
//! It allocates 16 MiB of VRAM and one graphics context (`--preempt`: two), needs CAP_SYS_ADMIN (two
//! root handovers, one admin channel, one LUVM_ATTACH), and frees everything. It does nothing without
//! `--go` and ends itself after 30 s; the module then cleans up behind it.
//!
//! Run: uvm-probe --go [--preempt | --stop-open]   (`sudo setcap cap_sys_admin+p` on the binary first)

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use nvrm_abi::nvgpu::{nvos32_attr, nvos46_flags};
use nvrm_abi::sys;
use vfio_user_nvgpu::hostabi::{self, ChannelAllocParams};
use vfio_user_nvgpu::hostmem::{HostMemory, Window};
use vfio_user_nvgpu::preempt::{self, CtxswHost};
use vfio_user_nvgpu::privilege::Privilege;

const MIB: u64 = 1 << 20;
const PAGE: u64 = 4096;
const SIZE: u64 = 16 * MIB;

const GPFIFO_CLASS: u32 = 0xC46F;
const COPY_CLASS: u32 = 0xC5B5;
const COMPUTE_CLASS: u32 = 0xC5C0;
const ENGINE_GRAPHICS: u32 = 1;
const ENGINE_COPY3: u32 = 0x0C;
const CMD_SET_PAGE_DIRECTORY: u32 = 0x0080_1813;
const CMD_GPFIFO_SCHEDULE: u32 = 0xA06F_0103;
const CMD_GET_WORK_SUBMIT_TOKEN: u32 = 0xC36F_0108;
const CMD_GET_CTX_BUFFER_SIZE: u32 = 0x2080_1218;
const SETPD_ALL_CHANNELS: u32 = 1 << 3;
const VAS_EXTERNALLY_OWNED: u32 = 1 << 3;
const VAS_ENABLE_PAGE_FAULTING: u32 = 1 << 6;
const DOORBELL: usize = 0x90;
const USERD_GP_PUT: u64 = 0x8C;
const RING: u32 = 512;
const TIMEOUT: Duration = Duration::from_secs(2);
/// How long the neighbour is watched. A fault next to it is open for less than 300 ms, repair included.
const WINDOW: Duration = Duration::from_millis(298);
const BEAT: Duration = Duration::from_millis(1);

// The VRAM object. Each tree is PD3, PD2, PD1, PD0, then page tables.
const HELPER_TREE: u64 = 0;
const HELPER_WORK: u64 = 0x1_0000;
const TREE: u64 = MIB;
const TABLES: u64 = TREE + 0x4000;
const TABLES_END: u64 = 4 * MIB;
/// 2 MiB, mapped as one piece at `GVA`: a channel's pages, the shader, constants, QMDs.
const WORK: u64 = 4 * MIB;
const WORK_STEP: u64 = 0x8_0000; // per channel
const DATA: u64 = 8 * MIB;
const SCRATCH: u64 = 12 * MIB;
/// The neighbour's 2 MiB, mapped by the RM at `NEIGHBOUR_VA` of its own VA space.
const NEIGHBOUR: u64 = 14 * MIB;
const NEIGHBOUR_VA: u64 = 0x10_0000_0000;

// A channel's pages, from its base.
const GPFIFO: u64 = 0;
const PUSH: u64 = 0x1000;
const SEM: u64 = 0x2000;
const USERD: u64 = 0x3000;
const OUT: u64 = 0x4000;
const CONSTS: u64 = 0x5000; // 16 x 512 bytes
const QMDS: u64 = 0x7000; // 16 x 256 bytes
const PROGRAM: u64 = 0x1_0000;
const NEIGHBOUR_PUSH: u64 = 0x1_0000; // one per ring entry

const HELPER_VA: u64 = 0x20_0000;
/// Below 2^40: the context's address keeps no more bits (own-tables-probe.rs).
const GVA: u64 = 0x20_0000_0000;
const HUGE: u64 = 2 * MIB;
/// 2 MiB with an empty page table, and 2 MiB with none.
const FAULT_VA: u64 = GVA + HUGE;
const HOLE_VA: u64 = GVA + 2 * HUGE;
/// The context buffers: from this 2 MiB slot to the end of the 512 MiB that PD0 covers.
const FIRST_CTX_SLOT: u64 = 16;
const SLOTS: u64 = 256;

/// `touch(a, b, out, mode, value)`: r = 0; if mode & 1, r = *a; if mode & 2, *b = value; *out = r;
/// membar.sys. All 32-bit, volatile. Made with `ptxas -arch=sm_75 -O3` (13.5.79) from
///
/// ```text
/// .version 7.5  .target sm_75  .address_size 64
/// .visible .entry touch(.param .u64 a, .param .u64 b, .param .u64 out, .param .u32 mode, .param .u32 value)
/// { .reg .pred %p<3>; .reg .b32 %r<8>; .reg .b64 %rd<6>;
///   ld.param.u64 %rd1, [a]; ld.param.u64 %rd2, [b]; ld.param.u64 %rd3, [out];
///   ld.param.u32 %r1, [mode]; ld.param.u32 %r2, [value]; mov.u32 %r3, 0;
///   and.b32 %r4, %r1, 1; setp.eq.u32 %p1, %r4, 0; @%p1 bra NOREAD;
///   ld.volatile.global.u32 %r3, [%rd1];
/// NOREAD: and.b32 %r5, %r1, 2; setp.eq.u32 %p2, %r5, 0; @%p2 bra NOWRITE;
///   st.volatile.global.u32 [%rd2], %r2;
/// NOWRITE: st.volatile.global.u32 [%rd3], %r3; membar.sys; ret; }
/// ```
///
/// The parameters are at 0x160 of constant buffer 0. No stack, no shared memory, 10 registers.
#[rustfmt::skip]
const TOUCH: [u32; 96] = [
    0xff017624, 0x00000a00, 0x078e00ff, 0x000fe400, // IMAD.MOV.U32 R1, RZ, RZ, c[0x0][0x28]
    0xff007624, 0x00005e00, 0x078e00ff, 0x000fca00, // IMAD.MOV.U32 R0, RZ, RZ, c[0x0][0x178]
    0x00007804, 0x00000003, 0x00000000, 0x000fe400, // R2P PR, R0, 0x3
    0x00007202, 0x000000ff, 0x00000f00, 0x000fd400, // MOV R0, RZ
    0xff020624, 0x00005800, 0x078e00ff, 0x000fe200, // @P0 IMAD.MOV.U32 R2, RZ, RZ, c[0x0][0x160]
    0x00030a02, 0x00005900, 0x00000f00, 0x000fd000, // @P0 MOV R3, c[0x0][0x164]
    0x02000381, 0x00000000, 0x001f6900, 0x000ea200, // @P0 LDG.E.STRONG.SYS R0, [R2]
    0xff071624, 0x00005f00, 0x078e00ff, 0x000fe200, // @P1 IMAD.MOV.U32 R7, RZ, RZ, c[0x0][0x17c]
    0x00041a02, 0x00005a00, 0x00000f00, 0x000fe200, // @P1 MOV R4, c[0x0][0x168]
    0x00047ab9, 0x00005c00, 0x00000a00, 0x000fe200, // ULDC.64 UR4, c[0x0][0x170]
    0x00051a02, 0x00005b00, 0x00000f00, 0x000fd000, // @P1 MOV R5, c[0x0][0x16c]
    0x04001386, 0x00000007, 0x00116900, 0x0001e800, // @P1 STG.E.STRONG.SYS [R4], R7
    0xff007986, 0x00000000, 0x0c116904, 0x0041e200, // STG.E.STRONG.SYS [UR4], R0
    0x00007992, 0x00000000, 0x00003000, 0x000fea00, // MEMBAR.SC.SYS
    0x000079ab, 0x00000000, 0x00000000, 0x000fc000, // ERRBAR
    0xff00798f, 0x00000000, 0x02000000, 0x000fca00, // CCTL.IVALL
    0x0000794d, 0x00000000, 0x03800000, 0x000fea00, // EXIT
    0x00007947, 0xfffffff0, 0x0383ffff, 0x000fc000, // BRA .
    0x00007918, 0x00000000, 0x00000000, 0x000fc000, // NOP, to the end
    0x00007918, 0x00000000, 0x00000000, 0x000fc000,
    0x00007918, 0x00000000, 0x00000000, 0x000fc000,
    0x00007918, 0x00000000, 0x00000000, 0x000fc000,
    0x00007918, 0x00000000, 0x00000000, 0x000fc000,
    0x00007918, 0x00000000, 0x00000000, 0x000fc000,
];
const READ: u32 = 1;
const WRITE: u32 = 2;

// ---- /dev/leandro_uvm (host-module/leandro_uvm/leandro_uvm.h) and /dev/nvidia-uvm

#[repr(C)]
#[derive(Default)]
struct Attach {
    gpu_uuid: [u8; 16],
    h_client: u32,
    h_vaspace: u32,
    uvm_fd: i32,
    event_fd: i32,
    timeout_ms: u32,
    big_page_size: u32,
    rm_status: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Resource {
    size: u64,
    align: u64,
    page_size: u32,
    rm_id: u32,
    sysmem: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Default)]
struct Retain {
    h_channel: u32,
    channel: u32,
    engine: u32,
    runlist: u32,
    chid: u32,
    tsg: u32,
    subctx: u32,
    sysmem: u32,
    instance: u64,
    clear_faulted_token: u32,
    resources: u32,
    rm_status: u32,
    reserved: u32,
    resource: [Resource; 14],
}

#[repr(C)]
#[derive(Default)]
struct Ptes {
    channel: u32,
    resource: u32,
    offset: u64,
    ptes: u64,
    bytes: u32,
    count: u32,
    remaining: u64,
    pte_size: u32,
    rm_status: u32,
}

#[repr(C)]
#[derive(Default)]
struct Bind {
    channel: u32,
    count: u32,
    va: [u64; 14],
    rm_status: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Default)]
struct Stop {
    channel: u32,
    immediate: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Stats {
    faults: u64,
    repeats: u64,
    dropped: u64,
    late: u64,
    missed: u64,
    open: u32,
    timeouts: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Fault {
    id: u32,
    channel: u32,
    va: u64,
    gpu_ns: u64,
    host_ns: u64,
    kind: u8,
    access: u8,
    flags: u8,
    gpc: u8,
    client: u16,
    veid: u16,
    repeats: u32,
    accesses: u32,
}

const ACCESS_READ: u8 = 1;
const ACCESS_WRITE: u8 = 2;
const F_REPLAYABLE: u8 = 1;

impl Fault {
    fn describe(&self) -> String {
        let kind = ["PDE", "PTE", "ATOMIC", "WRITE", "READ"].get(usize::from(self.kind)).copied().unwrap_or("FATAL");
        let access = ["prefetch", "read", "write", "weak atomic", "atomic"].get(usize::from(self.access)).copied();
        let replayable = if self.flags & F_REPLAYABLE != 0 { "replayable" } else { "NOT replayable" };
        format!(
            "{} at {:#x}: {kind}, {replayable}, GPC {} client {:#x} VEID {}",
            access.unwrap_or("access"),
            self.va,
            self.gpc,
            self.client,
            self.veid
        )
    }
}

const fn ioc(dir: u64, nr: u64, size: usize) -> u64 {
    dir << 30 | (size as u64) << 16 | (b'L' as u64) << 8 | nr
}
const ATTACH: u64 = ioc(3, 0xF0, size_of::<Attach>());
const RETAIN: u64 = ioc(3, 0xF1, size_of::<Retain>());
const PTES: u64 = ioc(3, 0xF2, size_of::<Ptes>());
const BIND: u64 = ioc(3, 0xF3, size_of::<Bind>());
const STOP: u64 = ioc(1, 0xF4, size_of::<Stop>());
const RELEASE: u64 = ioc(1, 0xF5, 4);
const ACK: u64 = ioc(1, 0xF6, 4);
const STATS: u64 = ioc(2, 0xF7, size_of::<Stats>());

const UVM_INITIALIZE: u64 = 0x3000_0001;
const UVM_INIT_FLAGS_DISABLE_HMM: u64 = 1;
const UVM_REGISTER_GPU: u64 = 37;

#[repr(C)]
struct UvmInitialize {
    flags: u64,
    rm_status: u32,
}

#[repr(C)]
struct UvmRegisterGpu {
    gpu_uuid: [u8; 16],
    numa_enabled: u8,
    numa_node_id: i32,
    rm_ctrl_fd: i32,
    h_client: u32,
    h_smc_part_ref: u32,
    rm_status: u32,
}

fn ioctl<T>(f: &File, cmd: u64, arg: &mut T) -> std::io::Result<()> {
    // SAFETY: `T` is the plain-data block of `cmd`, whose size is part of the LUVM numbers.
    if unsafe { libc::ioctl(f.as_raw_fd(), cmd as _, arg as *mut T) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn now_ns() -> u64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: a valid timespec to fill.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

fn open_uvm(uuid: [u8; 16]) -> Result<File> {
    let f = OpenOptions::new().read(true).write(true).open("/dev/nvidia-uvm").context("/dev/nvidia-uvm")?;
    let mut i = UvmInitialize { flags: UVM_INIT_FLAGS_DISABLE_HMM, rm_status: 0 };
    ioctl(&f, UVM_INITIALIZE, &mut i).context("UVM_INITIALIZE")?;
    ensure!(i.rm_status == 0, "UVM_INITIALIZE: {:#x}", i.rm_status);
    let mut r = UvmRegisterGpu {
        gpu_uuid: uuid,
        numa_enabled: 0,
        numa_node_id: -1,
        rm_ctrl_fd: -1,
        h_client: 0,
        h_smc_part_ref: 0,
        rm_status: 0,
    };
    ioctl(&f, UVM_REGISTER_GPU, &mut r).context("UVM_REGISTER_GPU")?;
    ensure!(r.rm_status == 0, "UVM_REGISTER_GPU: {:#x}", r.rm_status);
    Ok(f)
}

struct Luvm {
    f: File,
    event: OwnedFd,
}

impl Luvm {
    fn open() -> Result<Self> {
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/leandro_uvm")
            .context("/dev/leandro_uvm (is host-module/leandro_uvm loaded?)")?;
        // SAFETY: a plain syscall; the result is checked before it is owned.
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        ensure!(fd >= 0, "eventfd: {}", std::io::Error::last_os_error());
        // SAFETY: `fd` is new and owned by nobody else.
        Ok(Luvm { f, event: unsafe { OwnedFd::from_raw_fd(fd) } })
    }

    /// The faults waiting, without blocking.
    fn faults(&self) -> Result<Vec<Fault>> {
        let mut buf = [Fault::default(); 8];
        // SAFETY: `buf` is plain data of exactly this size.
        let n = unsafe { libc::read(self.f.as_raw_fd(), buf.as_mut_ptr().cast(), size_of_val(&buf)) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            ensure!(e.kind() == std::io::ErrorKind::WouldBlock, "read of the faults: {e}");
            return Ok(Vec::new());
        }
        Ok(buf[..n as usize / size_of::<Fault>()].to_vec())
    }

    /// Sleep until the eventfd announces a fault, at most 1 ms.
    fn wait(&self) {
        let mut p = libc::pollfd { fd: self.event.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let mut count = 0u64;
        // SAFETY: one valid pollfd, and an 8-byte buffer for the eventfd's count.
        unsafe {
            if libc::poll(&mut p, 1, 1) > 0 {
                libc::read(p.fd, (&mut count as *mut u64).cast(), 8);
            }
        }
    }

    fn ack(&self, f: &Fault) -> Result<()> {
        ioctl(&self.f, ACK, &mut f.id.clone()).with_context(|| format!("LUVM_ACK of {:#x}", f.va))
    }

    fn stats(&self) -> Result<Stats> {
        let mut s = Stats::default();
        ioctl(&self.f, STATS, &mut s).context("LUVM_STATS")?;
        Ok(s)
    }
}

// ---- VRAM, page tables, channels

fn as_bytes<T>(p: &mut T) -> &mut [u8] {
    // SAFETY: plain-data RM parameter structs viewed as bytes for the raw escapes.
    unsafe { std::slice::from_raw_parts_mut(p as *mut T as *mut u8, size_of::<T>()) }
}

fn pde(pa: u64) -> u64 {
    1 << 1 | (pa >> 12) << 8
}

fn pte(pa: u64) -> u64 {
    1 | (pa >> 12) << 8 | 0x06 << 56
}

fn inc(subch: u32, method: u32, count: u32) -> u32 {
    1 << 29 | count << 16 | subch << 13 | method >> 2
}

fn non_inc(subch: u32, method: u32, count: u32) -> u32 {
    3 << 29 | count << 16 | subch << 13 | method >> 2
}

struct Vram {
    handle: u32,
    pa: u64,
    w: Window,
}

impl Vram {
    fn new(hm: &mut HostMemory) -> Result<Self> {
        let mut p = sys::NV_MEMORY_ALLOCATION_PARAMS {
            owner: u32::from_le_bytes(*b"cara"),
            type_: sys::NVOS32_TYPE_IMAGE,
            attr: nvos32_attr::LOCATION.set(sys::NVOS32_ATTR_LOCATION_VIDMEM)
                | nvos32_attr::PHYSICALITY.set(sys::NVOS32_ATTR_PHYSICALITY_CONTIGUOUS)
                | nvos32_attr::PAGE_SIZE.set(sys::NVOS32_ATTR_PAGE_SIZE_HUGE),
            attr2: 1 << 20, // NVOS32_ATTR2_PAGE_SIZE_HUGE_2MB
            size: SIZE,
            ..Default::default()
        };
        let device = hm.device();
        let handle = hm
            .alloc_object(device, 0x40, as_bytes(&mut p), "probe-vram")
            .map_err(|st| anyhow!("VRAM: {st:#x}"))?;
        let w = hm.map_object(handle, 0, SIZE as usize).map_err(|st| anyhow!("BAR1 window: {st:#x}"))?;
        w.fill_zero(0, SIZE as usize);
        Ok(Vram { handle, pa: p.offset, w })
    }

    fn w32(&self, off: u64, v: &[u32]) {
        let bytes: Vec<u8> = v.iter().flat_map(|w| w.to_le_bytes()).collect();
        self.w.write(off, &bytes);
    }

    fn w64(&self, off: u64, v: u64) {
        self.w.write(off, &v.to_le_bytes());
    }

    fn r32(&self, off: u64) -> u32 {
        let mut b = [0; 4];
        self.w.read(off, &mut b);
        u32::from_le_bytes(b)
    }

    /// The upper levels of the tree at `tree`, for the 512 MiB around `va`.
    fn build(&self, tree: u64, va: u64) {
        self.w64(tree, pde(self.pa + tree + PAGE));
        self.w64(tree + PAGE + 8 * ((va >> 38) & 0x1FF), pde(self.pa + tree + 2 * PAGE));
        self.w64(tree + 2 * PAGE + 8 * ((va >> 29) & 0x1FF), pde(self.pa + tree + 3 * PAGE));
    }

    /// The table of 4 KiB pages (or, `big`, of 64 KiB ones) at `table` serves the 2 MiB at `va`.
    fn set_table(&self, tree: u64, va: u64, table: u64, big: bool) {
        let pd0 = tree + 3 * PAGE + 16 * ((va >> 21) & 0xFF);
        if big {
            self.w64(pd0, 1 << 1 | (self.pa + table) >> 4);
        } else {
            self.w64(pd0 + 8, pde(self.pa + table));
        }
    }
}

/// A channel whose pages lie at `base` in the VRAM object and at `va` in its VA space.
struct Channel {
    base: u64,
    va: u64,
    /// The first of `pushes` slots of 512 bytes, used in turn.
    push: u64,
    pushes: u32,
    handle: u32,
    tsg: u32,
    token: u32,
    put: u32,
    seq: u32,
}

impl Channel {
    fn new(hm: &mut HostMemory, v: &Vram, vas: u32, engine: u32, base: u64, va: u64, admin: bool) -> Result<Self> {
        let device = hm.device();
        let mut tp = hostabi::current().tsg_params(vas, engine);
        let tsg = hm
            .alloc_object(device, sys::KEPLER_CHANNEL_GROUP_A, &mut tp, "probe-tsg")
            .map_err(|st| anyhow!("TSG: {st:#x}"))?;
        let mut cp = ChannelAllocParams {
            gpFifoOffset: va + GPFIFO,
            gpFifoEntries: RING,
            ..Default::default()
        };
        cp.hUserdMemory[0] = v.handle;
        cp.userdOffset[0] = base + USERD;
        let r = if admin {
            hm.alloc_object_admin(tsg, GPFIFO_CLASS, as_bytes(&mut cp), "probe-channel")
        } else {
            hm.alloc_object(tsg, GPFIFO_CLASS, as_bytes(&mut cp), "probe-channel")
        };
        let handle = r.map_err(|st| anyhow!("channel: {st:#x}"))?;
        Ok(Channel { base, va, push: PUSH, pushes: 8, handle, tsg, token: 0, put: 0, seq: 0 })
    }

    fn schedule(&mut self, hm: &HostMemory) -> Result<()> {
        let st = hm.control(self.handle, CMD_GPFIFO_SCHEDULE, &mut [1, 0, 0]);
        ensure!(st == 0, "GPFIFO_SCHEDULE: {st:#x}");
        let mut tok = [0; 4];
        let st = hm.control(self.handle, CMD_GET_WORK_SUBMIT_TOKEN, &mut tok);
        ensure!(st == 0, "GET_WORK_SUBMIT_TOKEN: {st:#x}");
        self.token = u32::from_le_bytes(tok);
        Ok(())
    }

    /// The semaphore's address in the channel's VA space, and the payload of the next push.
    fn next(&mut self) -> (u64, u32) {
        self.seq += 1;
        (self.va + SEM, self.seq)
    }

    /// Submit `words`, which release `self.seq`.
    fn submit(&mut self, v: &Vram, ring: &dyn Fn(u32), words: &[u32]) {
        assert!(words.len() <= 128);
        let slot = self.push + u64::from(self.put % self.pushes) * 512;
        v.w32(self.base + slot, words);
        let entry = (self.va + slot) & 0xFF_FFFF_FFFC | (words.len() as u64) << 42;
        v.w64(self.base + GPFIFO + 8 * u64::from(self.put % RING), entry);
        self.put = (self.put + 1) % RING;
        v.w32(self.base + USERD + USERD_GP_PUT, &[self.put]);
        v.w.flush();
        ring(self.token);
    }

    fn done(&self, v: &Vram) -> bool {
        v.r32(self.base + SEM) == self.seq
    }

    fn run(&mut self, v: &Vram, ring: &dyn Fn(u32), words: &[u32]) -> Result<Duration> {
        let t = Instant::now();
        self.submit(v, ring, words);
        while !self.done(v) {
            if t.elapsed() > Duration::from_millis(500) {
                bail!("push {} not done in 500 ms (semaphore {})", self.seq, v.r32(self.base + SEM));
            }
        }
        Ok(t.elapsed())
    }
}

/// Every TLB entry of the VA space rooted at `pdb`, no replay (invalidate.rs).
fn invalidate(ch: &mut Channel, v: &Vram, ring: &dyn Fn(u32), pdb: u64) -> Result<Duration> {
    let (sem, seq) = ch.next();
    let pdb = pdb >> 12;
    let p = [
        inc(0, 0x28, 4),
        1 << 11,
        0,
        (pdb as u32) << 12 | 1 << 5,
        9 << 27 | (pdb >> 20) as u32 & 0x7FF_FFFF,
        inc(0, 0x5C, 5), // host semaphore release
        sem as u32,
        (sem >> 32) as u32,
        seq,
        0,
        1,
    ];
    ch.run(v, ring, &p).context("TLB invalidate")
}

/// A semaphore release by the compute front end, not by the host unit: it needs the context on the
/// graphics engine.
fn release(sem: u64, seq: u32) -> [u32; 5] {
    [inc(1, 0x1B00, 4), (sem >> 32) as u32, sem as u32, seq, 1 << 28]
}

fn vaspace(hm: &mut HostMemory, flags: u32, size: u64) -> Result<u32> {
    let mut vp = sys::NV_VASPACE_ALLOCATION_PARAMETERS {
        flags,
        vaSize: size,
        bigPageSize: 64 * 1024,
        ..Default::default()
    };
    let device = hm.device();
    hm.alloc_object(device, sys::FERMI_VASPACE_A, as_bytes(&mut vp), "probe-vaspace")
        .map_err(|st| anyhow!("VA space with flags {flags:#x}: {st:#x}"))
}

fn set_root(hm: &HostMemory, vas: u32, pa: u64) -> Result<()> {
    let mut sp = [0u8; 32];
    sp[0..8].copy_from_slice(&pa.to_le_bytes());
    sp[8..12].copy_from_slice(&1u32.to_le_bytes());
    sp[12..16].copy_from_slice(&SETPD_ALL_CHANNELS.to_le_bytes());
    sp[16..20].copy_from_slice(&vas.to_le_bytes());
    sp[24..28].copy_from_slice(&1u32.to_le_bytes());
    let st = hm.control_admin(hm.device(), CMD_SET_PAGE_DIRECTORY, &mut sp)?;
    ensure!(st == 0, "SET_PAGE_DIRECTORY: {st:#x}");
    Ok(())
}

/// Set bits `hi:lo` of a QMD.
fn field(q: &mut [u32; 64], hi: usize, lo: usize, v: u32) {
    assert!(hi / 32 == lo / 32 && (hi - lo == 31 || v >> (hi - lo + 1) == 0));
    q[lo / 32] |= v << (lo % 32);
}

/// One thread of the shader at `program`: QMD V02_02 (NVIDIA open-gpu-doc clc3c0qmd.h; the choice of
/// fields as in Mesa's nak/qmd.rs for Turing).
fn qmd(program: u64, consts: u64, sem: u64, payload: u32) -> [u32; 64] {
    let mut q = [0; 64];
    for (hi, lo, v) in [
        (579, 576, 2),                             // QMD_VERSION
        (583, 580, 2),                             // QMD_MAJOR_VERSION
        (134, 134, 1),                             // SM_GLOBAL_CACHING_ENABLE
        (138, 138, 1),                             // SEMAPHORE_RELEASE_ENABLE0
        (189, 189, 1),                             // INVALIDATE_SHADER_DATA_CACHE
        (190, 190, 1),                             // INVALIDATE_INSTRUCTION_CACHE
        (191, 191, 1),                             // INVALIDATE_SHADER_CONSTANT_CACHE
        (366, 366, 1),                             // RELEASE_MEMBAR_TYPE_FE_SYSMEMBAR
        (369, 368, 1),                             // CWD_MEMBAR_TYPE_L1_SYSMEMBAR
        (378, 378, 1),                             // API_VISIBLE_CALL_LIMIT_NO_CHECK
        (415, 384, 1),                             // CTA_RASTER_WIDTH
        (431, 416, 1),                             // CTA_RASTER_HEIGHT
        (463, 448, 1),                             // CTA_RASTER_DEPTH
        (568, 562, 9),                             // MIN_SM_CONFIG_SHARED_MEM_SIZE: 32 KiB
        (575, 569, 17),                            // MAX_SM_CONFIG_SHARED_MEM_SIZE: 64 KiB
        (607, 592, 1),                             // CTA_THREAD_DIMENSION0
        (623, 608, 1),                             // CTA_THREAD_DIMENSION1
        (639, 624, 1),                             // CTA_THREAD_DIMENSION2
        (640, 640, 1),                             // CONSTANT_BUFFER_VALID(0)
        (656, 648, 10),                            // REGISTER_COUNT_V
        (663, 657, 9),                             // TARGET_SM_CONFIG_SHARED_MEM_SIZE
        (767, 736, sem as u32),                    // RELEASE0_ADDRESS_LOWER
        (775, 768, (sem >> 32) as u32),            // RELEASE0_ADDRESS_UPPER
        (799, 799, 1),                             // RELEASE0_STRUCTURE_SIZE_ONE_WORD
        (831, 800, payload),                       // RELEASE0_PAYLOAD
        (1055, 1024, consts as u32),               // CONSTANT_BUFFER_ADDR_LOWER(0)
        (1072, 1056, (consts >> 32) as u32),       // CONSTANT_BUFFER_ADDR_UPPER(0)
        (1074, 1074, 1),                           // CONSTANT_BUFFER_INVALIDATE(0)
        (1087, 1075, 0x180 >> 4),                  // CONSTANT_BUFFER_SIZE_SHIFTED4(0)
        (1567, 1536, program as u32),              // PROGRAM_ADDRESS_LOWER
        (1584, 1568, (program >> 32) as u32),      // PROGRAM_ADDRESS_UPPER
    ] {
        field(&mut q, hi, lo, v);
    }
    q
}

// ---- the probe

/// How a launch that faulted went. Times in ns.
#[derive(Default)]
struct Served {
    faults: Vec<Fault>,
    /// From the first packet to our read of it, to the acknowledge, to the shader's end.
    seen: u64,
    acked: u64,
    done: u64,
}

struct Rig<'a> {
    v: &'a Vram,
    ring: &'a dyn Fn(u32),
    luvm: Luvm,
    helper: Channel,
    vas: u32,
    /// Next free page table and context buffer slot.
    table: u64,
    slot: u64,
    ch: Option<(Channel, u32)>,
    /// Faults read and not acknowledged, and faults on pages already mapped.
    open: Vec<Fault>,
    stale: u32,
}

impl Rig<'_> {
    fn flush(&mut self) -> Result<Duration> {
        self.v.w.flush();
        invalidate(&mut self.helper, self.v, self.ring, self.v.pa + TREE)
    }

    fn new_table(&mut self) -> Result<u64> {
        ensure!(self.table < TABLES_END, "out of page tables");
        self.table += PAGE;
        Ok(self.table - PAGE)
    }

    /// Map the 4 KiB page at `va`, with a new page table if its 2 MiB have none.
    fn map(&mut self, va: u64, pa: u64) -> Result<()> {
        let pd0 = TREE + 3 * PAGE + 16 * ((va >> 21) & 0xFF) + 8;
        let mut table = u64::from(self.v.r32(pd0)) | u64::from(self.v.r32(pd0 + 4)) << 32;
        if table == 0 {
            let t = self.new_table()?;
            self.v.w64(t + 8 * ((va >> 12) & 0x1FF), pte(pa));
            self.v.w.flush();
            self.v.set_table(TREE, va, t, false);
        } else {
            table = ((table >> 8) << 12) - self.v.pa;
            self.v.w64(table + 8 * ((va >> 12) & 0x1FF), pte(pa));
        }
        self.flush()?;
        Ok(())
    }

    /// Map context buffer `i` of channel `id` with the RM's PTEs. Returns its VA.
    fn map_context(&mut self, id: u32, i: usize, r: &Resource) -> Result<u64> {
        let align = r.align.div_ceil(HUGE);
        let first = self.slot.next_multiple_of(align);
        let slots = r.size.div_ceil(HUGE);
        ensure!(first + slots <= SLOTS, "no room for context buffer {i} ({:#x} bytes)", r.size);
        self.slot = first + slots;
        let page = u64::from(r.page_size);
        let per_table = HUGE / page;
        let (mut n, mut table) = (0u64, 0);
        loop {
            let mut buf = vec![0u8; 64 * 1024];
            let mut a = Ptes {
                channel: id,
                resource: i as u32,
                offset: n * page,
                ptes: buf.as_mut_ptr() as u64,
                bytes: buf.len() as u32,
                ..Default::default()
            };
            ioctl(&self.luvm.f, PTES, &mut a).with_context(|| format!("LUVM_PTES of buffer {i}: {:#x}", a.rm_status))?;
            ensure!(a.pte_size == if page == HUGE { 16 } else { 8 }, "PTEs of {} bytes for {page:#x} pages", a.pte_size);
            for e in buf[..(a.count * a.pte_size) as usize].chunks_exact(a.pte_size as usize) {
                let va = GVA + first * HUGE + n * page;
                if page == HUGE {
                    self.v.w.write(TREE + 3 * PAGE + 16 * ((va >> 21) & 0xFF), e);
                } else {
                    if n % per_table == 0 {
                        table = self.new_table()?;
                        self.v.set_table(TREE, va, table, page != PAGE);
                    }
                    self.v.w.write(table + 8 * (n % per_table), e);
                }
                n += 1;
            }
            if a.remaining == 0 {
                break;
            }
            ensure!(a.count > 0, "LUVM_PTES makes no progress");
        }
        ensure!(n * page == r.size, "{n} PTEs for a buffer of {:#x} bytes", r.size);
        Ok(GVA + first * HUGE)
    }

    /// A compute channel in the VA space, `n`th of this run, bound and scheduled; `cilp`: with
    /// compute-instruction-level preemption.
    fn open_channel(&mut self, hm: &mut HostMemory, n: u64, cilp: bool) -> Result<String> {
        let (base, va) = (WORK + n * WORK_STEP, GVA + n * WORK_STEP);
        let ch = Channel::new(hm, self.v, self.vas, ENGINE_GRAPHICS, base, va, false)?;
        hm.alloc_engine_object(ch.handle, COMPUTE_CLASS, &[], "probe-compute")
            .map_err(|st| anyhow!("compute object: {st:#x}"))?;
        let mut r = Retain { h_channel: ch.handle, ..Default::default() };
        ioctl(&self.luvm.f, RETAIN, &mut r).with_context(|| format!("LUVM_RETAIN: {:#x}", r.rm_status))?;
        let id = r.channel;
        let (handle, tsg) = (ch.handle, ch.tsg);
        self.ch = Some((ch, id));
        let mut b = Bind { channel: id, count: r.resources, ..Default::default() };
        let mut bytes = 0;
        for (i, res) in r.resource[..r.resources as usize].iter().enumerate() {
            b.va[i] = self.map_context(id, i, res)?;
            bytes += res.size;
        }
        self.flush()?;
        ioctl(&self.luvm.f, BIND, &mut b).with_context(|| format!("LUVM_BIND: {:#x}", b.rm_status))?;
        self.ch.as_mut().expect("just set").0.schedule(hm)?;
        let mut text = format!(
            "channel {}:{} TSG {} VEID {}, instance {:#x}; {} context buffers, {} KiB",
            r.runlist, r.chid, r.tsg, r.subctx as i32, r.instance, r.resources, bytes / 1024
        );
        if cilp {
            let before = context_size(hm, handle);
            set_cilp(hm, handle, tsg)?;
            text += &format!(" (with alignment: {before}, in CILP {})", context_size(hm, handle));
        }
        Ok(text)
    }

    /// Stop the channel, let the module and the RM free it.
    fn close_channel(&mut self, hm: &mut HostMemory, immediate: bool) -> Result<Duration> {
        let Some((ch, id)) = self.ch.take() else { return Ok(Duration::ZERO) };
        let t = Instant::now();
        ioctl(&self.luvm.f, STOP, &mut Stop { channel: id, immediate: immediate.into() }).context("LUVM_STOP")?;
        let took = t.elapsed();
        self.open.clear();
        ioctl(&self.luvm.f, RELEASE, &mut { id }).context("LUVM_RELEASE")?;
        for h in [ch.handle, ch.tsg] {
            hm.free_object(h).map_err(|st| anyhow!("free {h:#x}: {st:#x}"))?;
        }
        Ok(took)
    }

    fn channel(&mut self) -> &mut Channel {
        &mut self.ch.as_mut().expect("a channel").0
    }

    /// Bind the compute class, then an inline write and a semaphore release by its front end.
    fn front_end(&mut self, value: u32) -> Result<Duration> {
        let (v, ring) = (self.v, self.ring);
        let ch = self.channel();
        let out = ch.va + OUT;
        let (sem, seq) = ch.next();
        let mut p = vec![
            inc(1, 0, 1),
            COMPUTE_CLASS,
            inc(1, 0x2A0, 2), // SET_SHADER_SHARED_MEMORY_WINDOW_A/B
            0,
            0xFE00_0000,
            inc(1, 0x7B0, 2), // SET_SHADER_LOCAL_MEMORY_WINDOW_A/B
            0,
            0xFF00_0000,
            inc(1, 0x180, 4), // LINE_LENGTH_IN, LINE_COUNT, OFFSET_OUT
            4,
            1,
            (out >> 32) as u32,
            out as u32,
            inc(1, 0x1B0, 1), // LAUNCH_DMA: pitch, flush
            1 | 1 << 4,
            non_inc(1, 0x1B4, 1),
            value,
        ];
        p.extend(release(sem, seq));
        let t = ch.run(v, ring, &p).context("compute front end")?;
        let got = v.r32(ch.base + OUT);
        ensure!(got == value, "the inline write left {got:#x}, not {value:#x}");
        Ok(t)
    }

    /// Launch `touch`; its QMD releases the semaphore when the shader has ended.
    fn launch(&mut self, mode: u32, a: u64, b: u64, value: u32) {
        let (v, ring) = (self.v, self.ring);
        let ch = self.channel();
        let (sem, seq) = ch.next();
        let consts = CONSTS + u64::from(seq % 16) * 512;
        let at = QMDS + u64::from(seq % 16) * 256;
        let out = ch.va + OUT;
        v.w32(ch.base + OUT, &[!0]);
        let params = [a as u32, (a >> 32) as u32, b as u32, (b >> 32) as u32, out as u32, (out >> 32) as u32, mode, value];
        v.w32(ch.base + consts + 0x160, &params);
        v.w32(ch.base + at, &qmd(GVA + PROGRAM, ch.va + consts, sem, seq));
        // SEND_PCAS_A, SEND_SIGNALING_PCAS_B: invalidate and schedule.
        let p = [inc(1, 0x2B4, 1), ((ch.va + at) >> 8) as u32, inc(1, 0x2BC, 1), 3];
        ch.submit(v, ring, &p);
    }

    /// Serve the launch's faults from `plan` (VA, VRAM offset) until it is done.
    fn serve(&mut self, plan: &[(u64, u64)]) -> Result<Served> {
        let start = Instant::now();
        let mut s = Served::default();
        let mut mapped = Vec::new();
        while !self.ch.as_ref().is_some_and(|c| c.0.done(self.v)) {
            let new = self.luvm.faults()?;
            let read = now_ns();
            self.open.extend(&new);
            for f in new {
                let fresh = !mapped.contains(&f.va);
                if fresh {
                    let page = plan.iter().find(|p| p.0 == f.va);
                    let &(va, off) = page.with_context(|| format!("unexpected fault: {}", f.describe()))?;
                    ensure!(f.flags & F_REPLAYABLE != 0, "{}", f.describe());
                    self.map(va, self.v.pa + off)?;
                    mapped.push(va);
                }
                self.luvm.ack(&f)?;
                self.open.retain(|o| o.id != f.id);
                if !fresh {
                    self.stale += 1;
                    continue;
                }
                if s.faults.is_empty() {
                    s.seen = read.saturating_sub(f.host_ns);
                    s.acked = now_ns().saturating_sub(f.host_ns);
                }
                s.faults.push(f);
            }
            if start.elapsed() > TIMEOUT {
                bail!("shader not done in {TIMEOUT:?}; {} of {} faults seen; {}", s.faults.len(), plan.len(), self.stats_line());
            }
            if s.faults.is_empty() {
                self.luvm.wait();
            }
        }
        if let Some(f) = s.faults.first() {
            s.done = now_ns().saturating_sub(f.host_ns);
        }
        ensure!(s.faults.len() == plan.len(), "done after {} faults instead of {}", s.faults.len(), plan.len());
        self.settle(&mapped)?;
        Ok(s)
    }

    /// Take the packets that were on their way when their page was mapped.
    fn settle(&mut self, mapped: &[u64]) -> Result<()> {
        let mut quiet = Instant::now();
        while quiet.elapsed() < Duration::from_millis(5) {
            for f in self.luvm.faults()? {
                self.luvm.ack(&f)?;
                ensure!(mapped.contains(&f.va), "fault after the shader's end: {}", f.describe());
                self.stale += 1;
                quiet = Instant::now();
            }
        }
        Ok(())
    }

    /// Watch the neighbour for `WINDOW`. With `page` (VA, VRAM offset, value) a shader's read of it
    /// faults first and waits all the while; then the page comes, whatever happened.
    fn contest(&mut self, n: &mut Neighbour, page: Option<(u64, u64, u32)>) -> Result<String> {
        let (v, ring) = (self.v, self.ring);
        let repeats = self.luvm.stats()?.repeats;
        let start = Instant::now();
        if let Some((va, ..)) = page {
            self.launch(READ, va, 0, 0);
        }
        let early = self.hold(n, start, page.map(|p| p.0));
        if let Some((va, off, _)) = page {
            self.map(va, v.pa + off)?;
            for f in std::mem::take(&mut self.open) {
                self.luvm.ack(&f)?;
            }
        }
        let (open, repaired) = (start.elapsed(), Instant::now());
        let repeats = self.luvm.stats()?.repeats - repeats;
        let early = early?;

        let mut ended = None;
        while ended.is_none() || !n.sent.is_empty() {
            ensure!(
                repaired.elapsed() < Duration::from_millis(500),
                "500 ms after the window: shader {}, {} releases outstanding; {}",
                if ended.is_some() { "done" } else { "not done" },
                n.sent.len(),
                self.stats_line()
            );
            n.beat(v, ring, false);
            for f in self.luvm.faults()? {
                self.luvm.ack(&f)?;
                ensure!(page.is_some_and(|p| p.0 == f.va), "unexpected fault: {}", f.describe());
                self.stale += 1;
            }
            if ended.is_none() && self.channel().done(v) {
                ended = Some(repaired.elapsed());
            }
        }
        let t = std::mem::take(&mut n.done);
        let mut text = format!(
            "{} releases, median {:.0} us, longest {:.0} us",
            t.len(),
            median(t.clone()),
            us(t.iter().copied().max().unwrap_or(0))
        );
        if let Some((va, _, value)) = page {
            let got = v.r32(self.channel().base + OUT);
            ensure!(got == value, "the read returned {got:#x}, not {value:#x}; neighbour: {text}");
            self.settle(&[va])?;
            text += &format!(
                "; {early} finished before the repair; fault open for {:.1} ms, {repeats} repeats, \
                 shader done {:.0} us after the repair, right value",
                open.as_secs_f64() * 1e3,
                ended.unwrap_or_default().as_secs_f64() * 1e6
            );
        }
        Ok(text)
    }

    /// The window itself: how many releases were done at its end.
    fn hold(&mut self, n: &mut Neighbour, start: Instant, va: Option<u64>) -> Result<usize> {
        while va.is_some() && self.open.is_empty() {
            ensure!(start.elapsed() < Duration::from_millis(100), "no fault in 100 ms");
            self.luvm.wait();
            self.open = self.luvm.faults()?;
        }
        if let Some(f) = self.open.first() {
            ensure!(Some(f.va) == va && f.flags & F_REPLAYABLE != 0, "unexpected fault: {}", f.describe());
        }
        n.next = Instant::now();
        while start.elapsed() < WINDOW {
            n.beat(self.v, self.ring, true);
        }
        let v = self.v;
        ensure!(va.is_none() || !self.channel().done(v), "the shader ended with its page still missing");
        Ok(n.done.len())
    }

    fn stats_line(&self) -> String {
        match self.luvm.stats() {
            Ok(s) => format!(
                "{} faults, {} repeats, {} open, {} dropped, {} late, {} missed, {} timeouts",
                s.faults, s.repeats, s.open, s.dropped, s.late, s.missed, s.timeouts
            ),
            Err(e) => format!("{e:#}"),
        }
    }

    /// After a failure: let a waiting shader end on a scratch page, so that the stop finds it idle.
    fn rescue(&mut self) -> Result<()> {
        let start = Instant::now();
        while self.ch.as_ref().is_some_and(|c| !c.0.done(self.v)) && start.elapsed() < Duration::from_millis(500) {
            self.open.extend(self.luvm.faults()?);
            for f in std::mem::take(&mut self.open) {
                if (GVA..GVA + SLOTS * HUGE).contains(&f.va) {
                    self.map(f.va, self.v.pa + SCRATCH)?;
                }
                self.luvm.ack(&f)?;
            }
        }
        Ok(())
    }
}

/// Compute-instruction-level preemption, as CUDA asks for it: on the TSG, after the context buffers
/// are retained and bound and the TSG is scheduled, before any work.
fn set_cilp(hm: &HostMemory, channel: u32, tsg: u32) -> Result<()> {
    let mut p = sys::NV2080_CTRL_GR_SET_CTXSW_PREEMPTION_MODE_PARAMS {
        flags: preempt::FLAG_CILP_SET,
        hChannel: tsg,
        cilpPreemptMode: preempt::COMPUTE_CILP,
        ..Default::default()
    };
    let st = hm.control(hm.subdevice(), preempt::CMD_SET_CTXSW_PREEMPTION_MODE, as_bytes(&mut p));
    ensure!(st == 0, "GR_SET_CTXSW_PREEMPTION_MODE: {st:#x}");
    let m = hm.modes(channel);
    ensure!(m.ok() && m.cilp == preempt::COMPUTE_CILP, "CILP was accepted and is not set: {}", m.describe());
    Ok(())
}

/// The RM's size of all context buffers of a channel, each start aligned.
fn context_size(hm: &HostMemory, channel: u32) -> String {
    let mut p = sys::NV2080_CTRL_GR_GET_CTX_BUFFER_SIZE_PARAMS { hChannel: channel, ..Default::default() };
    match hm.control(hm.subdevice(), CMD_GET_CTX_BUFFER_SIZE, as_bytes(&mut p)) {
        0 => format!("{} KiB", p.totalBufferSize / 1024),
        st => format!("refused {st:#x}"),
    }
}

/// An ordinary compute channel in an ordinary VA space: to ours what the desktop or a VM is.
struct Neighbour {
    ch: Channel,
    /// Submitted, not seen done yet.
    sent: VecDeque<(u32, Instant)>,
    /// The latencies of the others, in ns.
    done: Vec<u64>,
    next: Instant,
}

impl Neighbour {
    fn new(hm: &mut HostMemory, v: &Vram, ring: &dyn Fn(u32)) -> Result<Self> {
        let vas = vaspace(hm, 0, 1 << 47)?;
        let range = hm
            .alloc_virtual_fixed(vas, NEIGHBOUR_VA, HUGE, None, false)
            .map_err(|st| anyhow!("neighbour's virtual range: {st:#x}"))?;
        let small = nvos46_flags::PAGE_SIZE_4KB;
        let st = hm.map_dma_fixed(range, v.handle, NEIGHBOUR, HUGE, NEIGHBOUR_VA, small, false, None, false, false);
        ensure!(st == 0, "neighbour's mapping: {st:#x}");
        let mut ch = Channel::new(hm, v, vas, ENGINE_GRAPHICS, NEIGHBOUR, NEIGHBOUR_VA, false)?;
        (ch.push, ch.pushes) = (NEIGHBOUR_PUSH, RING);
        hm.alloc_engine_object(ch.handle, COMPUTE_CLASS, &[], "probe-compute")
            .map_err(|st| anyhow!("neighbour's compute object: {st:#x}"))?;
        ch.schedule(hm)?;
        let (sem, seq) = ch.next();
        let mut p = vec![inc(1, 0, 1), COMPUTE_CLASS];
        p.extend(release(sem, seq));
        ch.run(v, ring, &p).context("neighbour's first push")?;
        Ok(Neighbour { ch, sent: VecDeque::new(), done: Vec::new(), next: Instant::now() })
    }

    /// Note what is done and, with `submit`, send the next release when it is due.
    fn beat(&mut self, v: &Vram, ring: &dyn Fn(u32), submit: bool) {
        let at = v.r32(self.ch.base + SEM);
        let now = Instant::now();
        while self.sent.front().is_some_and(|s| s.0 <= at) {
            let (_, t) = self.sent.pop_front().expect("just seen");
            self.done.push((now - t).as_nanos() as u64);
        }
        if submit && now >= self.next && self.sent.len() < RING as usize - 1 {
            let (sem, seq) = self.ch.next();
            self.sent.push_back((seq, now));
            self.ch.submit(v, ring, &release(sem, seq));
            self.next += BEAT;
        }
    }
}

fn pass(step: u32, text: String) {
    println!("PASS {step:2}: {text}");
}

fn us(ns: u64) -> f64 {
    ns as f64 / 1000.0
}

fn median(mut t: Vec<u64>) -> f64 {
    t.sort_unstable();
    us(t[t.len() / 2])
}

/// What the caller asked for beyond the normal run.
#[derive(Clone, Copy)]
struct Options {
    preempt: bool,
    stop_open: bool,
}

/// Page `i` of the data, and the word at its start.
fn data(i: u64) -> u64 {
    DATA + i * PAGE
}

fn value(i: u64) -> u32 {
    0xCA7A_0000 | i as u32
}

/// Steps 12 to 14.
fn preemption(r: &mut Rig, hm: &mut HostMemory, step: &mut u32) -> Result<()> {
    let page = |i: u64| Some((FAULT_VA + i * PAGE, data(i), value(i)));

    *step = 12;
    let mut n = Neighbour::new(hm, r.v, r.ring)?;
    pass(12, format!("neighbour, our channel idle: {}", r.contest(&mut n, None)?));

    *step = 13;
    let mode = hm.modes(r.channel().handle).describe();
    pass(13, format!("neighbour, fault open, {mode}: {}", r.contest(&mut n, page(120))?));
    r.close_channel(hm, false)?;

    *step = 14;
    let what = r.open_channel(hm, 1, true)?;
    println!("probe: {what}");
    r.front_end(0x1111_0003)?;
    let mode = hm.modes(r.channel().handle).describe();
    pass(14, format!("neighbour, fault open, {mode}: {}", r.contest(&mut n, page(121))?));
    r.close_channel(hm, false)?;
    Ok(())
}

/// Steps 3 to 11, or 3 to 5 and 12 to 14. `step` says where it is, for the FAIL line.
fn steps(r: &mut Rig, hm: &mut HostMemory, step: &mut u32, o: Options) -> Result<()> {
    let v = r.v;
    for i in 0..256 {
        v.w32(data(i), &[value(i)]);
    }
    let out = WORK + OUT;

    *step = 3;
    let t = r.front_end(0x1111_0001)?;
    pass(3, format!("inline write and semaphore through our PTEs in {t:?} (first use of the context)"));

    *step = 4;
    r.map(FAULT_VA, v.pa + data(0))?;
    r.map(FAULT_VA + PAGE, v.pa + data(1))?;
    r.launch(READ | WRITE, FAULT_VA, FAULT_VA + PAGE, 0x4444);
    r.serve(&[]).context("shader on mapped pages")?;
    ensure!(v.r32(out) == value(0), "the shader read {:#x}, not {:#x}", v.r32(out), value(0));
    ensure!(v.r32(data(1)) == 0x4444, "the shader wrote {:#x}, not 0x4444", v.r32(data(1)));
    pass(4, "a shader reads and writes mapped pages, no fault".into());

    *step = 5;
    let va = FAULT_VA + 2 * PAGE;
    r.launch(READ, va, 0, 0);
    let s = r.serve(&[(va, data(2))])?;
    ensure!(s.faults[0].access == ACCESS_READ, "{}", s.faults[0].describe());
    ensure!(v.r32(out) == value(2), "the read returned {:#x}, not {:#x}", v.r32(out), value(2));
    pass(5, format!("{}; repaired, right value {:.0} us after the packet", s.faults[0].describe(), us(s.done)));

    if o.preempt {
        return preemption(r, hm, step);
    }

    *step = 6;
    let before = r.luvm.stats()?;
    r.launch(READ, va, 0, 0);
    r.serve(&[])?;
    ensure!(v.r32(out) == value(2), "the read returned {:#x}", v.r32(out));
    ensure!(r.luvm.stats()?.faults == before.faults, "the second read faulted");
    pass(6, "the same page again: no fault".into());

    *step = 7;
    let va = FAULT_VA + 3 * PAGE;
    r.launch(WRITE, 0, va, 0x7777);
    let s = r.serve(&[(va, data(3))])?;
    ensure!(s.faults[0].access == ACCESS_WRITE, "{}", s.faults[0].describe());
    ensure!(v.r32(data(3)) == 0x7777, "the page holds {:#x}, not 0x7777", v.r32(data(3)));
    pass(7, format!("{}; repaired, the page has the value after {:.0} us", s.faults[0].describe(), us(s.done)));

    *step = 8;
    let (a, b) = (FAULT_VA + 4 * PAGE, HOLE_VA + 5 * PAGE);
    r.launch(READ | WRITE, a, b, 0x8888);
    let s = r.serve(&[(a, data(4)), (b, data(5))])?;
    ensure!(v.r32(out) == value(4) && v.r32(data(5)) == 0x8888, "read {:#x}, wrote {:#x}", v.r32(out), v.r32(data(5)));
    pass(8, format!("two pages: {}; {}", s.faults[0].describe(), s.faults[1].describe()));

    *step = 9;
    let before = r.luvm.stats()?;
    let (mut seen, mut acked, mut done) = (Vec::new(), Vec::new(), Vec::new());
    for i in 0..64 {
        let va = FAULT_VA + (16 + i) * PAGE;
        r.launch(READ, va, 0, 0);
        let s = r.serve(&[(va, data(16 + i))]).with_context(|| format!("page {i}"))?;
        ensure!(v.r32(out) == value(16 + i), "page {i}: the read returned {:#x}", v.r32(out));
        seen.push(s.seen);
        acked.push(s.acked);
        done.push(s.done);
    }
    let after = r.luvm.stats()?;
    let worst = us(done.iter().copied().max().unwrap_or(0));
    pass(
        9,
        format!(
            "64 faults, median from the packet: read here {:.0} us, repaired {:.0} us, shader done {:.0} us (worst {worst:.0} us); {} repeats, {} dropped",
            median(seen),
            median(acked),
            median(done),
            after.repeats - before.repeats,
            after.dropped - before.dropped
        ),
    );

    let va = FAULT_VA + 100 * PAGE;
    if o.stop_open {
        *step = 10;
        r.launch(READ, va, 0, 0);
        let t = Instant::now();
        while r.open.is_empty() {
            ensure!(t.elapsed() < TIMEOUT, "no fault in {TIMEOUT:?}");
            r.luvm.wait();
            r.open = r.luvm.faults()?;
        }
        ensure!(r.open[0].va == va, "unexpected fault: {}", r.open[0].describe());
        let before = r.luvm.stats()?;
        std::thread::sleep(Duration::from_millis(200));
        let repeats = r.luvm.stats()?.repeats - before.repeats;
        ensure!(!r.channel().done(v), "the shader ended with its page still missing");
        let took = r.close_channel(hm, true)?;
        pass(10, format!("an open fault repeats {} times a second; the stop took {took:?}", repeats * 5));
    } else {
        r.close_channel(hm, false)?;
    }

    *step = 11;
    let what = r.open_channel(hm, 1, false)?;
    let out = WORK + WORK_STEP + OUT;
    r.front_end(0x1111_0002)?;
    r.launch(READ, FAULT_VA + 2 * PAGE, 0, 0);
    r.serve(&[]).context("mapped page")?;
    ensure!(v.r32(out) == value(2), "the read returned {:#x}", v.r32(out));
    r.launch(READ, va, 0, 0);
    let s = r.serve(&[(va, data(100))])?;
    ensure!(v.r32(out) == value(100), "the read returned {:#x}", v.r32(out));
    pass(11, format!("{what}: mapped page and repaired fault, {:.0} us", us(s.done)));
    r.close_channel(hm, false)?;
    Ok(())
}

fn gpu_uuid(hm: &HostMemory) -> Result<[u8; 16]> {
    let mut gid = sys::NV2080_CTRL_GPU_GET_GID_INFO_PARAMS {
        flags: 2, // binary, SHA1
        ..Default::default()
    };
    let st = hm.control(hm.subdevice(), sys::NV2080_CTRL_CMD_GPU_GET_GID_INFO, as_bytes(&mut gid));
    ensure!(st == 0 && gid.length == 16, "GPU_GET_GID_INFO: {st:#x}, {} bytes", gid.length);
    let mut uuid = [0; 16];
    uuid.copy_from_slice(&gid.data[..16]);
    Ok(uuid)
}

fn probe(hm: &mut HostMemory, v: &Vram, step: &mut u32, o: Options) -> Result<()> {
    *step = 1;
    let luvm = Luvm::open()?;
    let uuid = gpu_uuid(hm)?;
    let uvm = open_uvm(uuid)?;
    let (_, bell) = hm.map_doorbell()?;
    let ring = |token: u32| bell.write_u32(DOORBELL, token);
    v.build(HELPER_TREE, HELPER_VA);
    v.set_table(HELPER_TREE, HELPER_VA, HELPER_TREE + 4 * PAGE, false);
    for i in 0..16 {
        v.w64(HELPER_TREE + 4 * PAGE + 8 * i, pte(v.pa + HELPER_WORK + i * PAGE));
    }
    v.w.flush();
    let vas = vaspace(hm, VAS_EXTERNALLY_OWNED, 1 << 40)?;
    set_root(hm, vas, v.pa + HELPER_TREE)?;
    let mut helper = Channel::new(hm, v, vas, ENGINE_COPY3, HELPER_WORK, HELPER_VA, true)?;
    let mut ce = [0u8; 8];
    ce[0] = 1;
    ce[4] = ENGINE_COPY3 as u8;
    hm.alloc_object(helper.handle, COPY_CLASS, &mut ce, "probe-ce").map_err(|st| anyhow!("copy object: {st:#x}"))?;
    helper.schedule(hm)?;
    let t = invalidate(&mut helper, v, &ring, v.pa + HELPER_TREE)?;
    pass(1, format!("nvidia-uvm has the GPU; helper channel runs, TLB invalidate in {t:?}"));

    *step = 2;
    v.build(TREE, GVA);
    v.set_table(TREE, GVA, TABLES, false);
    v.set_table(TREE, FAULT_VA, TABLES + PAGE, false);
    for i in 0..HUGE / PAGE {
        v.w64(TABLES + 8 * i, pte(v.pa + WORK + i * PAGE));
    }
    v.w32(WORK + PROGRAM, &TOUCH);
    v.w.flush();
    let vas = vaspace(hm, VAS_EXTERNALLY_OWNED | VAS_ENABLE_PAGE_FAULTING, 1 << 40)?;
    set_root(hm, vas, v.pa + TREE)?;
    let mut a = Attach {
        gpu_uuid: uuid,
        h_client: hm.root(),
        h_vaspace: vas,
        uvm_fd: uvm.as_raw_fd(),
        event_fd: luvm.event.as_raw_fd(),
        timeout_ms: 5000,
        ..Default::default()
    };
    let r = hm.privilege().with_admin(|| ioctl(&luvm.f, ATTACH, &mut a))?;
    r.with_context(|| format!("LUVM_ATTACH: {:#x}", a.rm_status))?;
    let mut r = Rig {
        v,
        ring: &ring,
        luvm,
        helper,
        vas,
        table: TABLES + 2 * PAGE,
        slot: FIRST_CTX_SLOT,
        ch: None,
        open: Vec::new(),
        stale: 0,
    };
    let result = r.open_channel(hm, 0, false).and_then(|what| {
        pass(2, what);
        steps(&mut r, hm, step, o)
    });
    println!("probe: {}; {} packets came after their page was mapped", r.stats_line(), r.stale);
    if result.is_err() {
        // The channels first, whatever state they are in: nothing may run while the tables go.
        if let Err(e) = r.rescue() {
            println!("probe: rescue: {e:#}");
        }
        if let Err(e) = r.close_channel(hm, true) {
            println!("probe: stop: {e:#}");
        }
    }
    result
}

fn main() -> Result<()> {
    let (mut go, mut o) = (false, Options { preempt: false, stop_open: false });
    for a in std::env::args().skip(1) {
        match a.as_str() {
            "--go" => go = true,
            "--preempt" => o.preempt = true,
            "--stop-open" => o.stop_open = true,
            _ => bail!("unknown argument {a}"),
        }
    }
    ensure!(!(o.preempt && o.stop_open), "--preempt and --stop-open are two runs");
    ensure!(go, "this runs on the host's GPU; pass --go");
    // SAFETY: plain syscall. The default action ends the process; the kernel closes its files.
    unsafe { libc::alarm(30) };
    let privilege = Privilege::init(true)?;
    let sel = hostabi::select().map_err(anyhow::Error::msg)?;
    println!("probe: host ABI {} ({})", sel.layouts.describe(), sel.how);
    let mut hm = HostMemory::open(privilege)?;
    let v = Vram::new(&mut hm)?;
    let mut step = 0;
    let r = probe(&mut hm, &v, &mut step, o);
    match &r {
        Ok(()) => println!("probe: result: PASS"),
        Err(e) => println!("FAIL {step:2}: {e:#}\nprobe: result: FAIL"),
    }
    drop(v);
    for l in hm.shutdown() {
        println!("probe: teardown: {l}");
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sizes the C compiler gives leandro_uvm.h.
    #[test]
    fn abi() {
        assert_eq!(
            [size_of::<Attach>(), size_of::<Retain>(), size_of::<Ptes>(), size_of::<Bind>()],
            [48, 504, 48, 128]
        );
        assert_eq!([size_of::<Stop>(), size_of::<Stats>(), size_of::<Fault>()], [8, 48, 48]);
        assert_eq!(size_of::<UvmRegisterGpu>(), 40);
    }

    #[test]
    fn qmd_dwords() {
        let q = qmd(0x20_0001_0000, 0x20_0000_5000, 0x20_0000_2000, 7);
        assert_eq!((q[12], q[13], q[14]), (1, 1, 1));
        assert_eq!((q[23], q[24], q[25]), (0x2000, 0x8000_0020, 7));
        assert_eq!((q[32], q[33] & 0x1_FFFF), (0x5000, 0x20));
        assert_eq!((q[48], q[49]), (0x1_0000, 0x20));
    }
}
