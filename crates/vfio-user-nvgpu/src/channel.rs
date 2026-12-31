// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Channel emulation for experiment E5a (llm/design/vfio/uvm.md): the host (PBDMA)
//! and copy-engine methods that `nvidia-uvm` pushes while it registers a GPU,
//! executed by the device against the fake framebuffer and guest RAM. No work
//! reaches the physical GPU.
//!
//! What is modelled:
//! - the guest's channels, TSGs and GPU virtual address spaces as the guest RM
//!   announces them through `GSP_RM_ALLOC` and two controls (the VAS root);
//! - the usermode doorbell (`NVC361_NOTIFY_CHANNEL_PENDING`, BAR0 0xBB0090 on TU106,
//!   the chip's `registers.usermode_doorbell`): the token selects a channel, whose
//!   GPPut is read from its USERD;
//! - GPFIFO entries (`clc46f.h:264-282`) and the pushbuffer method stream
//!   (`clc46f.h:285-358`);
//! - host methods `SET_OBJECT`, `NOP`, `MEM_OP_*`, `SEM_*`, `WFI`,
//!   `NON_STALL_INTERRUPT` (`clc46f.h:68-254`);
//! - the `TURING_DMA_COPY_A` subset UVM uses (`kernel-open/nvidia-uvm/uvm_turing_ce.c`):
//!   semaphore release (one and four words, reductions), physical and virtual
//!   copies and constant memsets (`clc5b5.h:35-206`);
//! - GPGet written back into USERD +0x88 (`clc46f.h:48-64`).
//!
//! Every value this module writes into guest-visible memory is either computed
//! from what the guest pushed (label `guest`) or a timestamp from the device
//! clock (label `synthesized`).
//!
//! The channel and copy classes come from the chip (`chips/<chip>/chip.toml`,
//! `[channel]`); the method decoding below is that of the Volta/Turing host class
//! (`clc46f.h`) and the Turing copy class (`clc5b5.h`), which the chip data names. The
//! allocation and control parameter layouts are the guest ABI's ([`crate::ver`]).

use std::collections::BTreeMap;

use nvrm_sys::RmAbi;

use crate::chip::ChannelClasses;
use crate::fb::{FakeFb, Target};
use crate::guestmem::GuestMemory;
use crate::ver::common::{
    self as v, ADDR_FBMEM, ADDR_SYSMEM, CTXSHARE_FLAGS, CTXSHARE_HVASPACE, CTXSHARE_SUBCTX_ID, FERMI_CONTEXT_SHARE_A, FERMI_VASPACE_A,
    KEPLER_CHANNEL_GROUP_A, TSG_ENGINE_TYPE, TSG_HVASPACE,
};

/// The guest's channel allocation offsets: `NV_CHANNEL_ALLOC_PARAMS` is the same in every
/// guest ABI (hostabi.rs asserts 610 and 615 equal field by field); the TSG allocation is
/// not, and comes from `ver::layouts()`.
type Abi = nvrm_sys::V610;

/// The page shift of a Turing (GMMU v2) VA space's root directory, PD3 (ptcache.rs).
const ROOT_PAGE_SHIFT_V2: u8 = 47;

/// USERD offsets of GPGet and GPPut (`clc46f.h:61-62`).
const USERD_GP_GET: u64 = 0x88;
const USERD_GP_PUT: u64 = 0x8C;
/// `NV_VASPACE_ALLOCATION_INDEX_GPU_DEVICE` (nvos.h:3178): "acquire reference to device
/// vaspace".
const VAS_INDEX_GPU_DEVICE: u32 = 3;
/// The promote-entry id under which a falcon engine's context (NVENC, NVDEC, the
/// top-level `virtAddress` of `GPU_PROMOTE_CTX`, falcon/kernel_falcon.c:266-270) is kept:
/// GR buffer ids stop at 12 (`NV2080_CTRL_GPU_PROMOTE_CTX_BUFFER_ID_*`).
pub const PROMOTE_ID_FALCON_CTX: u16 = 0x100;

/// The GPU's time when it is asked for.
type Now<'a> = &'a dyn Fn() -> u64;

/// Where a GPU virtual address space's root page directory lives.
fn gmmu_aperture(aperture: u32, pa: u64) -> Option<Target> {
    // GMMU_APERTURE_VIDEO 1, _PEER 2, _SYS_NONCOH 3, _SYS_COH 4
    // (`src/nvidia/inc/libraries/mmu/gmmu_fmt.h:291-323`).
    match aperture {
        1 => Some(Target::Fb(pa)),
        3 | 4 => Some(Target::Sys(pa)),
        _ => None,
    }
}

/// The engines' view of memory: the fake FB and guest RAM. Every address here comes from the
/// guest (its page tables, instance blocks and pushbuffers), so the device's private pages
/// (fb.rs `FbLayout::private_ranges`) are no memory for it, whichever engine asks.
pub struct GpuMem<'a> {
    pub fb: &'a mut FakeFb,
    pub sys: &'a GuestMemory,
}

impl GpuMem<'_> {
    pub fn read(&self, t: Target, buf: &mut [u8]) -> bool {
        match t {
            Target::Fb(pa) => self.fb.read_guest(pa, buf),
            Target::Sys(pa) => self.sys.read(pa, buf),
            _ => false,
        }
    }

    pub fn write(&mut self, t: Target, data: &[u8]) -> bool {
        match t {
            Target::Fb(pa) => self.fb.write_guest(pa, data),
            Target::Sys(pa) => self.sys.write(pa, data),
            _ => false,
        }
    }

    /// [`Self::write`] without its bus round trip: the card has the bytes after the next
    /// `fb.flush()`, which every ring of a software channel ends with.
    fn post(&mut self, t: Target, data: &[u8]) -> bool {
        match t {
            Target::Fb(pa) => self.fb.post_guest(pa, data),
            t => self.write(t, data),
        }
    }

    pub fn read_u32(&self, t: Target) -> Option<u32> {
        let mut b = [0u8; 4];
        self.read(t, &mut b).then(|| u32::from_le_bytes(b))
    }

    /// Resolve `len` bytes at `va` page by page (4 KiB is the smallest GMMU page,
    /// so every larger page splits consistently) into physical pieces. The tables are read
    /// once per 2 MiB unit (fb.rs `translate_pages`), not per page.
    fn pieces(&self, root: Target, va: u64, len: u64) -> Result<Vec<(Target, usize)>, String> {
        let mut out = Vec::new();
        let mut a = va;
        for (t, n) in self.fb.translate_pages(Some(self.sys), root, va, len) {
            match t {
                Target::Fb(_) | Target::Sys(_) => out.push((t, n)),
                other => return Err(format!("va {a:#x}: {other:?}")),
            }
            a += n as u64;
        }
        Ok(out)
    }

    pub fn read_va(&self, root: Target, va: u64, buf: &mut [u8]) -> Result<(), String> {
        let mut off = 0usize;
        for (t, n) in self.pieces(root, va, buf.len() as u64)? {
            if !self.read(t, &mut buf[off..off + n]) {
                return Err(format!("read {t:?}: outside FB or guest RAM"));
            }
            off += n;
        }
        Ok(())
    }

    pub fn write_va(&mut self, root: Target, va: u64, data: &[u8]) -> Result<(), String> {
        let mut off = 0usize;
        for (t, n) in self.pieces(root, va, data.len() as u64)? {
            if !self.write(t, &data[off..off + n]) {
                return Err(format!("write {t:?}: outside FB or guest RAM"));
            }
            off += n;
        }
        Ok(())
    }
}

/// GPFIFO entries the guest has published, read in one piece: one by one, each costs a walk and
/// a read of its own.
#[derive(Default)]
struct Ahead {
    first: u32,
    bytes: Vec<u8>,
}

impl Ahead {
    const MOST: u32 = 64;

    /// Entry `get` of the ring at `va`; `put` is not `get`.
    fn entry(&mut self, mem: &GpuMem, root: Target, va: u64, get: u32, put: u32, entries: u32) -> Result<[u8; 8], String> {
        let of = |a: &Self| {
            let at = get.checked_sub(a.first)? as usize * 8;
            a.bytes.get(at..at + 8).map(|e| e.try_into().expect("eight bytes"))
        };
        if let Some(e) = of(self) {
            return Ok(e);
        }
        let at = va.wrapping_add(8 * u64::from(get));
        // Not past GPPut, the ring's end or the page.
        let to = if put > get { put } else { entries };
        let page = ((4096 - at % 4096) / 8).max(1) as u32;
        self.first = get;
        self.bytes = vec![0; 8 * (to - get).min(page).min(Self::MOST) as usize];
        let read = mem.read_va(root, at, &mut self.bytes);
        if read.is_err() {
            self.bytes.clear();
        }
        read.map(|()| of(self).expect("read"))
    }
}

/// A semaphore the host class executes itself (`clc46f.h` `NVC46F_SEM_*`), found in a push.
struct HostSemaphore {
    va: u64,
    payload: u64,
    execute: u32,
}

impl HostSemaphore {
    /// `NVC46F_SEM_EXECUTE_OPERATION`.
    fn op(&self) -> &'static str {
        match self.execute & 7 {
            0 => "acquire",
            1 => "release",
            2 => "acquire >=",
            3 => "acquire circular >=",
            4 => "acquire and",
            5 => "acquire nor",
            _ => "reduction",
        }
    }
}

/// The host semaphores of one push, in order (for [`Registry::state_lines`]).
fn host_semaphores(raw: &[u8], wide_address: bool) -> Vec<HostSemaphore> {
    const ADDR_LO: u32 = 0x5c;
    const EXECUTE: u32 = 0x6c;
    let words: Vec<u32> = raw.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect();
    let (mut out, mut regs, mut i) = (Vec::new(), [0u32; 5], 0);
    let mut method = |m: u32, v: u32| {
        if (ADDR_LO..=EXECUTE).contains(&m) {
            regs[((m - ADDR_LO) / 4) as usize] = v;
        }
        if m == EXECUTE {
            out.push(HostSemaphore {
                va: u64::from(regs[1] & if wide_address { 0x1ff_ffff } else { 0xff }) << 32
                    | u64::from(regs[0] & !3),
                payload: u64::from(regs[3]) << 32 | u64::from(regs[2]),
                execute: v,
            });
        }
    };
    while i < words.len() {
        let h = words[i];
        let (op, count, m) = (h >> 29, ((h >> 16) & 0x1FFF) as usize, (h & 0xFFF) << 2);
        i += 1;
        match op {
            4 => method(m, count as u32),
            1 | 3 | 5 => {
                for k in 0..count.min(words.len() - i) {
                    let step = match op {
                        1 => k as u32,
                        5 => u32::from(k > 0),
                        _ => 0,
                    };
                    method(m + 4 * step, words[i + k]);
                }
                i += count;
            }
            _ => {}
        }
    }
    out
}

/// Copy-engine method state (`clc5b5.h`).
#[derive(Clone, Debug, Default)]
struct CeState {
    chid: u32,
    sem_upper: u32,
    sem_lower: u32,
    sem_payload: u32,
    src_phys: u32,
    dst_phys: u32,
    offset_in: (u32, u32),
    offset_out: (u32, u32),
    pitch_in: u32,
    pitch_out: u32,
    line_length_in: u32,
    line_count: u32,
    remap_const_a: u32,
    remap_const_b: u32,
    remap_components: u32,
    /// A transfer run in slices ([`CE_SLICE`]): how far it got.
    progress: Option<CeProgress>,
    /// A transfer running on the device CE (devce.rs): the push it waits for.
    device_wait: Option<DeviceWait>,
    /// How far a transfer of several pushes is on the device CE.
    device_at: Option<CeProgress>,
    /// Copies planned for the device CE and not handed to it yet ([`CeBatch`]).
    batch: Option<Box<CeBatch>>,
    /// The transfer wrote guest RAM from the CPU, and the card's L2 may still hold the old
    /// bytes ([`FakeFb::drop_l2_guest_ram`]).
    wrote_sys: bool,
}

/// Small copies in a row, planned for the device CE and handed to it as one push. The Windows
/// driver moves managed memory with a LAUNCH_DMA per 4 KiB page, up to 256 in a segment, and
/// none of them says when it is done; a push for each waited about 4 us for the card.
///
/// The batch ends before the first method that is not the copy class's or a LAUNCH_DMA of another
/// kind, and at the segment's end ([`Registry::finish_batch`]): nothing the guest can see comes before its bytes.
#[derive(Clone, Default)]
struct CeBatch {
    ops: Vec<crate::devce::Op>,
    /// The FB ranges it writes.
    ranges: Vec<(u64, u64)>,
    /// Source and target of each copy, for the CPU if the card does not take the push.
    copies: Vec<(Pieces, Pieces)>,
    bytes: u64,
    /// One of them writes to a physical address, where page tables may be.
    physical: bool,
    /// The push that has it.
    push: Option<(crate::devce::SharedEngine, u32)>,
}

type Pieces = Vec<(Target, usize)>;

impl std::fmt::Debug for CeBatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CeBatch {{ {} copies, push {:?} }}", self.copies.len(), self.push.as_ref().map(|p| p.1))
    }
}

/// The device-CE push a LAUNCH_DMA waits for.
#[derive(Clone)]
struct DeviceWait {
    key: CeKey,
    seq: u32,
    /// Where the transfer goes on after this push; `None`: it is all of it, or the last.
    next: Option<(u64, u64)>,
    /// How long to wait for it at once.
    inline: std::time::Duration,
    engine: crate::devce::SharedEngine,
    /// A remap with NO_WRITE components: the FB address of its first element and the bytes
    /// it must hold afterwards (its old bytes with the written components replaced), checked
    /// when the push is done ([`DEVCE_NO_WRITE_BAD`]).
    check: Option<(u64, Vec<u8>)>,
}

/// Set when the host engine's result for a NO_WRITE remap differed from the class's
/// semantics (the first element read back): later such remaps stay on the CPU.
static DEVCE_NO_WRITE_BAD: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

impl std::fmt::Debug for DeviceWait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DeviceWait {{ push {} }}", self.seq)
    }
}

/// The LAUNCH_DMA a sliced transfer belongs to: its value and geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CeKey {
    v: u32,
    src: u64,
    dst: u64,
    lines: u64,
    bytes_per_line: u64,
    /// The remap components: the progress is whole elements of them, and the guest may
    /// change the push between two slices.
    components: u32,
}

/// Where a sliced transfer continues: the row and the byte offset in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CeProgress {
    key: CeKey,
    line: u64,
    offset: u64,
}

/// What a LAUNCH_DMA did: finished (its notes), or ran one slice of a long transfer, which
/// the channel continues at the same method ([`MethodError::Blocked`], the held replay).
#[derive(Debug)]
enum CeOutcome {
    Done(String),
    Sliced(String),
    /// The transfer waits for the device CE (devce.rs), its own push or another channel's.
    OnDevice(String),
}

/// A software CE transfer waits for the device CE: the `ce-slices` clock continues it once the
/// push is done.
static DEVICE_CE_WAITS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// What the slice clock has to continue: `None` for nothing. A transfer on the device CE is
/// waited for here, without the device lock, but not past other work of the clock.
pub fn ce_work_pending() -> bool {
    use std::sync::atomic::Ordering::{AcqRel, Acquire};
    let sliced = CE_SLICES_PENDING.swap(false, AcqRel);
    if !DEVICE_CE_WAITS.swap(false, AcqRel) {
        return sliced;
    }
    if !sliced {
        crate::devce::wait_done(|| CE_SLICES_PENDING.load(Acquire));
    }
    true
}

/// Sliced software CE transfers are pending: the device's `ce-slices` clock continues them
/// ([`ce_work_pending`]).
static CE_SLICES_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Ask the slice clock for a pass (a deferred method waiting for its context's build).
pub fn request_ce_slice() {
    CE_SLICES_PENDING.store(true, std::sync::atomic::Ordering::Release);
}

/// Diagnostic (the L2 cache lead): the guest's cache maintenance since the start. The
/// MEM_OP_D methods of software channels by OPERATION 31:27 (clc46f.h:178-189), the guest's
/// controls that flush or invalidate ([`L2_CONTROLS`]) and its `NV_UFLUSH_*` register
/// operations (boot.rs `l2_op`).
static MEM_OP_D_OPS: [std::sync::atomic::AtomicU64; 32] = [const { std::sync::atomic::AtomicU64::new(0) }; 32];
static L2_CONTROL_HITS: [std::sync::atomic::AtomicU64; L2_CONTROLS.len()] =
    [const { std::sync::atomic::AtomicU64::new(0) }; L2_CONTROLS.len()];
static L2_REGISTER_OPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Software CE transfers that wrote guest RAM from the CPU.
static CE_SYS_WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Transfers from or to compressed memory the CPU did, on its raw words.
pub static CE_RAW_PACKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The first of them, with the reason.
pub static CE_RAW_FIRST: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The guest controls counted as L2 cache maintenance: the kernel driver's internal ones
/// (ctrl2080internal.h) and the public flushes (ctrl2080fb.h, ctrl0041.h, ctrl0080dma.h).
pub const L2_CONTROLS: [(u32, &str); 6] = [
    (0x2080_0A70, "INTERNAL_BUS_FLUSH_WITH_SYSMEMBAR"),
    (0x2080_0A6C, "INTERNAL_MEMSYS_L2_INVALIDATE_EVICT"),
    (0x2080_0A6D, "INTERNAL_MEMSYS_FLUSH_L2_ALL_RAMS_AND_CACHES"),
    (0x2080_130E, "FB_FLUSH_GPU_CACHE"),
    (0x0041_0116, "SURFACE_FLUSH_GPU_CACHE"),
    (0x0080_1805, "DMA_FLUSH"),
];

/// The name of MEM_OP_D OPERATION `op` (clc46f.h:178-189).
fn mem_op_d_name(op: usize) -> Option<&'static str> {
    Some(match op {
        0x05 => "MEMBAR",
        0x09 => "MMU_TLB_INVALIDATE",
        0x0A => "MMU_TLB_INVALIDATE_TARGETED",
        0x0D => "L2_PEERMEM_INVALIDATE",
        0x0E => "L2_SYSMEM_INVALIDATE",
        0x0F => "L2_CLEAN_COMPTAGS",
        0x10 => "L2_FLUSH_DIRTY",
        0x15 => "L2_WAIT_FOR_SYS_PENDING_READS",
        0x16 => "ACCESS_COUNTER_CLR",
        _ => return None,
    })
}

/// MEM_OP_D methods of OPERATION `op` the software channels ran so far.
pub fn mem_op_d_count(op: usize) -> u64 {
    MEM_OP_D_OPS[op].load(std::sync::atomic::Ordering::Relaxed)
}

/// Count guest control `cmd` when it is one of [`L2_CONTROLS`].
pub fn note_l2_control(cmd: u32) {
    if let Some(i) = L2_CONTROLS.iter().position(|(id, _)| *id == cmd) {
        L2_CONTROL_HITS[i].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Count one `NV_UFLUSH_*` cache operation the guest started.
pub fn note_l2_register_op() {
    L2_REGISTER_OPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// The guest's cache maintenance so far, by kind (zero counts left out).
pub fn l2_maintenance_line() -> String {
    use std::sync::atomic::Ordering::Relaxed;
    let ops: Vec<String> = MEM_OP_D_OPS
        .iter()
        .enumerate()
        .filter_map(|(op, n)| match n.load(Relaxed) {
            0 => None,
            n => Some(match mem_op_d_name(op) {
                Some(name) => format!("{name} {n}"),
                None => format!("op {op:#x} {n}"),
            }),
        })
        .collect();
    let controls: Vec<String> = L2_CONTROLS
        .iter()
        .zip(&L2_CONTROL_HITS)
        .filter_map(|((_, name), n)| match n.load(Relaxed) {
            0 => None,
            n => Some(format!("{name} {n}")),
        })
        .collect();
    let none = |v: Vec<String>| if v.is_empty() { "none".into() } else { v.join(", ") };
    format!(
        "guest cache maintenance: MEM_OP_D on software channels [{}], controls [{}], UFLUSH register operations {}; software copies into guest RAM {}",
        none(ops),
        none(controls),
        L2_REGISTER_OPS.load(Relaxed),
        CE_SYS_WRITES.load(Relaxed)
    )
}

/// A software channel waits for the shadow worker ([`Channel::shadow_wait`]).
static SHADOW_WAITS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The `ce-slices` clock's thread, woken from its pause for such a channel.
static SLICE_CLOCK: std::sync::OnceLock<std::thread::Thread> = std::sync::OnceLock::new();

/// The calling thread is the `ce-slices` clock and pauses with `park_timeout`.
pub fn set_slice_clock() {
    let _ = SLICE_CLOCK.set(std::thread::current());
}

/// The shadow worker finished a job: a software channel that waits for one is looked at
/// again by the slice clock, at once.
pub fn shadow_job_done() {
    if SHADOW_WAITS.swap(false, std::sync::atomic::Ordering::SeqCst) {
        request_ce_slice();
        if let Some(t) = SLICE_CLOCK.get() {
            t.unpark();
        }
    }
}

/// The pauses of the `ce-slices` clock between two passes, during which the accesses that wait
/// for the device lock take it (Windows C81: the KMD's paging channel is the critical path of
/// a context creation; a 1 ms pause after every 2 ms run idled a third of it).
///
/// Software work without an end must not keep a host core busy: the passes draw on a credit of
/// [`RUN_CREDIT`], the short pauses give their own length back, and with nothing left the pause
/// is as long as the last pass. So the thread takes at most half a core in the long run,
/// however the guest cuts its work into runs.
pub struct SlicePace {
    credit: std::time::Duration,
}

/// Software work without a rest. In the Windows runs with 3D load the continued runs of a whole
/// session took 2.1 s in 17,000 passes.
pub const RUN_CREDIT: std::time::Duration = std::time::Duration::from_secs(1);

impl Default for SlicePace {
    fn default() -> Self {
        SlicePace { credit: RUN_CREDIT }
    }
}

impl SlicePace {
    /// The pause after a pass that continued a run for `took` (`None`: nothing was pending).
    pub fn pause(&mut self, took: Option<std::time::Duration>) -> std::time::Duration {
        let short = std::time::Duration::from_micros(50);
        if let Some(took) = took {
            self.credit = self.credit.saturating_sub(took);
            if self.credit.is_zero() {
                // This pause pays for the pass itself and gives nothing back.
                return took.max(short);
            }
        }
        let pause = if took.is_some() { short } else { std::time::Duration::from_millis(1) };
        self.credit = (self.credit + pause).min(RUN_CREDIT);
        pause
    }
}

/// A software channel waits on a semaphore acquire ([`AcquireWait`]): the `ce-slices` clock
/// re-reads the semaphore ([`Registry::ready_acquires`]).
static ACQUIRE_WAITS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether a software channel may wait on a semaphore acquire (cleared by the check; the
/// check sets it again while one still waits).
pub fn acquire_waits_pending() -> bool {
    ACQUIRE_WAITS.swap(false, std::sync::atomic::Ordering::AcqRel)
}

/// The semaphore acquire a software channel is blocked on: the host re-evaluates an acquire
/// until it is satisfied (clc46f.h SEM_EXECUTE ACQUIRE*, the legacy SEMAPHORED ACQUIRE
/// forms), so the executor re-reads this word at every tick of the `ce-slices` clock and
/// continues the channel as soon as the release is there. Until 2026-09-29 a blocked acquire
/// was retried only at the next doorbell or budget stop of any channel: C79's Sunshine
/// capture setup lost 1.58 s in 59 such waits of the Windows KMD's channel (up to 401 ms).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcquireWait {
    pub root: Target,
    pub va: u64,
    /// 8-byte payload (SEM_EXECUTE PAYLOAD_SIZE_64BIT), else 4.
    pub wide: bool,
    pub payload: u64,
    pub op: AcquireOp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcquireOp {
    /// `== payload`.
    Eq,
    /// `>= payload`.
    Geq,
    /// `(cur - payload)` as signed `>= 0` (ACQ_CIRC_GEQ).
    CircGeq,
    /// `cur & payload != 0` (the legacy ACQUIRE_AND).
    And,
}

impl AcquireOp {
    fn ready(self, cur: u64, want: u64, wide: bool) -> bool {
        let (cur, want) = if wide { (cur, want) } else { (cur & 0xFFFF_FFFF, want & 0xFFFF_FFFF) };
        match self {
            AcquireOp::Eq => cur == want,
            AcquireOp::Geq => cur >= want,
            AcquireOp::CircGeq => {
                if wide {
                    (cur.wrapping_sub(want) as i64) >= 0
                } else {
                    ((cur as u32).wrapping_sub(want as u32) as i32) >= 0
                }
            }
            AcquireOp::And => cur & want != 0,
        }
    }
}

/// Compute-class stub state (`clc5c0.h`, E5c): report semaphores and inline-to-memory.
#[derive(Clone, Debug, Default)]
struct ComputeState {
    sem: [u32; 3],
    i2m_sem: [u32; 3],
    line_length_in: u32,
    line_count: u32,
    offset_out: (u32, u32),
    pitch_out: u32,
    /// An inline-to-memory transfer waiting for its LOAD_INLINE_DATA dwords:
    /// (LAUNCH_DMA value, bytes expected, bytes so far).
    i2m: Option<(u32, usize, Vec<u8>)>,
    pcas_a: u32,
    /// SET_INLINE_QMD_ADDRESS_A/B and the 64 LOAD_INLINE_QMD_DATA dwords.
    qmd_addr: (u32, u32),
    qmd: Vec<u32>,
}

/// One entry of `GPU_PROMOTE_CTX` (ctrl2080gpu.h:893-903) for a channel or TSG, merged
/// per buffer id over the kernel's PA promotion and UVM's VA promotion. Kept for part 2,
/// which has to give the host context the same buffers (cuda-path.md §4.3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromoteEntry {
    pub buffer_id: u16,
    pub phys: Option<(u64, u32)>,
    pub virt: Option<u64>,
    pub size: u64,
    pub initialize: bool,
    pub nonmapped: bool,
}

/// Host method state (`clc46f.h`).
#[derive(Clone, Debug, Default)]
struct HostState {
    legacy_sem: [u32; 3],
    sem_addr_lo: u32,
    sem_addr_hi: u32,
    sem_payload_lo: u32,
    sem_payload_hi: u32,
    mem_op: [u32; 3],
}

#[derive(Clone, Copy, Debug, Default)]
struct StrictReportState {
    words: [u32; 3],
    initialized: u8,
}

#[derive(Clone, Copy, Debug)]
enum DeferredState {
    Pending { object: u32, api: u32 },
    Completed { object: u32, api: u32 },
}

/// A read-only, bounded validation of the host-executed prefix of a management channel.
/// Its fields stay private so only this registry can apply it after host teardown.
#[derive(Debug)]
pub struct DeferredTakeover {
    chid: u32,
    generation: u64,
    gp_get: u32,
    bindings: [u32; 8],
}

/// One guest channel as the guest RM allocated it.
#[derive(Clone, Debug)]
pub struct Channel {
    pub h_client: u32,
    pub h_object: u32,
    /// The parent of the allocation: a TSG (`KEPLER_CHANNEL_GROUP_A`) or the device.
    pub h_parent: u32,
    /// Engine objects the guest allocated under the channel: `(class, params)` in
    /// allocation order (the mirror replays them on the host channel, part 2).
    pub engine_objects: Vec<(u32, Vec<u8>)>,
    /// Guest handles corresponding one-for-one with `engine_objects`.
    engine_object_handles: Vec<u32>,
    /// Channel-local ENG_SW class IDs assigned in engine-object allocation order.
    software_objects: BTreeMap<u16, (u32, u32)>,
    next_software_object: u16,
    software_object_model_valid: bool,
    /// Runs on a host mirror channel: the software executor leaves it alone.
    pub mirrored: bool,
    /// The guest stopped it (`NVA06F_CTRL_CMD_STOP_CHANNEL`): a PREEMPTIVE_REMOVAL in its
    /// error notifier is the guest kernel's own stop notice, not a host RC (boot.rs).
    pub stopped: bool,
    /// The guest was told of an error that ended it (RC_TRIGGERED, boot.rs).
    pub ended: bool,
    pub chid: u32,
    /// Registry-unique identity for this allocation, even when the guest reuses a ChID.
    pub generation: u64,
    pub engine_type: u32,
    /// Guest allocation flags, decoded with the selected guest ABI. These never grant
    /// the host channel additional privileges.
    pub alloc_flags: u32,
    /// The subcontext of the channel's context share; `None` without one.
    pub subctx: Option<Subcontext>,
    pub gpfifo_va: u64,
    pub gpfifo_entries: u32,
    /// Hopper/Blackwell GPFIFO opcode 4 supplies VA bits 56:40 for later entries.
    pb_segment_base: u64,
    /// USERD (GPGet/GPPut page), from `userdMem`.
    pub userd: Option<Target>,
    /// The VAS the channel runs in: its own `hVASpace` or its TSG's.
    pub vas: Option<(u32, u32)>,
    pub error_notifier: Option<Target>,
    /// The memory the guest handed for the channel's own structures, which the card reads by
    /// physical address: `instanceMem` (the instance block, `NV_RAMIN`, 4 KiB,
    /// maxwell/gm107/dev_ram.h:37), `ramfcMem` (`NV_RAMIN_RAMFC`, turing/tu102/dev_ram.h:27,
    /// 52) and `mthdbufMem` (`NV_RAMIN_ENG_METHOD_BUFFER_ADDR`, :41-42), each `(start,
    /// bytes)`; USERD is [`Self::userd`]. The BAR2 memfd's doorbell rule counts them as
    /// memory the channel's work could observe (boot.rs `bar2_observed`).
    pub structures: Vec<(Target, u64)>,
    /// 615: the internal TSG the kernel created for a bare channel
    /// (`NV_KERNELCHANNEL_ALLOC_INTERNALFLAGS_INTERNAL_TSG_ID` 23:8, `_VALID` 24,
    /// src/nvidia/generated/g_kernel_channel_nvoc.h:199-202 of 615;
    /// kernel_channel.c:2786-2799), which GSP-RM creates under that id.
    pub internal_tsg_id: Option<u32>,
    /// The privilege level the guest kernel gave the channel
    /// (`NV_KERNELCHANNEL_ALLOC_INTERNALFLAGS_PRIVILEGE` 1:0 of `internalFlags`: USER 0,
    /// ADMIN 1, KERNEL 2; 615 tree: src/nvidia/generated/g_kernel_channel_nvoc.h:173-176).
    /// A GSP client passes it because GSP-RM cannot check the client itself (615 tree:
    /// src/nvidia/src/kernel/gpu/fifo/kernel_channel.c:2767-2770): a kernel client's channels
    /// are KERNEL, an admin (root) process's ADMIN, and both are PRIVILEGED_CHANNEL (:288-297).
    pub alloc_privilege: u32,
    gp_get: u32,
    /// USERD GPPut as read at the channel's last doorbell on any path (software, shadow,
    /// mirror): the token-less ioeventfd doorbell path rings a channel only when the
    /// guest published GPFIFO entries since ([`Registry::pending`]).
    gp_put_seen: u32,
    /// `gp_put_seen` was read for the ring under way: the run need not read it again.
    gp_put_fresh: bool,
    /// The GPFIFO entry the push stopped in, as it was fetched: its place and its bytes. The ring
    /// may be in VRAM, where a read takes a microsecond.
    fetched: Option<(u32, [u8; 8])>,
    /// The last full ring, kept with [`Registry::scanned`].
    rung_at: Option<std::time::Instant>,
    /// Resume point after a host semaphore acquire that was not yet satisfied:
    /// the pushbuffer dword index of the blocking method within entry `gp_get`.
    resume: Option<usize>,
    /// Class bound to each subchannel with `SET_OBJECT`.
    objects: [u32; 8],
    ce: CeState,
    compute: ComputeState,
    host: HostState,
    strict_reports: [StrictReportState; 8],
    pub entries_done: u64,
    pub methods_done: u64,
    /// Compute work (kernel launches) the device refused to run: part 2.
    pub launches_refused: u64,
    /// `MEM_OP` TLB invalidates of this channel's pushes since the registry drained them:
    /// the page directory each names (`None`: all, pdbwatch.rs `memop_pdb`).
    tlb_invalidates: Vec<Option<Target>>,
    /// Likewise its fault operations, and `FAULT_CANCEL_A`, `_B` of GP100_UVM_SW.
    fault_ops: Vec<crate::uvm::FaultOp>,
    fault_cancel: [u32; 2],
    /// A failed software method is terminal until this channel is reallocated.
    software_failed: bool,
    software_failure: Option<String>,
    software_nonstall: bool,
    software_fb_range: Option<(u64, u64)>,
    /// The software CE's slice ([`CE_SLICE`]; the registry's, copied at each run).
    ce_slice: std::time::Duration,
    /// The last run stopped at its budget ([`RUN_BUDGET`]) with entries left: the slice
    /// clock continues it at the same GPGet ([`Registry::blocked_software_channels`]).
    budget_stop: bool,
    /// Stopped after a TLB invalidate until the shadow worker applied the roots it named
    /// ([`Registry::doorbell_holding`]); `resume` is where the push goes on.
    shadow_wait: Option<ShadowWait>,
    /// Stopped after a fault operation ([`Registry::fault_stops`]).
    fault_wait: bool,
    /// Fail-closed software execution for management channels whose deferred APIs are
    /// completed by the dispatcher through a prepared host context.
    deferred_management: bool,
    deferred: Option<DeferredState>,
    /// The acquire the channel's last run blocked on ([`AcquireWait`]).
    acquire_wait: Option<AcquireWait>,
    /// Deferred ring migrations registered on this channel's 0x5080 object ([`RingSwitch`]).
    ring_switches: Vec<RingSwitch>,
    /// Those whose method ran in the current entry: applied after it.
    switched: Vec<RingSwitch>,
}

/// A deferred NV2080_CTRL_CMD_FIFO_UPDATE_CHANNEL_INFO (ctrl2080fifo.h:693-725) for a channel
/// the device executes itself, registered on the owner channel's 0x5080 object: at the
/// owner's `NV5080` method 0x200 with this API handle (the deferred call, run where GSP-RM
/// runs it, deferred_api.c `_class5080DeferredApiV2`), the target moves to the new ring after
/// that pushbuffer entry, as the host fetches the next entry from the new GPFIFO.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingSwitch {
    pub api: u32,
    pub target: u32,
    pub target_generation: u64,
    pub userd: Target,
    pub gpfifo_va: u64,
    pub entries: u32,
}

impl Channel {
    /// Whether the last run stopped in the middle of a push.
    fn stopped_in_push(&self) -> bool {
        self.resume.is_some() && self.fetched.is_some_and(|(at, _)| at == self.gp_get)
    }

    /// Whether GPPut `gp_put` says that there is something to ring for.
    fn behind(&self, gp_put: u32) -> bool {
        if self.mirrored {
            gp_put != self.gp_put_seen
        } else {
            self.gp_get != gp_put % self.gpfifo_entries.max(1)
        }
    }

    /// Whether it stopped at something whose end continues it: a transfer on the card, a
    /// semaphore, the shadow worker, a fault operation.
    fn continued(&self) -> bool {
        !self.mirrored
            && (self.clock_continues() || self.acquire_wait.is_some() || self.shadow_wait.is_some() || self.fault_wait)
    }

    /// Stopped after a TLB invalidate until the shadow worker applied its roots.
    pub fn waits_for_shadow(&self) -> bool {
        self.shadow_wait.is_some()
    }

    /// NVOS04_FLAGS_PRIVILEGED_CHANNEL, bit 5 in alloc_channel.h.
    pub fn privileged(&self) -> bool {
        self.alloc_flags & (1 << 5) != 0
    }

    /// Engine objects in guest allocation order, including their exact guest handles.
    pub fn engine_objects_with_handles(&self) -> impl Iterator<Item = (u32, u32, &[u8])> {
        self.engine_object_handles
            .iter()
            .copied()
            .zip(self.engine_objects.iter())
            .map(|(handle, (class, params))| (handle, *class, params.as_slice()))
    }

    /// Whether its transfer is on the card's copy engine and the slice clock looks after it: the
    /// clock waits without the device lock and goes on here once the card is done
    /// ([`ce_work_pending`]). Nobody else has to look, and a look reads over the bus.
    fn clock_continues(&self) -> bool {
        let batch = self.ce.batch.as_ref().is_some_and(|b| b.push.is_some());
        (batch || self.ce.device_wait.is_some()) && SLICE_CLOCK.get().is_some()
    }

    fn bound_class(&self, binding: u32) -> u32 {
        u16::try_from(binding)
            .ok()
            .and_then(|id| self.software_objects.get(&id))
            .map_or(binding, |(_, class)| *class)
    }

    fn validate_deferred_management(&self, classes: ChannelClasses) -> Result<(), String> {
        if !self.software_object_model_valid {
            return Err(format!(
                "chid {}: channel-local software class ID sequence is not modelled",
                self.chid
            ));
        }
        let allowed = |class| {
            matches!(class, 0x5080 | 0xa140 | 0x902d | 0xc597)
                || class == classes.uvm_sw
                || class == classes.copy
                || class == classes.compute
        };
        if let Some((class, _)) = self
            .engine_objects
            .iter()
            .find(|(class, _)| !allowed(*class))
        {
            return Err(format!(
                "chid {}: strict management has unsupported engine class {class:#x}",
                self.chid
            ));
        }
        let live = self
            .engine_objects_with_handles()
            .map(|(handle, class, _)| (handle, class))
            .collect::<BTreeMap<_, _>>();
        if self
            .software_objects
            .values()
            .any(|(handle, class)| live.get(handle) != Some(class))
        {
            return Err(format!(
                "chid {}: channel-local software class ID names a stale object",
                self.chid
            ));
        }
        let deferred = live.iter().filter(|(_, class)| **class == 0x5080);
        let mut count = 0;
        for (&handle, _) in deferred {
            count += 1;
            if !self
                .software_objects
                .values()
                .any(|entry| *entry == (handle, 0x5080))
            {
                return Err(format!(
                    "chid {}: deferred object {handle:#x} has no channel-local software class ID",
                    self.chid
                ));
            }
        }
        if count == 0 {
            return Err(format!("chid {}: no live deferred object", self.chid));
        }
        Ok(())
    }
}

/// Logical GSP OS and interval clock epoch, kept across function reset. Pure
/// emulation also uses it for GPU time; host execution selects a private physical
/// GPU timer through `Registry::gpu_clock` without changing this logical epoch.
pub fn device_epoch() -> std::time::Instant {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    *EPOCH.get_or_init(std::time::Instant::now)
}

/// Nanoseconds of the device clock ([`device_epoch`]).
pub fn device_now_ns() -> u64 {
    device_epoch().elapsed().as_nanos() as u64
}

/// Completed software work or a terminal method failure, drained by the dispatcher.
pub struct SoftwareEvent {
    pub chid: u32,
    pub engine_type: u32,
    pub failure: Option<String>,
    pub nonstall: bool,
}

/// Everything the device knows about the guest's channels.
/// `NV01_DEVICE_0`.
const NV01_DEVICE_0_CLASS: u32 = 0x80;

/// An accepted guest request; application to a physical TSG is tracked separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimesliceRequest {
    pub generation: u64,
    pub revision: u64,
    pub microseconds: u64,
}

#[derive(Clone, Copy, Debug)]
struct TsgPolicy {
    generation: u64,
    desired: Option<TimesliceRequest>,
}

pub struct Registry {
    /// The chip's channel, copy and UVM software classes.
    classes: ChannelClasses,
    /// (hClient, hVASpace) → root page directory, once a control revealed it.
    vaspaces: BTreeMap<(u32, u32), Option<Target>>,
    /// (hClient, hVASpace) → entries of the root page directory (the guest's
    /// `numEntries`, or the size of `levels[0]` in entries).
    root_entries: BTreeMap<(u32, u32), u32>,
    /// (hClient, hVASpace) → the guest's `NV_VASPACE_ALLOCATION_PARAMETERS`, and its
    /// `COPY_SERVER_RESERVED_PDES` parameters: what the host mirror replays (part 2).
    vas_params: BTreeMap<(u32, u32), Vec<u8>>,
    server_pdes: BTreeMap<(u32, u32), Vec<u8>>,
    /// (hClient, hTsg) → (hVASpace (0: the device's default VAS), engineType).
    tsgs: BTreeMap<(u32, u32), (u32, u32)>,
    /// 615: the TSG id (grpID) the kernel assigned and GSP-RM takes over
    /// (`NV_KERNELCHANNELGROUP_ALLOC_INTERNALFLAGS_TSG_ID` 15:0, `_VALID` 16,
    /// g_kernel_channel_group_nvoc.h:123-129; set at kernel_channel_group_api.c:442-455,
    /// honoured by the GSP build at :273-285), by (hClient, hTsg).
    tsg_ids: BTreeMap<(u32, u32), u32>,
    tsg_policy: BTreeMap<(u32, u32), TsgPolicy>,
    /// (hClient, hCtxShare) → its hVASpace and subcontext (`FERMI_CONTEXT_SHARE_A`): GR
    /// channels name their VAS only through their context share (cuda-lookahead.md §5 item 2).
    ctxshares: BTreeMap<(u32, u32), CtxShare>,
    /// (hClient, hObject) of a `DUP_OBJECT` → its source, for VA spaces: UVM duplicates
    /// CUDA's VAS and sets the page directory on its own handle (§5 item 1).
    aliases: BTreeMap<(u32, u32), (u32, u32)>,
    /// (hChanClient, hObject) → promoted context buffers by buffer id.
    promoted: BTreeMap<(u32, u32), BTreeMap<u16, PromoteEntry>>,
    /// The generation of what a shadow root's set B is computed from here (mirror.rs
    /// `exclusions_of`): the channels, how their VA spaces resolve to a root (`vaspaces`,
    /// `aliases`, `default_vas`, `device_vas`, `client_device`, `client_share`) and the
    /// promoted buffers. A fresh stamp (ptcache.rs `fresh_generation`) at every change of
    /// those ([`Self::set_b_changed`]); [`Self::channel_mut`] callers change none of them.
    set_b_gen: u64,
    /// [`Self::shares_root_with`]'s answers since `set_b_gen` was the number in front.
    shares_root: std::cell::RefCell<(u64, BTreeMap<u32, bool>)>,
    /// (hClient, hVASpace) of a `FERMI_VASPACE_A` with `index` GPU_DEVICE → its device:
    /// the kernel announces a device's default VAS to GSP through such a transient
    /// handle, `COPY_SERVER_RESERVED_PDES` on it and its FREE
    /// (gpu_vaspace.c:3877-3921); the root then lives on under `(hClient, hDevice)`.
    device_vas: BTreeMap<(u32, u32), u32>,
    /// (hClient, hDevice) → the private `FERMI_VASPACE_A` made that device's default by
    /// `NV0080_CTRL_DMA_SET_DEFAULT_VASPACE`. Unlike `device_vas`, this is a live object
    /// association: page-directory changes on the VAS are visible to every sharing client.
    default_vas: BTreeMap<(u32, u32), (u32, u32)>,
    /// The device allocated by each client. RM clients in this model own one GPU device;
    /// keeping its handle makes a sharing client's lookup select the corresponding default.
    client_device: BTreeMap<u32, u32>,
    /// hClient → hClientShare of its `NV01_DEVICE_0` (`NV0080_ALLOC_PARAMETERS.hClientShare`
    /// @4): a client whose device shares another client's VA space. The Windows KMD opens one
    /// client per channel with the device sharing its main client's VAS; a channel there that
    /// names no VAS runs in the share client's default VAS.
    client_share: BTreeMap<u32, u32>,
    /// Internal ChID → channel. CA6F includes runlist bits above the guest's 12-bit ChID.
    channels: BTreeMap<u32, Channel>,
    /// RM engine type → runlist from the chip's device-info table, for CA6F.
    runlists: Option<BTreeMap<u32, u32>>,
    /// Last generation assigned to an accepted channel or TSG allocation.
    allocation_generation: u64,
    /// Logical GSP CPU/display-interval epoch, preserved across function reset.
    /// GPU timestamps select `gpu_clock` separately during host execution.
    start: Option<std::time::Instant>,
    gpu_clock: Option<crate::gpuclock::GpuClock>,
    /// The last look of [`Self::both_clocks`].
    clocks: std::cell::Cell<(u64, u64)>,
    pub doorbells: u64,
    /// TLB invalidates the software executor ran into (`MEM_OP` MMU_TLB_INVALIDATE):
    /// the page directory (`None`: all), for the host mirrors of the same page
    /// directories (part 2); drained by the dispatcher after each doorbell.
    pub tlb_invalidates: Vec<Option<Target>>,
    /// What nvidia-uvm's pushes asked of the page faults since the device last looked (uvm.rs
    /// `FaultOp`), in their order.
    pub fault_ops: Vec<crate::uvm::FaultOp>,
    /// A push stops after such an operation until [`Self::take_fault_held`]: nvidia-uvm takes the
    /// semaphore release after a replay for the word that every access still without its page is
    /// in the fault buffer again.
    pub fault_stops: bool,
    fault_held: Vec<u32>,
    /// The shadow roots whose `MEM_OP` TLB invalidate stops the software executor right
    /// after the method, for one doorbell ([`Self::doorbell_holding`]); `None`: never stop.
    memop_hold: Option<std::collections::BTreeSet<u64>>,
    /// Channels stopped after such an invalidate, to continue once the shadow is applied.
    held_at_invalidate: Vec<u32>,
    /// The guest's TLB invalidates against the VAS roots recorded here (fix 2 of run P17).
    pdb_watch: crate::pdbwatch::PdbWatch,
    /// The doorbell token pool (tokens.rs): which channel
    /// holds which pool token.
    pub tokens: Option<crate::tokens::TokenPool>,
    /// Scans look for channels whose doorbell was lost (um_page.rs), so each ring notes GPPut.
    pub scanned: bool,
    /// Host-backed execution confines software CE accesses to this VM's reservation.
    pub software_fb_range: Option<(u64, u64)>,
    /// The software CE's slice (`CE_SLICE`; shorter in tests).
    pub ce_slice: std::time::Duration,
    /// A software run's budget between GPFIFO entries ([`RUN_BUDGET`]; other in tests).
    pub run_budget: std::time::Duration,
    /// Lets the dispatcher avoid software-event scans on the mirrored hot path.
    pub software_runs: u64,
    /// The guest's `GR_SET_CTXSW_PREEMPTION_MODE` requests by guest TSG (or bare channel),
    /// for the host TSG's build (preempt.rs, [`Self::record_preemption`]).
    preempt: crate::preempt::Ledger,
    /// The guest's `GR_CTXSW_ZCULL_BIND` by guest TSG (or bare channel), for its host GR
    /// context (zcull.rs, [`Self::record_zcull`]).
    zcull: crate::zcull::Ledger,
}

fn rd32(b: &[u8], off: usize) -> u32 {
    b.get(off..off + 4)
        .map(|s| u32::from_le_bytes(s.try_into().unwrap()))
        .unwrap_or(0)
}

fn rd64(b: &[u8], off: usize) -> u64 {
    b.get(off..off + 8)
        .map(|s| u64::from_le_bytes(s.try_into().unwrap()))
        .unwrap_or(0)
}

/// A guest's `FERMI_CONTEXT_SHARE_A`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CtxShare {
    /// hVASpace, 0: the device's default.
    vas: u32,
    /// Its subcontext ([`subctx_of`]).
    subctx: Option<Subcontext>,
}

/// A subcontext (VEID) of a TSG, as a context share names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Subcontext {
    pub id: u32,
    /// The one of the graphics work (`SUBCONTEXT_SYNC`, always 0); the others are for compute
    /// beside it. The RM takes engine objects on the first runqueue only in this one, and on
    /// the second only in the others.
    pub sync: bool,
}

/// The subcontext of a context share's `flags` and `subctxId`: the guest's RM has assigned
/// the id when the allocation reaches the GSP. Bits 30:0 (31: whether PREFER_LOWER found a
/// lower one, nvos.h). Turing has 64; anything else is no assigned one.
fn subctx_of(flags: u32, subctx_id: u32) -> Option<Subcontext> {
    let id = subctx_id & 0x7FFF_FFFF;
    (id < 64).then_some(Subcontext { id, sync: flags & 3 == 0 })
}

/// The channel ID a GSP client passes in its allocation's `flags`: USERD_INDEX_VALUE (10:8)
/// and USERD_INDEX_PAGE_VALUE (20:12), 8 channels per page (kernel_channel.c:2704-2718,
/// alloc_channel.h:184-205).
fn chid_of(flags: u32) -> u32 {
    ((flags >> 12) & 0x1FF) * 8 + ((flags >> 8) & 7)
}

/// `NV_MEMORY_DESC_PARAMS` {base u64, size u64, addressSpace u32, cacheAttrib u32}
/// (`alloc_channel.h:51-56`) at `off`.
fn mem_desc(b: &[u8], off: usize) -> Option<Target> {
    let base = rd64(b, off + v::MEM_DESC_BASE);
    // No physical address is wider; the offsets added to it later cannot wrap then.
    if base >> 52 != 0 {
        return None;
    }
    match rd32(b, off + v::MEM_DESC_ADDRESS_SPACE) {
        ADDR_FBMEM => Some(Target::Fb(base)),
        ADDR_SYSMEM => Some(Target::Sys(base)),
        _ => None,
    }
}

impl Registry {
    pub fn new(classes: ChannelClasses) -> Self {
        Registry {
            classes,
            vaspaces: BTreeMap::new(),
            root_entries: BTreeMap::new(),
            vas_params: BTreeMap::new(),
            server_pdes: BTreeMap::new(),
            tsgs: BTreeMap::new(),
            tsg_ids: BTreeMap::new(),
            tsg_policy: BTreeMap::new(),
            ctxshares: BTreeMap::new(),
            aliases: BTreeMap::new(),
            promoted: BTreeMap::new(),
            set_b_gen: crate::ptcache::fresh_generation(),
            shares_root: Default::default(),
            device_vas: BTreeMap::new(),
            default_vas: BTreeMap::new(),
            client_device: BTreeMap::new(),
            client_share: BTreeMap::new(),
            channels: BTreeMap::new(),
            runlists: None,
            allocation_generation: 0,
            start: Some(device_epoch()),
            gpu_clock: None,
            clocks: Default::default(),
            doorbells: 0,
            tlb_invalidates: Vec::new(),
            fault_ops: Vec::new(),
            fault_stops: false,
            fault_held: Vec::new(),
            memop_hold: None,
            held_at_invalidate: Vec::new(),
            pdb_watch: crate::pdbwatch::PdbWatch::default(),
            tokens: None,
            scanned: false,
            software_fb_range: None,
            ce_slice: CE_SLICE,
            // Unit tests run whole doorbells unless they test the budget.
            run_budget: if cfg!(test) { std::time::Duration::from_secs(1) } else { RUN_BUDGET },
            software_runs: 0,
            preempt: crate::preempt::Ledger::default(),
            zcull: crate::zcull::Ledger::default(),
        }
    }

    pub fn channels(&self) -> impl Iterator<Item = &Channel> {
        self.channels.values()
    }

    pub fn with_runlists(mut self, engines: &[crate::chip::DeviceInfoEntry]) -> Self {
        if self.classes.gpfifo == 0xCA6F {
            self.runlists = Some(engines.iter().map(|e| (e.rm_engine_type, e.runlist)).collect());
        }
        self
    }

    fn channel_key(&self, chid: u32, engine_type: u32) -> Option<u32> {
        let Some(runlists) = &self.runlists else { return Some(chid) };
        let runlist = *runlists.get(&engine_type)?;
        (runlist < 128 && chid < 4096).then_some((runlist << 12) | chid)
    }

    /// The Blackwell VF token names a runlist and a 12-bit ChID (gb202/dev_vm.h:27-32).
    pub fn channel_key_for_token(&self, token: u32) -> Option<u32> {
        if self.runlists.is_some() {
            (token & (1 << 30) != 0).then_some(((token >> 16) & 0x7f) << 12 | (token & 0xfff))
        } else {
            Some(token & 0xfff)
        }
    }

    pub fn channel_for_token(&self, token: u32) -> Option<&Channel> {
        self.channels.get(&self.channel_key_for_token(token)?)
    }

    /// Find an engine object by its client-scoped guest handle.
    ///
    /// The ChID and generation identify its exact owning channel allocation. Callers
    /// must reject a duplicate live identity before recording a replacement.
    pub fn engine_object(&self, h_client: u32, h_object: u32) -> Option<(u32, u64, u32, &[u8])> {
        self.channels
            .values()
            .filter(|ch| ch.h_client == h_client)
            .find_map(|ch| {
                ch.engine_object_handles
                    .iter()
                    .position(|h| *h == h_object)
                    .map(|i| {
                        let (class, params) = &ch.engine_objects[i];
                        (ch.chid, ch.generation, *class, params.as_slice())
                    })
            })
    }

    pub fn engine_owner(&self, h_client: u32, h_object: u32) -> Option<(u32, u64)> {
        self.engine_object(h_client, h_object)
            .map(|(chid, generation, _, _)| (chid, generation))
    }

    pub fn enable_deferred_management(&mut self, chid: u32) -> Result<(), String> {
        let classes = self.classes;
        let ch = self
            .channels
            .get_mut(&chid)
            .ok_or_else(|| format!("chid {chid}: no such channel"))?;
        if ch.mirrored || ch.software_failed {
            return Err(format!(
                "chid {chid}: cannot enable strict management execution"
            ));
        }
        ch.validate_deferred_management(classes)?;
        ch.deferred_management = true;
        Ok(())
    }

    /// Validate the bounded prefix already consumed by an idle host channel without
    /// changing registry state. The caller may safely do this before freeing host objects.
    pub fn preview_deferred_takeover(
        &self,
        mem: &GpuMem,
        chid: u32,
        gp_get: u32,
    ) -> Result<DeferredTakeover, String> {
        let ch = self
            .channels
            .get(&chid)
            .ok_or_else(|| format!("chid {chid}: no such channel"))?;
        let entries = ch.gpfifo_entries.max(1);
        if gp_get > 32 || gp_get >= entries {
            return Err(format!(
                "chid {chid}: harvested GPGet {gp_get} is outside the bounded {entries}-entry prefix"
            ));
        }
        if ch.software_failed || ch.deferred.is_some() {
            return Err(format!(
                "chid {chid}: cannot take over active management state"
            ));
        }
        ch.validate_deferred_management(self.classes)?;
        if ch.gp_get != 0 {
            return Err(format!(
                "chid {chid}: management takeover after a software ring wrap is unsupported"
            ));
        }
        let root = self
            .root_of(ch)
            .ok_or_else(|| format!("chid {chid}: VAS root unknown"))?;
        let mut bindings = ch.objects;
        for entry in 0..gp_get {
            let mut descriptor = [0; 8];
            mem.read_va(root, ch.gpfifo_va + 8 * u64::from(entry), &mut descriptor)
                .map_err(|e| format!("chid {chid}: initial GPFIFO entry {entry}: {e}"))?;
            let e0 = rd32(&descriptor, 0);
            let e1 = rd32(&descriptor, 4);
            let dwords = ((e1 >> 10) & 0x1f_ffff) as usize;
            if dwords == 0 || dwords > 4096 {
                return Err(format!(
                    "chid {chid}: initial entry {entry} has unsupported length {dwords}"
                ));
            }
            let va = ((e1 as u64 & 0xff) << 32) | (e0 as u64 & !3);
            let mut raw = vec![0; dwords.checked_mul(4).ok_or("pushbuffer size overflow")?];
            mem.read_va(root, va, &mut raw)
                .map_err(|e| format!("chid {chid}: initial pushbuffer {entry}: {e}"))?;
            let words = raw
                .chunks_exact(4)
                .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
                .collect::<Vec<_>>();
            let diagnostic = |subch: usize, bound_class: u32, method: u32, data: u32, why: &str| {
                let shown = words.len().min(256);
                let raw = words[..shown]
                    .iter()
                    .map(|word| format!("{word:08x}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                format!(
                    "chid {chid}: takeover prefix rejected at entry {entry}/{gp_get}, subch {subch}, bound class {:#x}, method {method:#x}, data {data:#x}: {why}; entry {dwords} dwords, raw[0..{shown}] [{raw}]{}",
                    bound_class,
                    if shown < words.len() { " (truncated)" } else { "" }
                )
            };
            let state_setter = |binding: u32, method: u32| {
                let class = u16::try_from(binding)
                    .ok()
                    .and_then(|id| ch.software_objects.get(&id))
                    .map_or(binding, |(_, class)| *class);
                (class == 0x902d
                    && matches!(
                        method,
                        0x888 | 0x290 | 0x29c | 0x2ac | 0x804
                            | 0x840..=0x84c
                            | 0x850..=0x85c
                            | 0x8c0..=0x8cc
                    ))
                    || (matches!(class, 0xc597) || class == self.classes.compute)
                        && matches!(method, 0x104 | 0x108)
            };
            let mut i = 0;
            while i < words.len() {
                let header = words[i];
                i += 1;
                let sec_op = header >> 29;
                if sec_op == 0 && header == 0 {
                    continue;
                }
                if sec_op == 7 {
                    break;
                }
                let count = ((header >> 16) & 0x1fff) as usize;
                if sec_op == 4 {
                    let subch = ((header >> 13) & 7) as usize;
                    let method = (header & 0xfff) << 2;
                    match method {
                        0 => bindings[subch] = count as u32 & 0xffff,
                        8 => {}
                        _ if state_setter(bindings[subch], method) => {}
                        _ => {
                            return Err(diagnostic(
                                subch,
                                bindings[subch],
                                method,
                                count as u32,
                                "initial immediate method is not SET_OBJECT/NOP",
                            ))
                        }
                    }
                    continue;
                }
                if !matches!(sec_op, 1 | 3 | 5) || i + count > words.len() {
                    let subch = ((header >> 13) & 7) as usize;
                    return Err(diagnostic(
                        subch,
                        bindings[subch],
                        (header & 0xfff) << 2,
                        header,
                        "unsupported or truncated initial method header",
                    ));
                }
                let subch = ((header >> 13) & 7) as usize;
                let addr = (header & 0xfff) << 2;
                for k in 0..count {
                    let method = match sec_op {
                        1 => addr + 4 * k as u32,
                        3 => addr,
                        _ => addr + if k == 0 { 0 } else { 4 },
                    };
                    let data = words[i + k];
                    match method {
                        0 => bindings[subch] = data & 0xffff,
                        8 => {}
                        _ if state_setter(bindings[subch], method) => {}
                        _ => {
                            return Err(diagnostic(
                                subch,
                                bindings[subch],
                                method,
                                data,
                                "initial method is not SET_OBJECT/NOP",
                            ))
                        }
                    }
                }
                i += count;
            }
        }
        Ok(DeferredTakeover {
            chid,
            generation: ch.generation,
            gp_get,
            bindings,
        })
    }

    /// Apply a previously validated takeover after the host channel was retired.
    pub fn apply_deferred_takeover(&mut self, plan: DeferredTakeover) -> Result<(), String> {
        let ch = self
            .channels
            .get_mut(&plan.chid)
            .ok_or_else(|| format!("chid {}: no such channel", plan.chid))?;
        if ch.generation != plan.generation
            || !ch.mirrored
            || ch.gp_get != 0
            || ch.software_failed
            || ch.deferred.is_some()
        {
            return Err(format!(
                "chid {}: channel changed after takeover preview",
                plan.chid
            ));
        }
        ch.objects = plan.bindings;
        ch.mirrored = false;
        ch.gp_get = plan.gp_get;
        Ok(())
    }

    /// Retire a deferred target after its host FIFO is idle, its private USERD has been
    /// harvested, and its host objects were freed. The harvested GPGet becomes the exact
    /// software-side position so old host-executed entries are never replayed.
    pub fn retire_deferred_target(
        &mut self,
        chid: u32,
        generation: u64,
        gp_get: u32,
    ) -> Result<(), String> {
        let ch = self
            .channels
            .get_mut(&chid)
            .ok_or_else(|| format!("chid {chid}: deferred target is gone"))?;
        if ch.generation != generation {
            return Err(format!(
                "chid {chid}: deferred target generation changed from {generation} to {}",
                ch.generation
            ));
        }
        let entries = ch.gpfifo_entries.max(1);
        if gp_get >= entries {
            return Err(format!(
                "chid {chid}: harvested GPGet {gp_get} is outside {entries} entries"
            ));
        }
        if ch.resume.is_some()
            || ch.deferred.is_some()
            || ch.deferred_management
            || ch.software_failed
        {
            return Err(format!(
                "chid {chid}: deferred target has active software execution state"
            ));
        }
        ch.gp_get = gp_get;
        ch.gp_put_seen = gp_get;
        ch.mirrored = false;
        Ok(())
    }

    /// Validate and immediately apply a takeover. Runtime callers that tear down a host
    /// channel between the two steps use `preview_deferred_takeover` and
    /// `apply_deferred_takeover` directly.
    pub fn takeover_deferred_management(
        &mut self,
        chid: u32,
        gp_get: u32,
        mem: &mut GpuMem,
    ) -> Result<(), String> {
        let plan = self.preview_deferred_takeover(mem, chid, gp_get)?;
        self.apply_deferred_takeover(plan)
    }

    /// Run only this strict management channel. Unlike a normal guest doorbell this
    /// never retries unrelated blocked channels.
    pub fn run_deferred_one(&mut self, mem: &mut GpuMem, chid: u32) -> Vec<String> {
        self.doorbells = self.doorbells.wrapping_add(1);
        self.run(mem, chid)
    }

    pub fn pending_deferred(&self) -> Vec<(u32, u32, u32)> {
        self.channels
            .values()
            .filter_map(|ch| match ch.deferred {
                Some(DeferredState::Pending { object, api }) => Some((ch.chid, object, api)),
                _ => None,
            })
            .collect()
    }

    pub fn complete_deferred(
        &mut self,
        chid: u32,
        api: u32,
        result: Result<(), String>,
    ) -> Result<(), String> {
        let ch = self
            .channels
            .get_mut(&chid)
            .ok_or_else(|| format!("chid {chid}: no such channel"))?;
        let Some(DeferredState::Pending {
            object,
            api: pending,
        }) = ch.deferred
        else {
            return Err(format!("chid {chid}: no deferred API pending"));
        };
        if pending != api {
            return Err(format!(
                "chid {chid}: deferred API {pending:#x} pending, not {api:#x}"
            ));
        }
        match result {
            Ok(()) => ch.deferred = Some(DeferredState::Completed { object, api }),
            Err(error) => {
                let failure = format!(
                    "chid {chid}: deferred API {api:#x} on object {object:#x} failed: {error}"
                );
                ch.deferred = None;
                ch.software_failed = true;
                ch.software_failure = Some(failure);
                ch.software_nonstall = false;
            }
        }
        Ok(())
    }

    pub fn take_software_events(&mut self) -> Vec<SoftwareEvent> {
        self.channels
            .values_mut()
            .filter_map(|ch| {
                let failure = ch.software_failure.take();
                let nonstall = std::mem::take(&mut ch.software_nonstall);
                (failure.is_some() || nonstall).then_some(SoftwareEvent {
                    chid: ch.chid,
                    engine_type: ch.engine_type,
                    failure,
                    nonstall,
                })
            })
            .collect()
    }

    /// The GPGet the device last recorded for guest channel `chid` (its software or
    /// harvested position).
    pub fn channel_gp_get(&self, chid: u32) -> Option<u32> {
        self.channels.get(&chid).map(|c| c.gp_get)
    }

    /// The software channels whose blocked acquire ([`AcquireWait`]) is satisfied now, read
    /// through the same path as the acquire itself. The flag of [`acquire_waits_pending`]
    /// stays set while a channel still waits.
    pub fn ready_acquires(&self, mem: &GpuMem) -> Vec<u32> {
        let mut ready = Vec::new();
        let mut waiting = false;
        for ch in self.channels.values() {
            match Self::acquire_ready(mem, ch) {
                Some(true) => ready.push(ch.chid),
                Some(false) => waiting = true,
                None => {}
            }
        }
        if waiting {
            ACQUIRE_WAITS.store(true, std::sync::atomic::Ordering::Release);
        }
        ready
    }

    /// Whether the acquire `ch` is blocked at holds now; `None` when it is at none.
    fn acquire_ready(mem: &GpuMem, ch: &Channel) -> Option<bool> {
        let w = ch.acquire_wait?;
        if ch.mirrored || ch.software_failed || ch.resume.is_none() {
            return None;
        }
        let n = if w.wide { 8 } else { 4 };
        let mut b = [0u8; 8];
        let read = ce_pieces(mem, w.root, false, 0, w.va, n as u64, ch.software_fb_range)
            .and_then(|pieces| ce_read(mem, &pieces, &mut b[..n]));
        // Unreadable now: the channel's next run reports it.
        Some(read.is_err() || w.op.ready(u64::from_le_bytes(b), w.payload, w.wide))
    }

    /// One line per guest channel for a live state dump (main.rs `device-ctl`, "state"):
    /// where the device is in the channel, what its guest USERD says now, and a blocked
    /// acquire with the value at its address now. Read only.
    pub fn state_lines(&self, mem: &GpuMem) -> Vec<String> {
        let at = |t: Target, off: u64| match t {
            Target::Fb(pa) => Some(Target::Fb(pa + off)),
            Target::Sys(pa) => Some(Target::Sys(pa + off)),
            _ => None,
        };
        let word = |t: Option<Target>| t.and_then(|t| mem.read_u32(t)).map_or("-".to_string(), |v| format!("{v:#x}"));
        self.channels
            .values()
            .map(|ch| {
                let userd = ch.userd.map_or("no USERD".to_string(), |u| {
                    format!(
                        "USERD {u:?}: GP_GET {} GP_PUT {} GET {} PUT {} REF {}",
                        word(at(u, 0x88)),
                        word(at(u, 0x8c)),
                        word(at(u, 0x44)),
                        word(at(u, 0x40)),
                        word(at(u, 0x48))
                    )
                });
                let acquire = ch.acquire_wait.map_or(String::new(), |w| {
                    let n = if w.wide { 8 } else { 4 };
                    let mut b = [0u8; 8];
                    let now = ce_pieces(mem, w.root, false, 0, w.va, n as u64, ch.software_fb_range)
                        .and_then(|pieces| ce_read(mem, &pieces, &mut b[..n]))
                        .map_or_else(|e| format!("unreadable ({e})"), |()| format!("{:#x}", u64::from_le_bytes(b)));
                    format!("; blocked acquire va {:#x} {:?} {:#x}, now {now}", w.va, w.op, w.payload)
                });
                format!(
                    "chid {} {:#x}/{:#x} engine {:#x} privilege {} {}{}{}; device gp_get {} put_seen {} entries {} resume {:?}{}; {userd}{acquire}",
                    ch.chid,
                    ch.h_client,
                    ch.h_object,
                    ch.engine_type,
                    ch.alloc_privilege,
                    if ch.mirrored { "host" } else { "software" },
                    if ch.stopped { " stopped" } else { "" },
                    if ch.software_failed { " FAILED" } else { "" },
                    ch.gp_get,
                    ch.gp_put_seen,
                    ch.entries_done,
                    ch.resume,
                    if ch.budget_stop { " budget-stop" } else { "" },
                ) + &ch.shadow_wait.as_ref().map_or(String::new(), |w| format!(", waits for the shadow worker (done: {})", w.is_done()))
                    + if ch.fault_wait { ", waits for a fault operation" } else { "" }
                    + &self.stalled_line(mem, ch)
            })
            .collect()
    }

    /// What a channel with entries left (GPGet behind GPPut) stands at: the semaphore methods
    /// (host class `NVC46F_SEM_*`) of the entries around its GPGet, each with the value at its
    /// address now and where that address lives. A host channel that waits for an acquire the
    /// guest's CPU or another engine should release shows here as "wants .. reads ..".
    fn stalled_line(&self, mem: &GpuMem, ch: &Channel) -> String {
        const AROUND: u32 = 2; // entries before GPGet: GPGet moves when an entry is fetched
        let word = |off: u64| match ch.userd {
            Some(Target::Fb(pa)) => mem.read_u32(Target::Fb(pa + off)),
            Some(Target::Sys(pa)) => mem.read_u32(Target::Sys(pa + off)),
            _ => None,
        };
        let (Some(get), Some(put)) = (word(0x88), word(0x8c)) else { return String::new() };
        let Some(root) = self.vas_key_of(ch).and_then(|k| self.vas_root(k)) else { return String::new() };
        if get == put || ch.gpfifo_entries == 0 || get >= ch.gpfifo_entries {
            return String::new();
        }
        let mut out = String::new();
        for i in (0..=AROUND).rev() {
            let gp = (get + ch.gpfifo_entries - i) % ch.gpfifo_entries;
            let mut e = [0u8; 8];
            if mem.read_va(root, ch.gpfifo_va + 8 * u64::from(gp), &mut e).is_err() {
                continue;
            }
            let e = u64::from_le_bytes(e);
            let (va, dwords) = (e & 0xFF_FFFF_FFFC, ((e >> 42) & 0x1F_FFFF) as usize);
            let mut raw = vec![0u8; dwords.min(256) * 4];
            out += &format!("; entry {gp:#x} push {va:#x} {dwords} dword(s)");
            if mem.read_va(root, va, &mut raw).is_err() {
                out += " unreadable";
                continue;
            }
            for s in host_semaphores(&raw, matches!(self.classes.gpfifo, 0xC86F | 0xCA6F)) {
                let mut now = [0u8; 8];
                let now = mem
                    .read_va(root, s.va, &mut now)
                    .map_or("unreadable".into(), |()| format!("{:#x}", u64::from_le_bytes(now)));
                out += &format!(
                    " [{} va {:#x} ({:x?}) payload {:#x} execute {:#x}, now {now}]",
                    s.op(),
                    s.va,
                    mem.fb.translate_in(Some(mem.sys), root, s.va),
                    s.payload,
                    s.execute
                );
            }
        }
        out
    }

    /// Register a deferred ring migration on software channel `owner` (the device runs its
    /// method, [`RingSwitch`]).
    pub fn add_ring_switch(&mut self, owner: u32, s: RingSwitch) -> Result<(), String> {
        let ch = self.channels.get_mut(&owner).ok_or("the deferred object's channel is gone")?;
        if ch.mirrored {
            return Err("the owner runs on the host".into());
        }
        if ch.ring_switches.iter().any(|r| r.api == s.api) {
            return Err("deferred API handle already registered".into());
        }
        ch.ring_switches.push(s);
        Ok(())
    }

    /// A REMOVE_API of a registered ring migration; whether it was one.
    pub fn remove_ring_switch(&mut self, owner: u32, api: u32) -> bool {
        self.channels.get_mut(&owner).is_some_and(|ch| {
            let n = ch.ring_switches.len();
            ch.ring_switches.retain(|r| r.api != api);
            ch.ring_switches.len() != n
        })
    }

    /// Channel `chid` moves to a new ring now: its USERD, GPFIFO and entry count, and, for a
    /// software channel, the device's position (the new USERD's GPGet, where the guest starts
    /// it). For a mirrored channel it is the registry's view after the host moved (mirror.rs
    /// `settle_migrations`, `migrate_now`).
    #[allow(clippy::too_many_arguments)]
    pub fn switch_ring(
        &mut self,
        chid: u32,
        generation: Option<u64>,
        userd: Target,
        gpfifo_va: u64,
        entries: u32,
        get: u32,
    ) -> Result<String, String> {
        let ch = self
            .channels
            .get_mut(&chid)
            .filter(|c| generation.is_none_or(|g| g == c.generation))
            .ok_or_else(|| format!("chid {chid}: gone or replaced"))?;
        if get >= entries {
            return Err(format!("chid {chid}: GPGet {get} is outside the new {entries}-entry ring"));
        }
        let note = format!(
            "chid {chid}: ring switched at gp {} of {} entries (GPFIFO va {:#x}) to gp {get} of {entries} (GPFIFO va {gpfifo_va:#x}), USERD {:?} -> {userd:?}",
            ch.gp_get, ch.gpfifo_entries, ch.gpfifo_va, ch.userd
        );
        ch.userd = Some(userd);
        ch.gpfifo_va = gpfifo_va;
        ch.gpfifo_entries = entries;
        if !ch.mirrored {
            ch.gp_get = get;
            ch.gp_put_seen = get;
            ch.fetched = None;
            ch.resume = None;
        }
        Ok(note)
    }

    /// Software acquires may wait for a host GPU write without another guest doorbell.
    pub fn blocked_software_channels(&self) -> Vec<u32> {
        self.channels
            .values()
            .filter(|ch| !ch.mirrored && !ch.software_failed && (ch.resume.is_some() || ch.budget_stop))
            .map(|ch| ch.chid)
            .collect()
    }

    /// Whether the client allocated VA space `key` with replayable faults
    /// (`NV_VASPACE_ALLOCATION_FLAGS_ENABLE_PAGE_FAULTING`, nvos.h) and gave it a root of its own:
    /// one of nvidia-uvm's.
    pub fn vas_faults(&self, key: (u32, u32)) -> bool {
        const ENABLE_PAGE_FAULTING: u32 = 1 << 6;
        let k = self.resolve(key);
        self.root_entries.contains_key(&k)
            && self.vas_params.get(&k).is_some_and(|p| rd32(p, 4) & ENABLE_PAGE_FAULTING != 0)
    }

    pub fn vas_root(&self, key: (u32, u32)) -> Option<Target> {
        self.vaspaces.get(&self.resolve(key)).copied().flatten()
    }

    /// Entries of the root page directory of a VAS (4 for the 49-bit format when a
    /// control said so; 1 otherwise).
    pub fn root_entries(&self, key: (u32, u32)) -> u32 {
        self.root_entries
            .get(&self.resolve(key))
            .copied()
            .unwrap_or(1)
            .max(1)
    }

    pub fn channel(&self, chid: u32) -> Option<&Channel> {
        self.channels.get(&chid)
    }

    /// The guest's `FERMI_VASPACE_A` parameters and its `COPY_SERVER_RESERVED_PDES`
    /// parameters for a VAS (resolved through aliases).
    pub fn vas_replay(&self, key: (u32, u32)) -> (Option<&[u8]>, Option<&[u8]>) {
        let k = self.resolve(key);
        (
            self.vas_params.get(&k).map(Vec::as_slice),
            self.server_pdes.get(&k).map(Vec::as_slice),
        )
    }

    /// The channel's run state (`mirrored`, `stopped`, ...). Its identity (`h_client`,
    /// `h_object`, `h_parent`, `vas`) is a set-B input ([`Self::set_b_generation`]) that only
    /// the `record_*` calls change.
    pub fn channel_mut(&mut self, chid: u32) -> Option<&mut Channel> {
        self.channels.get_mut(&chid)
    }

    /// Whether submitted software work has finished. Unrung guest stores are not a
    /// submission; GSP's idle RPC additionally reads the current USERD pointers.
    pub fn software_channel_idle(&self, chid: u32) -> Option<bool> {
        let ch = self.channels.get(&chid)?;
        if ch.mirrored {
            return None;
        }
        Some(
            !ch.software_failed
                && ch.resume.is_none()
                && ch.acquire_wait.is_none()
                && !ch.budget_stop
                && ch.deferred.is_none()
                && ch.gp_get == ch.gp_put_seen % ch.gpfifo_entries.max(1),
        )
    }

    /// The channel and its USERD GPPut as the guest published it, when both are known. A
    /// USERD in VRAM is read through the FB store's watched copy (`FakeFb::watched_dword`,
    /// a map lookup after the first read); one in guest RAM is read directly.
    fn gp_put_of(&self, mem: &GpuMem, chid: u32) -> Option<(&Channel, u32)> {
        let ch = self.channels.get(&chid)?;
        let v = match ch.userd? {
            Target::Fb(pa) => mem.fb.watched_dword(pa + USERD_GP_PUT)?,
            Target::Sys(pa) => mem.read_u32(Target::Sys(pa + USERD_GP_PUT))?,
            t => mem.read_u32(t)?,
        };
        Some((ch, v))
    }

    /// Whether the guest has published GPFIFO entries the device has neither run nor
    /// forwarded: for a software channel GPGet is behind GPPut, for a mirrored one GPPut
    /// moved since its last doorbell ([`Self::note_rung`]). A channel the guest never
    /// rang has GPPut 0 on both sides and is not pending, so a token-less doorbell
    /// (ctrl.rs `doorbell_pending`) never creates a host mirror for it. One FB-store or
    /// guest-RAM read per call.
    pub fn pending(&self, mem: &GpuMem, chid: u32) -> bool {
        self.gp_put_of(mem, chid).is_some_and(|(ch, gp_put)| ch.behind(gp_put))
    }

    /// Those of `chids` that are [`Self::pending`], for one look at all of them.
    pub fn pending_of(&self, mem: &GpuMem, chids: impl Iterator<Item = u32>) -> Vec<u32> {
        let (mut chs, mut puts, mut found) = (Vec::new(), Vec::new(), Vec::new());
        for ch in chids.filter_map(|c| self.channels.get(&c)) {
            match ch.userd {
                Some(Target::Fb(pa)) => {
                    chs.push(ch);
                    puts.push(pa + USERD_GP_PUT);
                }
                _ if self.pending(mem, ch.chid) => found.push(ch.chid),
                _ => {}
            }
        }
        for (ch, put) in chs.iter().zip(mem.fb.watched_dwords(&puts)) {
            if put.is_some_and(|p| ch.behind(p)) {
                found.push(ch.chid);
            }
        }
        found
    }

    /// The channels rung within `age` that have a doorbell unrung. One that stopped half way and
    /// that somebody continues when it can go on has none.
    pub fn pending_within(&self, mem: &GpuMem, age: std::time::Duration, skip: &[u32]) -> Vec<u32> {
        self.pending_of(mem, self.rung_within(age).filter(|c| !skip.contains(c) && !self.channels[c].continued()))
    }

    /// What [`Self::pending_within`] looks at, of the channels with their USERD in guest RAM: the
    /// channel, the address of its GPPut and the value that says that nothing waits. For a look
    /// without the device (early.rs).
    pub fn watch_within(&self, age: std::time::Duration) -> Vec<(u32, u64, u32)> {
        let now = std::time::Instant::now();
        self.channels
            .values()
            .filter(|c| c.rung_at.is_some_and(|t| now.saturating_duration_since(t) < age) && !c.continued())
            .filter_map(|c| match (c.userd?, if c.mirrored { c.gp_put_seen } else { c.gp_get }) {
                // Forgotten ([`Self::forget_rung`]): no value says it.
                (_, u32::MAX) => None,
                (Target::Sys(pa), seen) => Some((c.chid, pa + USERD_GP_PUT, seen)),
                _ => None,
            })
            .collect()
    }

    /// Whether the device ran a channel itself within `age`.
    pub fn ran_within(&self, age: std::time::Duration) -> bool {
        self.channels.values().any(|c| !c.mirrored && c.rung_at.is_some_and(|t| t.elapsed() < age))
    }

    /// `chid` was rung without a look at its GPPut (early.rs): the next scan rings it once more,
    /// whatever GPPut says, for it may have come around to the last value noted.
    pub fn forget_rung(&mut self, chid: u32) {
        if let Some(ch) = self.channels.get_mut(&chid).filter(|c| c.mirrored) {
            ch.gp_put_seen = u32::MAX;
        }
    }

    /// Record the guest's GPPut at a doorbell of `chid`: every doorbell path calls this
    /// before it rings, and [`Self::pending`] compares against it.
    pub fn note_rung(&mut self, mem: &GpuMem, chid: u32) {
        // Only the token-less ioeventfd reader compares against `gp_put_seen` (`pending`),
        // and it excludes the token pool (main.rs): with the pool on, the fast ring path
        // (launch.rs `FAST_ENV`) spares the read, an uncached one for a USERD in the pool.
        if crate::launch::fast()
            && !self.scanned
            && self.tokens.is_some()
            && self.channels.get(&chid).is_some_and(|ch| ch.mirrored)
        {
            return;
        }
        // A software push stopped half way goes on without a look at GPPut, and looks when it is
        // through ([`Self::run`]).
        if self.channels.get(&chid).is_some_and(|ch| !ch.mirrored && ch.stopped_in_push()) {
            return;
        }
        if let Some((_, gp_put)) = self.gp_put_of(mem, chid) {
            if let Some(ch) = self.channels.get_mut(&chid) {
                ch.gp_put_seen = gp_put;
                ch.gp_put_fresh = true;
                ch.rung_at = self.scanned.then(std::time::Instant::now);
            }
        }
    }

    /// The channels whose last full ring is younger than `age`.
    pub fn rung_within(&self, age: std::time::Duration) -> impl Iterator<Item = u32> + '_ {
        self.channels.values().filter(move |c| c.rung_at.is_some_and(|t| t.elapsed() < age)).map(|c| c.chid)
    }

    /// Whether the card's GPGet of mirrored channel `chid` is behind the guest's GPPut.
    pub fn unfetched(&self, mem: &GpuMem, chid: u32) -> Option<bool> {
        let ch = self.channels.get(&chid)?;
        // GPGet and GPPut are one aligned qword: one read, which costs a microsecond in VRAM.
        const _: () = assert!(USERD_GP_GET % 8 == 0 && USERD_GP_PUT == USERD_GP_GET + 4);
        let at = match ch.userd? {
            Target::Fb(pa) => Target::Fb(pa + USERD_GP_GET),
            Target::Sys(pa) => Target::Sys(pa + USERD_GP_GET),
            _ => return None,
        };
        let mut b = [0u8; 8];
        if !mem.read(at, &mut b) {
            return None;
        }
        Some(ch.mirrored && b[..4] != b[4..])
    }

    /// `(hVASpace, engineType)` of a guest TSG.
    pub fn tsg(&self, key: (u32, u32)) -> Option<(u32, u32)> {
        self.tsgs.get(&key).copied()
    }

    /// Retire only the old owned allocation and its children. The generation check
    /// preserves a replacement already installed by another allocation path.
    pub fn retire_tsg_allocation(&mut self, key: (u32, u32), generation: u64) -> bool {
        if self.tsg_policy.get(&key).is_none_or(|p| p.generation != generation) {
            return false;
        }
        self.retire_owned_channels(key.0, key.1, false);
        self.tsgs.remove(&key);
        self.tsg_ids.remove(&key);
        self.tsg_policy.remove(&key);
        self.promoted.remove(&key);
        self.retain_live_preemption();
        self.set_b_changed();
        true
    }

    // Shared by real FREE and accepted TSG replacement. Replacement always uses
    // object scope, even if an unusual guest tuple has hObject == hClient.
    fn retire_owned_channels(&mut self, h_client: u32, h_object: u32, all: bool) {
        let owned = |c: &Channel| c.h_client == h_client
            && (all || c.h_object == h_object || c.h_parent == h_object);
        if let Some(pool) = self.tokens.as_mut() {
            for c in self.channels.values().filter(|c| owned(c)) {
                pool.release(c.chid);
            }
        }
        // Its memory may be somebody else's as soon as the channel is gone.
        for c in self.channels.values().filter(|c| owned(c)) {
            let wait = c.ce.device_wait.as_ref().map(|w| (&w.engine, w.seq));
            let batch = c.ce.batch.as_ref().and_then(|b| b.push.as_ref()).map(|(e, seq)| (e, *seq));
            for (engine, seq) in wait.into_iter().chain(batch) {
                engine.lock().unwrap_or_else(|e| e.into_inner()).drain(seq);
            }
        }
        self.channels.retain(|_, c| !owned(c));
    }

    fn retain_live_preemption(&mut self) {
        if !self.preempt.is_empty() {
            let (tsgs, channels) = (&self.tsgs, &self.channels);
            self.preempt.retain(|k| tsgs.contains_key(k)
                || channels.values().any(|c| (c.h_client, c.h_object) == *k));
        }
        // A ZCULL binding lives as long as its guest TSG or bare channel too (zcull.rs).
        if !self.zcull.is_empty() {
            let (tsgs, channels) = (&self.tsgs, &self.channels);
            self.zcull.retain(|k| tsgs.contains_key(k)
                || channels.values().any(|c| (c.h_client, c.h_object) == *k));
        }
    }

    /// Identity of the current owned TSG, or a bare channel's internal TSG.
    pub fn tsg_generation(&self, key: (u32, u32)) -> Option<u64> {
        let key = self.resolve(key);
        self.tsg_policy.get(&key).map(|p| p.generation).or_else(|| {
            self.channels.values().find(|c| (c.h_client, c.h_object) == key
                && !self.tsgs.contains_key(&(c.h_client, c.h_parent))).map(|c| c.generation)
        })
    }

    pub fn timeslice_desired(&self, key: (u32, u32)) -> Option<TimesliceRequest> {
        self.tsg_policy.get(&self.resolve(key))?.desired
    }

    /// Commit only an accepted SET; host refusal leaves both desired and revision intact.
    pub fn accept_timeslice(&mut self, key: (u32, u32), microseconds: u64) -> Option<TimesliceRequest> {
        let key = self.resolve(key);
        let p = self.tsg_policy.get_mut(&key)?;
        let request = TimesliceRequest {
            generation: p.generation,
            revision: p.desired.map_or(1, |r| r.revision.checked_add(1)
                .expect("TSG timeslice revision exhausted")),
            microseconds,
        };
        p.desired = Some(request);
        Some(request)
    }

    /// The channel's VAS key as the registry resolves it (through DUP aliases), with
    /// the default-VAS fallback of the software executor.
    pub fn vas_key_of(&self, ch: &Channel) -> Option<(u32, u32)> {
        if let Some(k) = ch.vas {
            let r = self.resolve(k);
            if self.vaspaces.get(&r).copied().flatten().is_some() {
                return Some(r);
            }
        }
        // A channel naming no VAS runs in its device's default VAS. SET_DEFAULT_VASPACE
        // associates a private VAS object; the GPU_DEVICE path keeps an internal default
        // under the device key after its transient VAS handle is freed.
        if ch.vas.is_none() {
            if let Some(k) = self.device_default_key(ch.h_client, ch.h_parent) {
                return Some(k);
            }
            if let Some(k) = self.client_default_key(ch.h_client) {
                return Some(k);
            }
            if let Some(k) = self.shared_default_key(ch.h_client) {
                return Some(k);
            }
        }
        let mut roots = self
            .vaspaces
            .iter()
            .filter(|((c, _), r)| *c == ch.h_client && r.is_some());
        match (roots.next(), roots.next()) {
            (Some((k, _)), None) => Some(*k),
            _ => None,
        }
    }

    /// The live VAS key associated with one device, or the internal default kept under
    /// the device key after the kernel's transient GPU_DEVICE handle was freed.
    fn device_default_key(&self, h_client: u32, h_device: u32) -> Option<(u32, u32)> {
        let dev = (h_client, h_device);
        self.default_vas
            .get(&dev)
            .map(|k| self.resolve(*k))
            .or_else(|| self.vaspaces.contains_key(&dev).then_some(dev))
    }

    /// The one device default of a client. The `client_device` path is exact; the scans
    /// retain compatibility with older/internal flows that only announced a GPU_DEVICE VAS.
    fn client_default_key(&self, h_client: u32) -> Option<(u32, u32)> {
        if let Some(&dev) = self.client_device.get(&h_client) {
            if let Some(k) = self.device_default_key(h_client, dev) {
                return Some(k);
            }
        }
        let mut explicit = self
            .default_vas
            .iter()
            .filter(|((c, _), _)| *c == h_client)
            .map(|(_, k)| self.resolve(*k));
        match (explicit.next(), explicit.next()) {
            (Some(k), None) => return Some(k),
            (Some(_), Some(_)) => return None,
            _ => {}
        }
        let mut internal = self
            .device_vas
            .iter()
            .filter(|((c, _), _)| *c == h_client)
            .map(|(_, d)| (h_client, *d))
            .filter(|k| self.vaspaces.contains_key(k));
        match (internal.next(), internal.next()) {
            (Some(k), None) => Some(k),
            _ => None,
        }
    }

    /// The VAS a (possibly duplicated) handle stands for.
    pub fn resolve(&self, mut key: (u32, u32)) -> (u32, u32) {
        for _ in 0..4 {
            match self.aliases.get(&key) {
                Some(k) => key = *k,
                None => break,
            }
        }
        key
    }

    /// `DUP_OBJECT` (rpc_dup_object_v03_00): remember a duplicated VA space.
    /// Returns a note when the source is a VAS the registry knows.
    pub fn record_dup(&mut self, dst: (u32, u32), src: (u32, u32)) -> Option<String> {
        let src = self.resolve(src);
        if !self.vaspaces.contains_key(&src) {
            return None;
        }
        self.aliases.insert(dst, src);
        self.set_b_changed();
        Some(format!(
            "vaspace alias {:#x}/{:#x} -> {:#x}/{:#x} [guest]",
            dst.0, dst.1, src.0, src.1
        ))
    }

    /// The generation of what a shadow root's set B is computed from here (the channels,
    /// how their VA spaces resolve to a root, their promoted buffers): while it stands, so
    /// does set B (mirror.rs `SetBStamp`).
    pub fn set_b_generation(&self) -> u64 {
        self.set_b_gen
    }

    /// Whether another channel for which `is` holds runs in `ch`'s address space. Every doorbell
    /// of the Windows kernel driver's channels asks, so the answer is kept while the channels
    /// and their address spaces stay as they are; `is` must be the same question every time.
    pub fn shares_root_with(&self, ch: &Channel, is: impl Fn(&Channel) -> bool) -> bool {
        let mut kept = self.shares_root.borrow_mut();
        if kept.0 != self.set_b_gen {
            *kept = (self.set_b_gen, BTreeMap::new());
        }
        *kept.1.entry(ch.chid).or_insert_with(|| {
            let root = self.root_of(ch);
            root.is_some() && self.channels.values().any(|c| c.chid != ch.chid && is(c) && self.root_of(c) == root)
        })
    }

    /// A set-B input changed ([`Self::set_b_gen`]).
    fn set_b_changed(&mut self) {
        self.set_b_gen = crate::ptcache::fresh_generation();
    }

    /// The sizes of the set-B inputs [`Self::record_free`] only removes from: a change of
    /// one of them is a removal.
    fn set_b_shape(&self) -> [usize; 8] {
        [
            self.channels.len(),
            self.vaspaces.len(),
            self.aliases.len(),
            self.promoted.len(),
            self.device_vas.len(),
            self.default_vas.len(),
            self.client_device.len(),
            self.client_share.len(),
        ]
    }

    /// The promoted context buffers of a channel or TSG (part 2 input).
    pub fn promoted(&self, key: (u32, u32)) -> Option<&BTreeMap<u16, PromoteEntry>> {
        self.promoted.get(&key)
    }

    /// `GPU_PROMOTE_CTX`: record the entries (the reply is the echo).
    pub fn record_promote_ctx(&mut self, params: &[u8]) -> String {
        let key = (
            rd32(params, v::PROMOTE_H_CHAN_CLIENT),
            rd32(params, v::PROMOTE_H_OBJECT),
        );
        let n = (rd32(params, v::PROMOTE_ENTRY_COUNT) as usize).min(v::PROMOTE_MAX_ENTRIES);
        self.set_b_changed();
        let map = self.promoted.entry(key).or_default();
        let mut desc = Vec::new();
        for i in 0..n {
            let o = v::PROMOTE_ENTRIES + v::PROMOTE_ENTRY_SIZE * i;
            if o + v::PROMOTE_ENTRY_SIZE > params.len() {
                break;
            }
            let (pa, va, size) = (rd64(params, o), rd64(params, o + 8), rd64(params, o + 16));
            let attr = rd32(params, o + 24);
            let id = u16::from_le_bytes([params[o + 28], params[o + 29]]);
            let (init, nonmapped) = (params[o + 30] != 0, params[o + 31] != 0);
            let e = map.entry(id).or_insert_with(|| PromoteEntry {
                buffer_id: id,
                ..Default::default()
            });
            if pa != 0 {
                e.phys = Some((pa, attr));
            }
            if va != 0 && !nonmapped {
                e.virt = Some(va);
            }
            e.size = e.size.max(size);
            e.initialize |= init;
            e.nonmapped |= nonmapped;
            desc.push(format!(
                "{id}: pa {pa:#x} attr {attr:#x} va {va:#x} size {size:#x}{}{}",
                if init { " init" } else { "" },
                if nonmapped { " nonmapped" } else { "" }
            ));
        }
        // A falcon engine (NVENC, NVDEC) on a VAS the kernel manages promotes its one
        // context buffer by VA alone: entryCount 0, virtAddress and size at the top level
        // (falcon/kernel_falcon.c:217-271). The shadow keeps that range out of the
        // guest's set A, as it does GR's set B (mirror.rs `gr_shadow_doorbell`).
        let top_va = rd64(params, v::PROMOTE_VIRT_ADDRESS);
        if n == 0 && top_va != 0 {
            let size = rd64(params, v::PROMOTE_SIZE);
            map.insert(
                PROMOTE_ID_FALCON_CTX,
                PromoteEntry {
                    buffer_id: PROMOTE_ID_FALCON_CTX,
                    virt: Some(top_va),
                    size,
                    ..Default::default()
                },
            );
            desc.push(format!("falcon context va {top_va:#x} size {size:#x}"));
        }
        format!(
            "promote ctx engineType {:#x} for {:#x}/{:#x}: {n} entries [{}] [guest, recorded]",
            rd32(params, v::PROMOTE_ENGINE_TYPE),
            key.0,
            key.1,
            desc.join("; ")
        )
    }

    /// The device clock's epoch (the usermode page publishes against it, um_page.rs).
    pub fn epoch(&self) -> Option<std::time::Instant> {
        self.start
    }

    /// Logical GSP OS time in ns. GPU timestamps use `gpu_now_ns`.
    pub fn now_ns(&self) -> u64 {
        self.start.map_or(0, |s| s.elapsed().as_nanos() as u64)
    }

    /// The card's time and `CLOCK_MONOTONIC`'s at one moment, for comparisons. The card's is
    /// read once a millisecond, three bus round trips: the two run apart by less than a
    /// microsecond in between.
    pub fn both_clocks(&self) -> (u64, u64) {
        const AGAIN: u64 = 1_000_000;
        let host = crate::uvmhost::now_ns();
        let (gpu, at) = match self.clocks.get() {
            (gpu, at) if at != 0 && host.wrapping_sub(at) < AGAIN => (gpu, at),
            _ => (self.gpu_now_ns(), crate::uvmhost::now_ns()),
        };
        self.clocks.set((gpu, at));
        let host = host.max(at);
        (gpu + (host - at), host)
    }

    /// GPU timestamps use the physical timer with host execution; GSP OS time
    /// continues to use `now_ns`. The provider survives function reset.
    pub fn gpu_now_ns(&self) -> u64 {
        self.gpu_clock.as_ref().map_or_else(|| self.now_ns(), |c| c.now_ns())
    }

    pub fn uses_physical_gpu_clock(&self) -> bool {
        self.gpu_clock.as_ref().is_some_and(|clock| clock.is_physical())
    }

    pub fn gpu_clock(&self) -> crate::gpuclock::GpuClock {
        self.gpu_clock.clone().unwrap_or_else(||
            crate::gpuclock::GpuClock::emulated(self.start.unwrap_or_else(device_epoch)))
    }

    pub fn set_gpu_clock(&mut self, clock: crate::gpuclock::GpuClock) {
        self.gpu_clock = Some(clock);
        self.clocks.set((0, 0));
    }

    /// Whether an allocation this module would record is beyond what it keeps for a guest
    /// (limits.rs; `channels`: the channel IDs the device announced). `None`: record it.
    pub fn refuse_alloc(
        &self,
        h_client: u32,
        h_parent: u32,
        h_class: u32,
        params: &[u8],
        channels: u32,
    ) -> Option<crate::limits::Refusal> {
        use crate::hostfloor::INSUFFICIENT_RESOURCES;
        use crate::limits::{Refusal, MAX_CHANNELS, MAX_ENGINE_OBJECTS_PER_CHANNEL, MAX_KEPT_PARAMS, NO_FREE_FIFOS};
        let too_long = || {
            (params.len() > MAX_KEPT_PARAMS).then(|| {
                let why = format!("{} bytes of parameters, {MAX_KEPT_PARAMS} are kept", params.len());
                Refusal::new(crate::msgq::NV_ERR_INVALID_PARAM_STRUCT, "allocation parameters", why)
            })
        };
        match h_class {
            FERMI_VASPACE_A => too_long(),
            // A group without a channel is worth nothing: the channels' number does for both.
            KEPLER_CHANNEL_GROUP_A => (self.tsgs.len() >= MAX_CHANNELS).then(|| {
                Refusal::new(INSUFFICIENT_RESOURCES, "guest channel groups", format!("{MAX_CHANNELS} are live"))
            }),
            c if c == self.classes.gpfifo => {
                let chid = chid_of(rd32(params, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_flags));
                if chid >= channels {
                    return Some(Refusal::new(NO_FREE_FIFOS, "guest channel IDs", format!("chid {chid} of {channels}")));
                }
                let engine_type = rd32(params, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_engineType);
                let Some(key) = self.channel_key(chid, engine_type) else {
                    return Some(Refusal::new(NO_FREE_FIFOS, "guest runlist", format!("engine type {engine_type:#x} has no supported runlist")));
                };
                (self.channels.len() >= MAX_CHANNELS && !self.channels.contains_key(&key))
                    .then(|| Refusal::new(NO_FREE_FIFOS, "guest channels", format!("{MAX_CHANNELS} are live")))
            }
            _ => {
                let ch = self
                    .channels
                    .values()
                    .find(|c| c.h_client == h_client && c.h_object == h_parent)?;
                if ch.engine_objects.len() >= MAX_ENGINE_OBJECTS_PER_CHANNEL {
                    let why = format!("chid {} has {MAX_ENGINE_OBJECTS_PER_CHANNEL}", ch.chid);
                    return Some(Refusal::new(INSUFFICIENT_RESOURCES, "engine objects of a channel", why));
                }
                too_long()
            }
        }
    }

    /// Record an allocation of one of the classes this module cares about.
    /// Returns a note for the trace, or `None` for other classes.
    pub fn record_alloc(
        &mut self,
        h_client: u32,
        h_parent: u32,
        h_object: u32,
        h_class: u32,
        params: &[u8],
    ) -> Option<String> {
        // Retire an old TSG and its members before installing any replacement.
        // New channel/TSG allocations below must survive post-allocation cleanup.
        if let Some(generation) = self.tsg_policy.get(&(h_client, h_object)).map(|p| p.generation) {
            self.retire_tsg_allocation((h_client, h_object), generation);
        }
        match h_class {
            NV01_DEVICE_0_CLASS => {
                // A client handle can be reused after FREE. Every new device allocation
                // replaces its sharing relationship, including an unshared allocation.
                self.set_b_changed();
                if let Some(old) = self.client_device.insert(h_client, h_object) {
                    if old != h_object {
                        self.default_vas.remove(&(h_client, old));
                    }
                }
                self.client_share.remove(&h_client);
                let share = rd32(params, 4);
                if share != 0 && share != h_client {
                    self.client_share.insert(h_client, share);
                    return Some(format!(
                        "device {h_object:#x} shares the VA space of client {share:#x} [guest]"
                    ));
                }
                None
            }
            FERMI_VASPACE_A => {
                // NV_VASPACE_ALLOCATION_PARAMETERS.index @0; GPU_DEVICE 3 (nvos.h:3178).
                if rd32(params, 0) == VAS_INDEX_GPU_DEVICE {
                    self.device_vas.insert((h_client, h_object), h_parent);
                }
                self.vaspaces.insert((h_client, h_object), None);
                self.set_b_changed();
                self.vas_params
                    .insert((h_client, h_object), params.to_vec());
                Some(format!(
                    "vaspace {h_object:#x} recorded (flags {:#x}, vaSize {:#x}, internal {:#x}..{:#x}, bigPage {:#x}) [guest]",
                    rd32(params, 4),
                    rd64(params, 8),
                    rd64(params, 16),
                    rd64(params, 24),
                    rd32(params, 32)
                ))
            }
            FERMI_CONTEXT_SHARE_A => {
                let share = CtxShare {
                    vas: rd32(params, CTXSHARE_HVASPACE),
                    subctx: subctx_of(rd32(params, CTXSHARE_FLAGS), rd32(params, CTXSHARE_SUBCTX_ID)),
                };
                self.ctxshares.insert((h_client, h_object), share);
                Some(format!(
                    "ctxshare {h_object:#x} vaspace {:#x} flags {:#x} subctxId {:#x} [guest]",
                    share.vas,
                    rd32(params, CTXSHARE_FLAGS),
                    rd32(params, CTXSHARE_SUBCTX_ID)
                ))
            }
            KEPLER_CHANNEL_GROUP_A => {
                let vas = rd32(params, TSG_HVASPACE);
                let engine = rd32(params, TSG_ENGINE_TYPE);
                self.tsgs.insert((h_client, h_object), (vas, engine));
                self.allocation_generation = self.allocation_generation.checked_add(1)
                    .expect("allocation generation exhausted");
                self.tsg_policy.insert((h_client, h_object), TsgPolicy {
                    generation: self.allocation_generation, desired: None,
                });
                self.tsg_ids.remove(&(h_client, h_object));
                // 615 appends internalFlags (28 bytes; 610 has 20 and no such field).
                let grp = crate::ver::layouts()
                    .tsg_internal_flags
                    .filter(|&off| params.len() >= off + 4)
                    .map(|off| rd32(params, off))
                    .filter(|f| f & (1 << 16) != 0)
                    .map(|f| f & 0xFFFF);
                if let Some(id) = grp {
                    self.tsg_ids.insert((h_client, h_object), id);
                }
                Some(format!(
                    "tsg {h_object:#x} engineType {engine:#x} vaspace {vas:#x}{} [guest]",
                    grp.map_or(String::new(), |id| format!(" grpID {id} (kernel-assigned)"))
                ))
            }
            c if c == self.classes.gpfifo => {
                self.allocation_generation = self
                    .allocation_generation
                    .checked_add(1)
                    .expect("channel generation exhausted");
                let flags = rd32(params, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_flags);
                let chid = chid_of(flags);
                let engine_type = rd32(params, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_engineType);
                let key = self.channel_key(chid, engine_type)?;
                let own_vas = rd32(params, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_hVASpace);
                let ctxshare = rd32(
                    params,
                    <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_hContextShare,
                );
                let share = self.ctxshares.get(&(h_client, ctxshare)).copied();
                // The channel's own VAS, else its TSG's, else its context share's.
                let vas = if own_vas != 0 {
                    Some((h_client, own_vas))
                } else {
                    self.tsgs
                        .get(&(h_client, h_parent))
                        .map(|(v, _)| *v)
                        .filter(|v| *v != 0)
                        .or_else(|| share.map(|s| s.vas).filter(|v| *v != 0))
                        .map(|v| (h_client, v))
                };
                let ch = Channel {
                    h_client,
                    h_object,
                    h_parent,
                    engine_objects: Vec::new(),
                    engine_object_handles: Vec::new(),
                    software_objects: BTreeMap::new(),
                    next_software_object: 1,
                    software_object_model_valid: true,
                    mirrored: false,
                    stopped: false,
                    ended: false,
                    chid: key,
                    generation: self.allocation_generation,
                    engine_type,
                    alloc_flags: flags,
                    subctx: share.and_then(|s| s.subctx),
                    gpfifo_va: rd64(
                        params,
                        <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_gpFifoOffset,
                    ),
                    gpfifo_entries: rd32(
                        params,
                        <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_gpFifoEntries,
                    ),
                    pb_segment_base: 0,
                    userd: mem_desc(params, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_userdMem),
                    vas,
                    error_notifier: mem_desc(
                        params,
                        <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_errorNotifierMem,
                    ),
                    structures: [
                        (<Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_instanceMem, 0x1000),
                        (<Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_ramfcMem, 0x200),
                        (<Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_mthdbufMem, 0),
                    ]
                    .into_iter()
                    .filter_map(|(off, least)| {
                        let t = mem_desc(params, off)?;
                        // A guest's size is bounded (a method buffer is some pages).
                        let size = rd64(params, off + v::MEM_DESC_SIZE).clamp(least, 1 << 24);
                        (size > 0).then_some((t, size))
                    })
                    .collect(),
                    internal_tsg_id: Some(rd32(
                        params,
                        <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_internalFlags,
                    ))
                    .filter(|f| f & (1 << 24) != 0)
                    .map(|f| (f >> 8) & 0xFFFF),
                    alloc_privilege: rd32(
                        params,
                        <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_internalFlags,
                    ) & 3,
                    gp_get: 0,
                    gp_put_seen: 0,
                    gp_put_fresh: false,
                    fetched: None,
                    rung_at: None,
                    resume: None,
                    objects: [0; 8],
                    ce: CeState { chid: key, ..Default::default() },
                    compute: ComputeState::default(),
                    host: HostState::default(),
                    strict_reports: [StrictReportState::default(); 8],
                    entries_done: 0,
                    methods_done: 0,
                    launches_refused: 0,
                    tlb_invalidates: Vec::new(),
                    fault_ops: Vec::new(),
                    fault_cancel: [0; 2],
                    software_failed: false,
                    software_failure: None,
                    software_nonstall: false,
                    software_fb_range: None,
                    ce_slice: CE_SLICE,
                    budget_stop: false,
                    shadow_wait: None,
                    fault_wait: false,
                    deferred_management: false,
                    deferred: None,
                    acquire_wait: None,
                    ring_switches: Vec::new(),
                    switched: Vec::new(),
                };
                let mut note = format!(
                    "channel {h_object:#x} chid {chid} slot {key} engineType {:#x} gpfifo va {:#x} x {} userd {:?} vaspace {:?} errorNotifier {:?}{} alloc_flags {flags:#x} [guest]",
                    ch.engine_type,
                    ch.gpfifo_va,
                    ch.gpfifo_entries,
                    ch.userd,
                    ch.vas,
                    ch.error_notifier,
                    ch.internal_tsg_id
                        .map_or(String::new(), |id| format!(" internal TSG {id}"))
                );
                // A ChID the guest reuses without a FREE the device saw: the old
                // channel's pool token must not ring the new one.
                if let Some(t) = self.tokens.as_mut().and_then(|p| p.release(key)) {
                    note.push_str(&format!(
                        "; doorbell token {t:#x} of the previous chid {chid} released"
                    ));
                }
                self.channels.insert(key, ch);
                self.set_b_changed();
                Some(note)
            }
            // An engine object (copy, compute, the UVM SW class, ...) under a channel:
            // kept with its parameters for the host mirror.
            _ => {
                let classes = self.classes;
                self.channels
                    .values()
                    .find(|c| c.h_client == h_client && c.h_object == h_parent)?;
                // A duplicate live identity is invalid and should be rejected by the
                // dispatcher before mutation. Keep this registry internally coherent if
                // a caller nevertheless replaces one, including across channel parents.
                for old in self
                    .channels
                    .values_mut()
                    .filter(|c| c.h_client == h_client)
                {
                    if let Some(i) = old
                        .engine_object_handles
                        .iter()
                        .position(|h| *h == h_object)
                    {
                        let handle = old.engine_object_handles[i];
                        old.software_objects.retain(|_, (h, _)| *h != handle);
                        old.engine_object_handles.remove(i);
                        old.engine_objects.remove(i);
                    }
                }
                let ch = self
                    .channels
                    .values_mut()
                    .find(|c| c.h_client == h_client && c.h_object == h_parent)?;
                let known_hardware = matches!(h_class, 0xa140 | 0x902d | 0xc597)
                    || h_class == classes.copy
                    || h_class == classes.compute;
                if h_class == 0x5080 || h_class == classes.uvm_sw {
                    let id = ch.next_software_object;
                    if id != 0 {
                        ch.next_software_object = id.checked_add(1).unwrap_or(0);
                        ch.software_objects.insert(id, (h_object, h_class));
                    } else {
                        ch.software_object_model_valid = false;
                    }
                } else if !known_hardware {
                    ch.software_object_model_valid = false;
                }
                ch.engine_object_handles.push(h_object);
                ch.engine_objects.push((h_class, params.to_vec()));
                Some(format!(
                    "engine object class {h_class:#x} on chid {} ({} bytes of params) [guest]",
                    ch.chid,
                    params.len()
                ))
            }
        }
    }

    /// The TSG id the kernel assigned to TSG `key` (615), or the internal TSG of a bare
    /// channel `key`.
    pub fn tsg_id(&self, key: (u32, u32)) -> Option<u32> {
        self.tsg_ids.get(&key).copied().or_else(|| {
            self.channels
                .values()
                .find(|c| (c.h_client, c.h_object) == key)
                .and_then(|c| c.internal_tsg_id)
        })
    }

    /// The guest object a host TSG would stand for when a control names `(h_client,
    /// handle)`: a guest TSG itself, the TSG of a member channel, or a bare channel (its
    /// own TSG), as mirror.rs `tsg_key_of` names it. `None`: no such TSG or channel.
    pub fn tsg_guest_of(&self, h_client: u32, handle: u32) -> Option<(u32, u32)> {
        if self.tsgs.contains_key(&(h_client, handle)) {
            return Some((h_client, handle));
        }
        let ch = self
            .channels
            .values()
            .find(|c| (c.h_client, c.h_object) == (h_client, handle))?;
        Some(if self.tsgs.contains_key(&(ch.h_client, ch.h_parent)) {
            (ch.h_client, ch.h_parent)
        } else {
            (ch.h_client, ch.h_object)
        })
    }

    /// Record the guest's `GR_SET_CTXSW_PREEMPTION_MODE` of client `h_client` (preempt.rs)
    /// under the guest object its hChannel stands for. Returns that object (`None`: the
    /// handle names no TSG or channel of this device), the merged record and whether the
    /// payload shape is new.
    pub fn record_preemption(
        &mut self,
        h_client: u32,
        r: &crate::preempt::SetRequest,
    ) -> (Option<(u32, u32)>, Option<crate::preempt::Recorded>, bool) {
        let guest = self.tsg_guest_of(h_client, r.h_channel);
        let (rec, new_shape) = self.preempt.record(guest, r);
        (guest, rec, new_shape)
    }

    /// A SET too short to decode, for the exit summary.
    pub fn note_short_preemption(&mut self) {
        self.preempt.note_short();
    }

    /// What the guest asked for guest TSG (or bare channel) `guest`.
    pub fn preemption(&self, guest: (u32, u32)) -> Option<crate::preempt::Recorded> {
        self.preempt.get(guest)
    }

    /// The exit summary's line of the guest's SETs; `None` when there was none.
    pub fn preemption_summary(&self) -> Option<String> {
        self.preempt.summary()
    }

    /// Record the guest's `GR_CTXSW_ZCULL_BIND` (zcull.rs) under the guest object whose GR
    /// context its embedded hClient/hChannel name: the channel's TSG, or a bare channel.
    /// Returns that object with the record and whether it is a new request; `None`: the
    /// handles name no channel or TSG of this device.
    pub fn record_zcull(
        &mut self,
        b: &crate::zcull::Bind,
    ) -> Option<((u32, u32), crate::zcull::Recorded, bool)> {
        let guest = self.tsg_guest_of(b.h_client, b.h_channel);
        let (rec, new) = self.zcull.record(guest, b)?;
        Some((guest?, rec, new))
    }

    /// The guest's ZCULL binding of guest TSG (or bare channel) `guest`.
    pub fn zcull(&self, guest: (u32, u32)) -> Option<crate::zcull::Recorded> {
        self.zcull.get(guest)
    }

    /// The exit summary's line of the guest's ZCULL BINDs; `None` when there was none.
    pub fn zcull_summary(&self) -> Option<String> {
        self.zcull.summary()
    }

    /// Forget the last engine object of `class` recorded under channel `(h_client,
    /// h_parent)`: an allocation the device refused after recording it.
    pub fn forget_engine_object(&mut self, h_client: u32, h_parent: u32, class: u32) {
        if let Some(ch) = self
            .channels
            .values_mut()
            .find(|c| c.h_client == h_client && c.h_object == h_parent)
        {
            if let Some(i) = ch.engine_objects.iter().rposition(|(c, _)| *c == class) {
                let handle = ch.engine_object_handles[i];
                ch.software_objects.retain(|_, (h, _)| *h != handle);
                ch.engine_object_handles.remove(i);
                ch.engine_objects.remove(i);
            }
        }
    }

    /// Forget a freed object (a freed client takes its objects with it). Returns the trace
    /// notes of VA spaces kept under a surviving DUP alias (`rehome_duplicated_vas`).
    pub fn record_free(&mut self, h_client: u32, h_object: u32) -> Vec<String> {
        let shape = self.set_b_shape();
        let mut notes = self.rehome_duplicated_vas(h_client, h_object);
        let all = h_client == h_object;
        let device_gone = all || self.client_device.get(&h_client) == Some(&h_object);
        if !all {
            notes.extend(self.retain_device_default(h_client, h_object));
        }
        // Freeing a TSG owns and tears down its child channels. An engine-object FREE
        // removes only that exact client-scoped handle from its owning live channel.
        for c in self
            .channels
            .values_mut()
            .filter(|c| c.h_client == h_client)
        {
            if let Some(i) = c.engine_object_handles.iter().position(|h| *h == h_object) {
                c.software_objects.retain(|_, (h, _)| *h != h_object);
                c.engine_object_handles.remove(i);
                c.engine_objects.remove(i);
            }
        }
        self.retire_owned_channels(h_client, h_object, all);
        self.tsgs
            .retain(|(c, h), _| *c != h_client || !(all || *h == h_object));
        self.tsg_ids
            .retain(|(c, h), _| *c != h_client || !(all || *h == h_object));
        self.tsg_policy
            .retain(|(c, h), _| *c != h_client || !(all || *h == h_object));
        // A preemption request lives as long as its guest TSG or bare channel.
        self.retain_live_preemption();
        self.vaspaces
            .retain(|(c, h), _| *c != h_client || !(all || *h == h_object));
        let live = &self.vaspaces;
        self.pdb_watch.retain(|k| live.contains_key(k));
        self.root_entries
            .retain(|(c, h), _| *c != h_client || !(all || *h == h_object));
        self.vas_params
            .retain(|(c, h), _| *c != h_client || !(all || *h == h_object));
        self.server_pdes
            .retain(|(c, h), _| *c != h_client || !(all || *h == h_object));
        self.ctxshares
            .retain(|(c, h), _| *c != h_client || !(all || *h == h_object));
        self.aliases
            .retain(|(c, h), _| *c != h_client || !(all || *h == h_object));
        self.promoted
            .retain(|(c, h), _| *c != h_client || !(all || *h == h_object));
        self.device_vas
            .retain(|(c, h), d| *c != h_client || !(all || *h == h_object || *d == h_object));
        self.default_vas.retain(|(c, d), v| {
            !(*c == h_client && (all || *d == h_object || (v.0 == h_client && v.1 == h_object)))
        });
        if device_gone {
            self.client_device.remove(&h_client);
            self.client_share.remove(&h_client);
        }
        if all {
            // A sharing client cannot retain a reference to a client that no longer exists.
            self.client_share
                .retain(|c, share| *c != h_client && *share != h_client);
        }
        // Past the re-homes above (which note their changes), a free only removes: a set-B
        // input changed exactly when one of them shrank.
        if self.set_b_shape() != shape {
            self.set_b_changed();
        }
        notes
    }

    /// SET_DEFAULT takes a reference to the VAS object. Freeing its public handle therefore
    /// leaves the device's default alive; keep that otherwise-unnameable object under the
    /// device key, as the internal GPU_DEVICE flow already does. Channels continue resolving
    /// the device state rather than retaining a snapshot of its root.
    fn retain_device_default(&mut self, h_client: u32, h_vas: u32) -> Vec<String> {
        let old = (h_client, h_vas);
        let devices: Vec<(u32, u32)> = self
            .default_vas
            .iter()
            .filter_map(|(dev, vas)| (*vas == old).then_some(*dev))
            .collect();
        let Some(root) = self.vaspaces.get(&old).copied() else {
            return Vec::new();
        };
        let entries = self.root_entries.get(&old).copied();
        let alloc = self.vas_params.get(&old).cloned();
        let pdes = self.server_pdes.get(&old).cloned();
        let mut notes = Vec::new();
        for dev in devices {
            self.vaspaces.insert(dev, root);
            self.set_b_changed();
            self.pdb_watch.copy(old, dev);
            if let Some(entries) = entries {
                self.root_entries.insert(dev, entries);
            }
            if let Some(ref alloc) = alloc {
                self.vas_params.insert(dev, alloc.clone());
            }
            if let Some(ref pdes) = pdes {
                self.server_pdes.insert(dev, pdes.clone());
            }
            self.default_vas.remove(&dev);
            notes.push(format!(
                "default vaspace {h_client:#x}/{h_vas:#x} handle freed: retained by device {:#x}/{:#x}, root {root:?} [guest]",
                dev.0, dev.1
            ));
        }
        notes
    }

    /// A VA space freed by this FREE (its handle, or its owner client) while a DUP alias of
    /// another client still names it: the guest RM keeps the object alive through the
    /// duplicate, so the registry does too. Its root, root entries, alloc parameters and
    /// server-reserved PDEs move to the first surviving alias, and the other surviving
    /// aliases are repointed to it. Before (vm4-615, 2026-09-26 04:37-04:48, five bursts),
    /// a Vulkan client's VAS was allocated by one client and dup'ed into the client of its
    /// GR channels; the guest freed the owner first, the channels resolved to no root, their
    /// set-B exclusions and held ranges vanished while the host TSGs stood, and the next
    /// shadow re-sync mapped over the host's GR context (31 refused fixed VA allocations per
    /// teardown; llm/research/va-alloc-bursts-2026-09-26.md).
    fn rehome_duplicated_vas(&mut self, h_client: u32, h_object: u32) -> Vec<String> {
        let rehomes = self.vas_rehomes_for_free(h_client, h_object);
        let mut notes = Vec::new();
        for (old, heirs) in rehomes {
            let heir = heirs[0];
            self.set_b_changed();
            self.aliases.remove(&heir);
            for d in &heirs[1..] {
                self.aliases.insert(*d, heir);
            }
            // The device holds an object reference, not the handle spelling used when
            // SET_DEFAULT ran. Follow a surviving DUP alias when it becomes the owner.
            for vas in self.default_vas.values_mut() {
                if *vas == old {
                    *vas = heir;
                }
            }
            if let Some(r) = self.vaspaces.remove(&old) {
                self.vaspaces.insert(heir, r);
            }
            self.pdb_watch.rekey(old, heir);
            if let Some(e) = self.root_entries.remove(&old) {
                self.root_entries.insert(heir, e);
            }
            if let Some(p) = self.vas_params.remove(&old) {
                self.vas_params.insert(heir, p);
            }
            if let Some(p) = self.server_pdes.remove(&old) {
                self.server_pdes.insert(heir, p);
            }
            notes.push(format!(
                "vaspace {:#x}/{:#x} freed while {} DUP alias(es) of another client name it: kept under {:#x}/{:#x}, root {:?} [guest]",
                old.0,
                old.1,
                heirs.len(),
                heir.0,
                heir.1,
                self.vaspaces.get(&heir).copied().flatten()
            ));
        }
        notes
    }

    /// The surviving DUP handles that keep each freed VAS alive. The mirror and registry
    /// must choose the same first heir before either changes its ownership keys.
    #[allow(clippy::type_complexity)]
    pub(crate) fn vas_rehomes_for_free(
        &self,
        h_client: u32,
        h_object: u32,
    ) -> Vec<((u32, u32), Vec<(u32, u32)>)> {
        let all = h_client == h_object;
        let freed = |k: &(u32, u32)| k.0 == h_client && (all || k.1 == h_object);
        self.vaspaces
            .keys()
            .copied()
            .filter(freed)
            .filter_map(|old| {
                // `record_dup` stores the resolved source, so an alias names its VAS directly.
                let heirs: Vec<_> = self
                    .aliases
                    .iter()
                    .filter(|(d, s)| **s == old && !freed(d))
                    .map(|(d, _)| *d)
                    .collect();
                (!heirs.is_empty()).then_some((old, heirs))
            })
            .collect()
    }

    /// The ChID of guest channel `(h_client, h_channel)`, if recorded.
    pub fn chid_of(&self, h_client: u32, h_channel: u32) -> Option<u32> {
        self.channels
            .values()
            .find(|c| c.h_client == h_client && c.h_object == h_channel)
            .map(|c| c.chid)
    }

    /// `NV90F1_CTRL_CMD_VASPACE_COPY_SERVER_RESERVED_PDES` on a VAS: `levels[0]` is
    /// the root page directory (ctrl90f1.h:272-330; gpu_vaspace.c:5026-5031).
    pub fn record_server_reserved_pdes(
        &mut self,
        h_client: u32,
        h_vas: u32,
        params: &[u8],
    ) -> String {
        // numLevelsToCopy levels of {physAddress, size, aperture, pageShift}.
        let n = rd32(params, v::PDES_NUM_LEVELS).min(v::PDES_MAX_LEVELS as u32) as usize;
        let level = |i: usize| v::PDES_LEVELS + v::PDES_LEVEL_SIZE * i;
        let levels: Vec<String> = (0..n)
            .map(|i| {
                let o = level(i);
                format!(
                    "{:#x}+{:#x} ap {} shift {}",
                    rd64(params, o + v::PDES_LEVEL_PHYS_ADDRESS),
                    rd64(params, o + v::PDES_LEVEL_SIZE_FIELD),
                    rd32(params, o + v::PDES_LEVEL_APERTURE),
                    params
                        .get(o + v::PDES_LEVEL_PAGE_SHIFT)
                        .copied()
                        .unwrap_or(0)
                )
            })
            .collect();
        let pa = rd64(params, level(0) + v::PDES_LEVEL_PHYS_ADDRESS);
        let aperture = rd32(params, level(0) + v::PDES_LEVEL_APERTURE);
        let va_lo = rd64(params, v::PDES_VIRT_ADDR_LO);
        let va_hi = rd64(params, v::PDES_VIRT_ADDR_HI);
        // `_gvaspacePopulatePDEentries` zeroes its output first. When there is no
        // server-owned range it reports the exact sentinel seen from Windows: PA 0 and
        // the empty inclusive interval 1..0. It describes no replacement page directory;
        // keep both the last usable root and the last real server-PDE description.
        if pa == 0 && va_lo > va_hi {
            return format!(
                "vaspace {h_vas:#x}: empty server-reserved range {va_lo:#x}..{va_hi:#x}; root {:?} and prior PDE levels kept [guest]",
                self.vas_root((h_client, h_vas))
            );
        }
        // A call whose first level is a lower directory describes a subtree, not a new root.
        // The Windows KMD sends this control a second time with one PD1-level table (page
        // shift 29) and the empty range 1..0 (run P17); taking it as the root makes the shadow
        // walk a PD1 as the PD3, and the GPFIFOs are never mapped. A stated shift below the
        // root level, or below the recorded root's, keeps the root; a zero shift is unstated.
        let shift0 = params
            .get(level(0) + v::PDES_LEVEL_PAGE_SHIFT)
            .copied()
            .unwrap_or(0);
        let prior_shift = self
            .server_pdes
            .get(&(h_client, h_vas))
            .and_then(|p| p.get(level(0) + v::PDES_LEVEL_PAGE_SHIFT).copied())
            .unwrap_or(0);
        if shift0 != 0 && (shift0 < ROOT_PAGE_SHIFT_V2 || shift0 < prior_shift) {
            return format!(
                "vaspace {h_vas:#x}: level 0 at {pa:#x} is a page-shift-{shift0} directory, not a root (shift {}); root {:?} and prior PDE levels kept; va {va_lo:#x}..{va_hi:#x} levels [{}] [guest]",
                ROOT_PAGE_SHIFT_V2.max(prior_shift),
                self.vas_root((h_client, h_vas)),
                levels.join(", ")
            );
        }
        let root = gmmu_aperture(aperture, pa);
        self.put_root((h_client, h_vas), root);
        let entries = (rd64(params, level(0) + v::PDES_LEVEL_SIZE_FIELD) / 8) as u32;
        self.root_entries.insert((h_client, h_vas), entries.max(1));
        self.server_pdes.insert((h_client, h_vas), params.to_vec());
        // The device's default VAS, announced through a transient handle: kept under
        // (hClient, hDevice) after that handle's FREE, for the channels that name no VAS.
        let device_note = match self.device_vas.get(&(h_client, h_vas)).copied() {
            Some(dev) => {
                self.put_root((h_client, dev), root);
                self.root_entries.insert((h_client, dev), entries.max(1));
                self.server_pdes.insert((h_client, dev), params.to_vec());
                format!(" (the default VAS of device {dev:#x})")
            }
            None => String::new(),
        };
        format!(
            "vaspace {h_vas:#x}{device_note}: root {root:?}; va {:#x}..{:#x} levels [{}] [guest]",
            va_lo,
            va_hi,
            levels.join(", ")
        )
    }

    /// `NV0080_CTRL_DMA_SET_DEFAULT_VASPACE` associates an existing private VAS object
    /// with its parent device. The dispatcher validates the two object classes first.
    pub fn record_set_default_vaspace(
        &mut self,
        h_client: u32,
        h_device: u32,
        h_vas: u32,
    ) -> Result<String, String> {
        let dev = (h_client, h_device);
        if self.default_vas.contains_key(&dev) || self.vaspaces.contains_key(&dev) {
            return Err(format!("device {h_device:#x} already has a default VAS"));
        }
        let vas = self.resolve((h_client, h_vas));
        if !self.vaspaces.contains_key(&vas) {
            return Err(format!(
                "vaspace {h_vas:#x} is not recorded for client {h_client:#x}"
            ));
        }
        self.default_vas.insert(dev, vas);
        self.set_b_changed();
        Ok(format!(
            "device {h_device:#x} default vaspace {h_vas:#x} (live key {:#x}/{:#x}) [guest]",
            vas.0, vas.1
        ))
    }

    /// `NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY`: the VAS moves to the root the
    /// client supplies (ctrl0080dma.h:798-818).
    pub fn record_set_page_directory(&mut self, h_client: u32, params: &[u8]) -> String {
        let pa = rd64(params, v::SET_PD_PHYS_ADDRESS);
        let flags = rd32(params, v::SET_PD_FLAGS);
        let h_vas = rd32(params, v::SET_PD_H_VASPACE);
        // FLAGS_APERTURE 1:0: 0 vidmem, 1 sysmem coherent, 2 sysmem non-coherent.
        let root = match flags & 3 {
            0 => Some(Target::Fb(pa)),
            1 | 2 => Some(Target::Sys(pa)),
            _ => None,
        };
        let key = self.resolve((h_client, h_vas));
        self.put_root(key, root);
        self.root_entries
            .insert(key, rd32(params, v::SET_PD_NUM_ENTRIES).max(1));
        format!(
            "set page directory: vaspace {h_vas:#x}{} root {root:?} entries {} flags {flags:#x} [guest]",
            if key != (h_client, h_vas) {
                format!(" (alias of {:#x}/{:#x})", key.0, key.1)
            } else {
                String::new()
            },
            rd32(params, v::SET_PD_NUM_ENTRIES)
        )
    }

    /// `NV0080_CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY` {hVASpace @0, subDeviceId @4}:
    /// the VAS root is unknown again until the next control names it.
    pub fn record_unset_page_directory(&mut self, h_client: u32, params: &[u8]) -> String {
        let h_vas = rd32(params, v::UNSET_PD_H_VASPACE);
        let key = self.resolve((h_client, h_vas));
        self.vaspaces.insert(key, None);
        self.set_b_changed();
        format!("unset page directory: vaspace {h_vas:#x} [guest]")
    }

    fn root_of(&self, ch: &Channel) -> Option<Target> {
        self.vas_key_of(ch).and_then(|k| self.vas_root(k))
    }

    /// Record `root` for VAS key `key`; the watch of the guest's invalidates follows.
    fn put_root(&mut self, key: (u32, u32), root: Option<Target>) {
        self.vaspaces.insert(key, root);
        self.set_b_changed();
        self.pdb_watch.set_root(key, root);
    }

    /// A guest TLB invalidate by register (boot.rs `mmu_invalidate_write`) of `pdb`
    /// (`None`: `ALL_PDB`); the `MEM_OP` ones arrive through the software executor.
    pub fn note_guest_invalidate(&mut self, pdb: Option<Target>) {
        self.pdb_watch.note_invalidate(pdb);
    }

    /// Fix 2 of run P17 (pdbwatch.rs): channel `chid`'s VAS key and mismatch when its VAS is
    /// walked from a root the guest's TLB invalidates no longer name.
    pub fn root_mismatch(&self, chid: u32) -> Option<((u32, u32), crate::pdbwatch::Mismatch)> {
        let ch = self.channels.get(&chid)?;
        let vas = self.vas_key_of(ch)?;
        let walked = self.vas_root(vas)?;
        let m = self.pdb_watch.check(self.resolve(vas), walked)?;
        Some((vas, m))
    }

    pub fn pdb_watch_mut(&mut self) -> &mut crate::pdbwatch::PdbWatch {
        &mut self.pdb_watch
    }

    pub fn pdb_watch(&self) -> &crate::pdbwatch::PdbWatch {
        &self.pdb_watch
    }

    /// The default VAS of the client a client's device shares (`client_share`): the key kept
    /// under the share client's device (announced through a GPU_DEVICE vaspace), else that
    /// client's only VAS with a root.
    fn shared_default_key(&self, h_client: u32) -> Option<(u32, u32)> {
        let share = *self.client_share.get(&h_client)?;
        // Windows uses the same device handle in the main and per-channel clients.
        if let Some(&device) = self.client_device.get(&h_client) {
            if let Some(k) = self.device_default_key(share, device) {
                return Some(k);
            }
        }
        if let Some(k) = self.client_default_key(share) {
            return Some(k);
        }
        let mut roots = self
            .vaspaces
            .iter()
            .filter(|((c, _), r)| *c == share && r.is_some());
        match (roots.next(), roots.next()) {
            (Some((k, _)), None) => Some(*k),
            _ => None,
        }
    }

    /// A doorbell write: run the channel the token names, then retry channels
    /// that were blocked on a semaphore acquire.
    pub fn doorbell(&mut self, mem: &mut GpuMem, token: u32) -> Vec<String> {
        self.doorbell_except(mem, token, &std::collections::BTreeSet::new())
    }

    /// [`Self::doorbell`], but a blocked channel in `off` (the guest disabled its
    /// scheduling, rc.rs) is not retried.
    pub fn doorbell_except(
        &mut self,
        mem: &mut GpuMem,
        token: u32,
        off: &std::collections::BTreeSet<u32>,
    ) -> Vec<String> {
        self.doorbells += 1;
        // NV_CTRL_VF_DOORBELL_VECTOR 11:0 is the ChID, RUNLIST_ID 22:16
        // (tu102/dev_ctrl.h:36-37; kernel_fifo_tu102.c:122-124).
        // Internal retries pass the scoped slot directly; a guest VF token has bit 30.
        let Some(chid) = (token & (1 << 30) == 0 && self.channels.contains_key(&token))
            .then_some(token)
            .or_else(|| self.channel_key_for_token(token)) else {
            return vec![format!("doorbell {token:#x}: unsupported channel token; refused")];
        };
        let mut notes = vec![crate::note!(
            "doorbell {}: token {token:#x} chid {chid} runlist {}",
            self.doorbells,
            (token >> 16) & 0x7F
        )];
        if !self.channels.contains_key(&chid) {
            notes.push(format!("chid {chid}: no such channel recorded"));
            return notes;
        }
        notes.extend(self.run(mem, chid));
        // A channel that waits for a semaphore is looked at below.
        let blocked: Vec<u32> = self
            .channels
            .iter()
            .filter(|(c, ch)| **c != chid && ch.resume.is_some() && ch.acquire_wait.is_none() && !off.contains(c))
            .filter(|(_, ch)| !ch.clock_continues())
            .map(|(c, _)| *c)
            .collect();
        for c in blocked {
            notes.extend(self.run(mem, c));
        }
        self.run_released(mem, off, &mut notes);
        notes
    }

    /// The channels whose semaphore was released go on now, and those they release in turn.
    /// What is left after a bounded number of passes goes on at the slice clock.
    fn run_released(&mut self, mem: &mut GpuMem, off: &std::collections::BTreeSet<u32>, notes: &mut Vec<String>) {
        for _ in 0..RELEASED_PASSES {
            let mut ready = self.ready_acquires(mem);
            ready.retain(|c| !off.contains(c));
            if ready.is_empty() {
                break;
            }
            for c in ready {
                notes.extend(self.run(mem, c));
            }
        }
    }

    /// `Channel::clock_continues` of channel `chid`.
    pub fn clock_continues(&self, chid: u32) -> bool {
        self.channels.get(&chid).is_some_and(Channel::clock_continues)
    }

    /// Whether channel `chid` waits for a semaphore that is not released yet.
    pub fn still_waits(&self, mem: &GpuMem, chid: u32) -> bool {
        self.channels.get(&chid).is_some_and(|ch| Self::acquire_ready(mem, ch) == Some(false))
    }

    /// [`Self::doorbell_except`] for a dispatcher with shadow VA spaces
    /// (llm/research/shadow-fault-race-2026-09-28.md). A `MEM_OP` TLB invalidate that names
    /// one of the `hold` roots (or every root) stops its channel before the next method that is
    /// not another invalidate;
    /// `on_invalidates` then gets every invalidate run so far (the dispatcher plans the
    /// shadows it names), and only when the worker applied them do the stopped channels
    /// continue: here, or on the slice clock when that takes longer
    /// (`Channel::shadow_wait`). So nothing after such an invalidate in a push, above all
    /// the semaphore release nvidia-uvm waits for before it reports a mapping done, reaches
    /// the guest before the host mappings exist. Without `hold` this is `doorbell_except`
    /// followed by one `on_invalidates` call, as before.
    pub fn doorbell_holding(
        &mut self,
        mem: &mut GpuMem,
        token: u32,
        off: &std::collections::BTreeSet<u32>,
        hold: Option<std::collections::BTreeSet<u64>>,
        on_invalidates: &mut OnInvalidates<'_>,
    ) -> Vec<String> {
        self.memop_hold = hold.filter(|h| !h.is_empty());
        self.held_at_invalidate.clear();
        let mut notes = self.doorbell_except(mem, token, off);
        let mut rounds = 0usize;
        loop {
            let inv = std::mem::take(&mut self.tlb_invalidates);
            if !inv.is_empty() {
                let since = std::time::Instant::now();
                let (n, wait) = on_invalidates(self, mem, &inv);
                crate::flight::span("invalidate", since, inv.len() as u64, wait.is_some().into());
                notes.extend(n);
                if let Some(w) = wait {
                    if self.held_at_invalidate.is_empty() {
                        w.wait();
                    } else {
                        // Not applied yet: the stopped channels go on when it is
                        // ([`shadow_job_done`]), and the device lock is free meanwhile.
                        for c in std::mem::take(&mut self.held_at_invalidate) {
                            if let Some(ch) = self.channels.get_mut(&c) {
                                ch.shadow_wait = Some(w.clone());
                            }
                        }
                        SHADOW_WAITS.store(true, std::sync::atomic::Ordering::SeqCst);
                        if w.is_done() {
                            shadow_job_done();
                        }
                        break;
                    }
                }
            }
            // The invalidates of every stopped channel were handed over above: continuing
            // them is safe from here on, also later through the held-doorbell replay
            // (their resume point is kept) when the bound below ends this loop.
            if self.held_at_invalidate.is_empty() || rounds >= MAX_INVALIDATE_ROUNDS {
                break;
            }
            rounds += 1;
            for c in std::mem::take(&mut self.held_at_invalidate) {
                if !off.contains(&c) {
                    notes.extend(self.run(mem, c));
                }
            }
            self.run_released(mem, off, &mut notes);
        }
        self.memop_hold = None;
        self.held_at_invalidate.clear();
        notes
    }

    /// The channels stopped after a fault operation: the device has done what [`Self::fault_ops`]
    /// asked for, and rings them again.
    pub fn take_fault_held(&mut self) -> Vec<u32> {
        let held = std::mem::take(&mut self.fault_held);
        for c in &held {
            if let Some(ch) = self.channels.get_mut(c) {
                ch.fault_wait = false;
            }
        }
        held
    }

    fn run(&mut self, mem: &mut GpuMem, chid: u32) -> Vec<String> {
        let at = |s: &Self| s.channels.get(&chid).map_or(0, |c| u64::from(c.gp_get));
        let (since, from) = (std::time::Instant::now(), at(self));
        let notes = self.run_from_get(mem, chid);
        crate::flight::span("run", since, chid.into(), from << 32 | at(self));
        notes
    }

    /// Consume the channel's GPFIFO from GPGet up to GPPut.
    fn run_from_get(&mut self, mem: &mut GpuMem, chid: u32) -> Vec<String> {
        let mut notes = Vec::new();
        // Read where a release writes it: a look at the card's timer is a bus round trip.
        let (clock, start) = (self.gpu_clock.clone(), self.start);
        let now = move || match &clock {
            Some(c) => c.now_ns(),
            None => start.map_or(0, |s| s.elapsed().as_nanos() as u64),
        };
        let classes = self.classes;
        let Some(root) = self.channels.get(&chid).and_then(|c| self.root_of(c)) else {
            notes.push(format!("chid {chid}: VAS root unknown, nothing run"));
            return notes;
        };
        let ch = self.channels.get_mut(&chid).expect("checked");
        if ch.mirrored || ch.software_failed {
            return notes;
        }
        if ch.fault_wait {
            return notes;
        }
        if let Some(w) = &ch.shadow_wait {
            // Said before the look: a job done after it wakes the clock.
            SHADOW_WAITS.store(true, std::sync::atomic::Ordering::SeqCst);
            if !w.is_done() {
                return notes;
            }
            ch.shadow_wait = None;
        }
        self.software_runs = self.software_runs.wrapping_add(1);
        ch.software_fb_range = self.software_fb_range;
        ch.ce_slice = self.ce_slice;
        ch.budget_stop = false;
        ch.acquire_wait = None;
        let started = crate::watch::Watch::start();
        let budget = self.run_budget;
        let Some(userd) = ch.userd else {
            notes.push(format!("chid {chid}: no USERD, nothing run"));
            return notes;
        };
        let userd_at = |off: u64| match userd {
            Target::Fb(pa) => Target::Fb(pa + off),
            Target::Sys(pa) => Target::Sys(pa + off),
            t => t,
        };
        let entries = ch.gpfifo_entries.max(1);
        let mut guard = 0u32;
        let mut held = false;
        let stopped = ch.stopped_in_push();
        let fresh = std::mem::take(&mut ch.gp_put_fresh);
        let mut gp_put = (fresh || stopped).then_some(ch.gp_put_seen);
        // What the guest publishes from here on has a doorbell of its own. While a push is
        // stopped, doorbells go by without a look ([`Self::note_rung`]).
        let mut looked = fresh && !stopped;
        // Entries read ahead, the last entry if its push held no method, and whether GPGet is
        // still to be stored for such entries.
        let mut ahead = Ahead::default();
        let mut empty = None;
        let mut owed = false;
        while guard < entries {
            if !looked && gp_put.is_none_or(|p| ch.gp_get == p % entries) {
                let Some(p) = mem.read_u32(userd_at(USERD_GP_PUT)) else {
                    notes.push(format!("chid {chid}: USERD {userd:?} unreadable"));
                    break;
                };
                // The software idle predicate follows the put actually consumed by this run,
                // including clock-driven retries that do not pass through note_rung.
                ch.gp_put_seen = p;
                gp_put = Some(p);
                looked = true;
            }
            let gp_put = gp_put.expect("read above");
            if ch.gp_get == gp_put % entries {
                break;
            }
            guard += 1;
            let e = match ch.fetched.take().filter(|(at, _)| *at == ch.gp_get && ch.resume.is_some()) {
                Some((_, e)) => e,
                None => match ahead.entry(mem, root, ch.gpfifo_va, ch.gp_get, gp_put % entries, entries) {
                    Ok(e) => e,
                    Err(err) => {
                        notes.push(format!("chid {chid}: gpfifo entry {}: {err}", ch.gp_get));
                        break;
                    }
                },
            };
            // The Windows driver pads each paging operation with about thirty entries that name
            // one empty push. Nothing ran since it was read, so it is empty still.
            if empty == Some(e) {
                notes.push(crate::note!("chid {chid} gp {}: the same empty push", ch.gp_get));
                ch.gp_get = (ch.gp_get + 1) % entries;
                ch.entries_done += 1;
                owed = true;
                continue;
            }
            empty = None;
            let methods_before = ch.methods_done;
            let (e0, e1) = (rd32(&e, 0), rd32(&e, 4));
            // GP_ENTRY0 GET 31:2, GP_ENTRY1 GET_HI 7:0, LENGTH 30:10 (dwords), OPCODE 7:0
            // when LENGTH is 0 (clc46f.h:264-282).
            let length = (e1 >> 10) & 0x1F_FFFF;
            if length == 0 {
                if ch.deferred_management {
                    let failure = format!(
                        "strict management chid {chid} rejects control entry opcode {}",
                        e1 & 0xff
                    );
                    ch.software_failed = true;
                    ch.software_failure = Some(failure.clone());
                    notes.push(failure);
                    break;
                }
                if matches!(classes.gpfifo, 0xC86F | 0xCA6F) {
                    // clca6f.h:51-72, uvm_hopper_host.c:419-456.
                    if e1 & 0xff == 4 && e0 & !0x01ff_ff00 == 0 && e1 & !0xff == 0 {
                        ch.pb_segment_base = u64::from((e0 >> 8) & 0x1ffff) << 40;
                        notes.push(format!("chid {chid} gp {}: PB extended base {:#x}", ch.gp_get, ch.pb_segment_base));
                    } else {
                        let failure = format!("chid {chid} gp {}: unsupported GPFIFO control {e0:#x}/{e1:#x}", ch.gp_get);
                        ch.software_failed = true;
                        ch.software_failure = Some(failure.clone());
                        notes.push(failure);
                        break;
                    }
                } else {
                    notes.push(format!(
                        "chid {chid} gp {}: control entry opcode {} (no pushbuffer)",
                        ch.gp_get,
                        e1 & 0xFF
                    ));
                }
            } else {
                if ch.deferred_management && length > 4096 {
                    let failure =
                        format!("strict management chid {chid} rejects {length}-dword pushbuffer");
                    ch.software_failed = true;
                    ch.software_failure = Some(failure.clone());
                    notes.push(failure);
                    break;
                }
                let pb_va = ch.pb_segment_base | ((e1 as u64 & 0xFF) << 32) | (e0 as u64 & !3);
                match Self::segment(
                    ch,
                    mem,
                    root,
                    pb_va,
                    length as usize,
                    &now,
                    &classes,
                    self.memop_hold.as_ref(),
                    self.fault_stops,
                ) {
                    Ok((seg_notes, stop)) => {
                        notes.push(crate::note!(
                            "chid {chid} gp {}: pushbuffer va {pb_va:#x} {} dwords{}",
                            ch.gp_get,
                            length,
                            match stop {
                                Stop::End => "",
                                Stop::Blocked => ", blocked on acquire",
                                Stop::HeldAtInvalidate if ch.fault_wait => ", stopped after a fault operation",
                                Stop::HeldAtInvalidate => {
                                    ", stopped after a TLB invalidate of a shadow root until the shadow is applied"
                                }
                            }
                        ));
                        notes.extend(seg_notes);
                        match stop {
                            Stop::End => {}
                            Stop::Blocked => {
                                ch.fetched = Some((ch.gp_get, e));
                                break;
                            }
                            Stop::HeldAtInvalidate => {
                                ch.fetched = Some((ch.gp_get, e));
                                held = true;
                                break;
                            }
                        }
                    }
                    Err(err) => {
                        notes.push(format!("chid {chid} gp {}: {err}", ch.gp_get));
                        if ch.deferred_management {
                            ch.software_failed = true;
                            ch.software_failure = Some(err);
                            ch.software_nonstall = false;
                        }
                        break;
                    }
                }
            }
            if length != 0 && ch.methods_done == methods_before {
                empty = Some(e);
            }
            ch.gp_get = (ch.gp_get + 1) % entries;
            ch.entries_done += 1;
            owed = false;
            let stored = {
                mem.post(userd_at(USERD_GP_GET), &ch.gp_get.to_le_bytes())
            };
            if !stored {
                notes.push(format!("chid {chid}: GPGet write to {userd:?} failed"));
            }
            // A ring migration whose method ran in this entry: the next entry comes from
            // the new ring (applied after the run, with any other channel's).
            if !ch.switched.is_empty() {
                break;
            }
            // The run's budget: stop between two entries, the slice clock continues.
            if ch.gp_get != gp_put % entries && started.elapsed() >= budget {
                ch.budget_stop = true;
                CE_SLICES_PENDING.store(true, std::sync::atomic::Ordering::Release);
                notes.push(format!(
                    "chid {chid}: run stopped at gp {} after {} us ({} us budget); the slice clock continues it",
                    ch.gp_get,
                    started.elapsed().as_micros(),
                    budget.as_micros()
                ));
                break;
            }
        }
        if owed && !mem.post(userd_at(USERD_GP_GET), &ch.gp_get.to_le_bytes()) {
            notes.push(format!("chid {chid}: GPGet write to {userd:?} failed"));
        }
        let inv = std::mem::take(&mut ch.tlb_invalidates);
        let switched = std::mem::take(&mut ch.switched);
        for pdb in &inv {
            self.pdb_watch.note_invalidate(*pdb);
        }
        self.tlb_invalidates.extend(inv);
        self.fault_ops.append(&mut ch.fault_ops);
        if ch.fault_wait {
            self.fault_held.push(chid);
        } else if held {
            self.held_at_invalidate.push(chid);
        }
        for s in switched {
            let get = match s.userd {
                Target::Fb(pa) => mem.read_u32(Target::Fb(pa + USERD_GP_GET)),
                Target::Sys(pa) => mem.read_u32(Target::Sys(pa + USERD_GP_GET)),
                _ => None,
            };
            let switched = match get {
                Some(get) => self.switch_ring(s.target, Some(s.target_generation), s.userd, s.gpfifo_va, s.entries, get),
                None => Err(format!("chid {}: the new USERD {:?} is unreadable", s.target, s.userd)),
            };
            match switched {
                Ok(n) => notes.push(format!("deferred API {:#x}: {n}", s.api)),
                Err(e) => notes.push(format!("deferred API {:#x}: ring switch failed: {e}", s.api)),
            }
            // The switched channel goes on from its new ring at the slice clock's next pass.
            if let Some(t) = self.channels.get_mut(&s.target) {
                t.budget_stop = true;
            }
            CE_SLICES_PENDING.store(true, std::sync::atomic::Ordering::Release);
        }
        notes
    }

    /// Execute one pushbuffer segment. Returns the notes and where it stopped: at its end,
    /// at a host semaphore acquire that blocked (the entry is then resumed at that method),
    /// or after a `MEM_OP` TLB invalidate of a `hold` root and those that follow it directly
    /// (resumed after them, [`Self::doorbell_holding`]).
    #[allow(clippy::too_many_arguments)]
    fn segment(
        ch: &mut Channel,
        mem: &mut GpuMem,
        root: Target,
        va: u64,
        dwords: usize,
        now: Now<'_>,
        classes: &ChannelClasses,
        hold: Option<&std::collections::BTreeSet<u64>>,
        fault_stops: bool,
    ) -> Result<(Vec<String>, Stop), String> {
        let mut raw = vec![0u8; dwords * 4];
        {
            mem.read_va(root, va, &mut raw)
        }
        .map_err(|e| format!("pushbuffer: {e}"))?;
        let w: Vec<u32> = raw
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        let skip_to = ch.resume.take().unwrap_or(0);
        let mut notes = Vec::new();
        // An invalidate of a held root ran: the push stops before the next method that is not
        // part of another plain invalidate, so that one shadow update answers them all.
        let mut held = false;
        let mut i = 0usize;
        while i < w.len() {
            // Start only at a packet boundary, never in the skipped part of a resumed push.
            if w[i] & !(7 << 13) == 0x2003_01c0 && i >= skip_to && !held
                && !ch.deferred_management && ch.fault_ops.is_empty()
            {
                let n = Self::pte_fills(ch, mem, &w[i..], classes, &mut notes)?;
                if n != 0 {
                    i += n;
                    continue;
                }
            }
            let hdr = w[i];
            i += 1;
            // NVC46F_DMA_*: SEC_OP 31:29, COUNT/IMMD 28:16, SUBCHANNEL 15:13, ADDRESS 11:0
            // in dwords (clc46f.h:285-358).
            let sec_op = hdr >> 29;
            let count = ((hdr >> 16) & 0x1FFF) as usize;
            let subch = ((hdr >> 13) & 7) as usize;
            let addr = (hdr & 0xFFF) << 2;
            // The first data dword, how many, and how the method moves on (the opcode).
            let (first, n, step) = match sec_op {
                // INC_METHOD, NON_INC_METHOD, ONE_INC
                1 | 3 | 5 => {
                    if i + count > w.len() {
                        if ch.deferred_management {
                            return Err(format!(
                                "strict management method header {hdr:#010x} at dword {} runs past the segment",
                                i - 1
                            ));
                        }
                        notes.push(format!(
                            "method header {hdr:#010x} at dword {} runs past the segment",
                            i - 1
                        ));
                    }
                    let n = count.min(w.len() - i);
                    i += n;
                    (i - n, n, sec_op)
                }
                // IMMD_DATA_METHOD: the data is the count field.
                4 => (i - 1, 1, sec_op),
                // GRP0_USE_TERT: NOP (all zero) and the subdevice-mask opcodes.
                0 => (i, 0, sec_op),
                // END_PB_SEGMENT
                7 => break,
                _ => {
                    if ch.deferred_management {
                        return Err(format!(
                            "strict management rejects unknown method header {hdr:#010x}"
                        ));
                    }
                    notes.push(format!(
                        "unknown method header {hdr:#010x}, segment dropped"
                    ));
                    break;
                }
            };
            for k in 0..n {
                let pos = first + k;
                let (a, data) = match step {
                    1 => (addr + 4 * k as u32, w[pos]),
                    3 => (addr, w[pos]),
                    4 => (addr, count as u32),
                    _ => (addr + if k == 0 { 0 } else { 4 }, w[pos]),
                };
                if pos < skip_to {
                    continue;
                }
                if held && !plain_invalidate(&ch.host.mem_op, a, data) {
                    ch.resume = Some(pos);
                    return Ok((notes, Stop::HeldAtInvalidate));
                }
                ch.methods_done += 1;
                let invalidates_before = ch.tlb_invalidates.len();
                // Methods below 0x100 are the host's; the rest go to the class bound to
                // the subchannel. A subchannel without SET_OBJECT is taken as the copy
                // engine (UVM's CE channels, E5a).
                let binding = ch.objects[subch];
                let class = ch.bound_class(binding);
                let batch_over = ch.ce.batch.is_some() && !(a == 0x8 || a >= 0x100 && (class == classes.copy || class == 0));
                let r = if let Some(stop) = batch_over.then(|| Self::finish_batch(&mut ch.ce, mem).err()).flatten() {
                    Err(stop)
                } else if a < 0x100 {
                    Self::host_method(ch, mem, root, subch, a, data, now, ch.deferred_management, matches!(classes.gpfifo, 0xC86F | 0xCA6F))
                } else if ch.deferred_management && class == 0x5080 {
                    Self::deferred_management_method(ch, binding, a, data)
                } else if class == 0x5080 && a == 0x200 && ch.ring_switches.iter().any(|s| s.api == data) {
                    // A registered ring migration's deferred call ([`RingSwitch`]).
                    let i = ch.ring_switches.iter().position(|s| s.api == data).unwrap();
                    let s = ch.ring_switches.remove(i);
                    ch.switched.push(s);
                    Ok(Some(format!(
                        "deferred API {data:#x} (UpdateChannelInfo): chid {} moves to its new ring after this entry",
                        s.target
                    )))
                } else if ch.deferred_management && class == 0xc597 {
                    Self::strict_report_method(ch, mem, root, subch, a, data)
                } else if ch.deferred_management && class == classes.compute {
                    Err(MethodError::Failed(format!(
                        "strict management chid {} rejects compute method {a:#x}",
                        ch.chid
                    )))
                } else if ch.deferred_management && class == classes.uvm_sw {
                    Err(MethodError::Failed(format!(
                        "strict management chid {} rejects UVM method {a:#x}",
                        ch.chid
                    )))
                } else if class == classes.uvm_sw && (0x104..=0x10C).contains(&a) {
                    Ok(Some(Self::fault_cancel_method(ch, a, data)))
                } else if class == classes.uvm_sw {
                    if classes.gpfifo == 0xCA6F {
                        Err(MethodError::Failed(format!("UVM SW method {a:#x} = {data:#x} unsupported")))
                    } else {
                        Ok(Some(crate::note!(
                            "sw method subch {subch} {a:#x} = {data:#x} ignored (GP100_UVM_SW)"
                        )))
                    }
                } else if class == classes.compute {
                    Ok(Self::compute_method(ch, mem, root, a, data, now))
                } else if class == classes.copy || class == 0 {
                    Self::ce_method(ch, mem, root, a, data, now, matches!(classes.copy, 0xC8B5 | 0xCAB5))
                } else if ch.deferred_management {
                    Err(MethodError::Failed(format!(
                        "strict management chid {} rejects class {class:#x} method {a:#x}",
                        ch.chid
                    )))
                } else if classes.gpfifo == 0xCA6F {
                    Err(MethodError::Failed(format!("subch {subch} class {class:#x} method {a:#x} = {data:#x} unsupported")))
                } else {
                    Ok(Some(format!(
                        "subch {subch} class {class:#x} method {a:#x} = {data:#x} skipped (class not modelled)"
                    )))
                };
                match r {
                    Ok(Some(n)) if notes.len() < MAX_SEGMENT_NOTES => notes.push(n),
                    Ok(_) => {}
                    Err(MethodError::Blocked(n)) => {
                        notes.push(n);
                        ch.resume = Some(pos);
                        return Ok((notes, Stop::Blocked));
                    }
                    Err(MethodError::Failed(n)) => {
                        let n = if ch.deferred_management {
                            let raw = w
                                .iter()
                                .take(64)
                                .map(|word| format!("{word:08x}"))
                                .collect::<Vec<_>>()
                                .join(" ");
                            format!(
                                "{n}; strict failure at dword {pos}, subch {subch}, class {class:#x}, method {a:#x}, data {data:#x}; push prefix[0..{}] [{raw}]",
                                w.len().min(64)
                            )
                        } else {
                            n
                        };
                        ch.software_failed = true;
                        ch.software_failure = Some(n.clone());
                        ch.software_nonstall = false;
                        return Err(n);
                    }
                }
                if fault_stops && !ch.fault_ops.is_empty() {
                    ch.fault_wait = true;
                    ch.resume = Some(pos + 1);
                    return Ok((notes, Stop::HeldAtInvalidate));
                }
                // A TLB invalidate of a held shadow root (nvidia-uvm's page-table update
                // of a CUDA VA space ends in one): the rest of the push, above all the
                // semaphore release UVM waits for, runs only after the dispatcher applied
                // the shadow ([`Self::doorbell_holding`]). Resumed after the invalidates.
                held |= a < 0x100
                    && ch.tlb_invalidates.len() > invalidates_before
                    && hold.is_some_and(|h| {
                        ch.tlb_invalidates[invalidates_before..]
                            .iter()
                            .any(|pdb| crate::untrapped::memop_holds(*pdb, h))
                    });
            }
        }
        match Self::finish_batch(&mut ch.ce, mem) {
            Ok(()) => {}
            Err(MethodError::Blocked(n)) => {
                notes.push(n);
                ch.resume = Some(w.len());
                return Ok((notes, Stop::Blocked));
            }
            Err(MethodError::Failed(n)) => {
                ch.software_failed = true;
                ch.software_failure = Some(n.clone());
                ch.software_nonstall = false;
                return Err(n);
            }
        }
        if held {
            ch.resume = Some(w.len());
            return Ok((notes, Stop::HeldAtInvalidate));
        }
        Ok((notes, Stop::End))
    }

    /// `GP100_UVM_SW` FAULT_CANCEL_A..C (clc076.h): the instance block, then the trigger. The
    /// targeted form names a GPC client too; every access of the channel is meant here.
    fn fault_cancel_method(ch: &mut Channel, a: u32, data: u32) -> String {
        if a < 0x10C {
            ch.fault_cancel[(a as usize - 0x104) / 4] = data;
            return crate::note!("fault cancel {a:#x} = {data:#x}");
        }
        let [lo, hi] = ch.fault_cancel;
        let pa = u64::from(hi) << 32 | u64::from(lo & 0xFFFF_F000);
        let instance = if lo & 3 == 0 { Target::Fb(pa) } else { Target::Sys(pa) };
        ch.fault_ops.push(crate::uvm::FaultOp::Cancel(Some(instance)));
        format!("fault cancel of instance block {instance:x?}, {data:#x}")
    }

    #[allow(clippy::too_many_arguments)]
    fn host_method(
        ch: &mut Channel,
        mem: &mut GpuMem,
        root: Target,
        subch: usize,
        addr: u32,
        data: u32,
        now: Now<'_>,
        strict: bool,
        wide_address: bool,
    ) -> Result<Option<String>, MethodError> {
        let h = &mut ch.host;
        Ok(match addr {
            // SET_OBJECT: NVCLASS 15:0 (clc46f.h:68-71).
            0x00 => {
                ch.objects[subch] = data & 0xFFFF;
                Some(crate::note!(
                    "host SET_OBJECT subch {subch} class {:#x}",
                    data & 0xFFFF
                ))
            }
            0x08 => None,
            0x10 => {
                h.legacy_sem[0] = data;
                None
            }
            0x14 => {
                h.legacy_sem[1] = data;
                None
            }
            0x18 => {
                h.legacy_sem[2] = data;
                None
            }
            // Legacy SEMAPHOREA-D is used after the Windows CE-utils transfers.
            // 0x01100002 means a four-byte RELEASE, not a no-op.
            0x1C => {
                let va = ((h.legacy_sem[0] as u64 & 0xFF) << 32) | (h.legacy_sem[1] as u64 & !3);
                let payload = h.legacy_sem[2];
                let op = data & 0x1F;
                let size = if op == 2 && data & (1 << 24) == 0 {
                    16
                } else {
                    4
                };
                let pieces = ce_pieces(mem, root, false, 0, va, size, ch.software_fb_range)
                    .map_err(MethodError::Failed)?;
                mem.fb.flush();
                if op == 2 {
                    let mut b = [0u8; 16];
                    b[..4].copy_from_slice(&payload.to_le_bytes());
                    if size == 16 {
                        b[8..].copy_from_slice(&now().to_le_bytes());
                    }
                    ce_publish(mem, &pieces, &b[..size as usize], 4)
                        .map_err(MethodError::Failed)?;
                    mem.fb.flush();
                    Some(crate::note!(
                        "host legacy semaphore release va {va:#x} = {payload:#x} [guest]"
                    ))
                } else if matches!(op, 1 | 4 | 8) {
                    let mut b = [0u8; 4];
                    ce_read(mem, &pieces, &mut b).map_err(MethodError::Failed)?;
                    let cur = u32::from_le_bytes(b);
                    let ready = match op {
                        1 => cur == payload,
                        4 => cur >= payload,
                        _ => cur & payload != 0,
                    };
                    if !ready {
                        ch.acquire_wait = Some(AcquireWait {
                            root,
                            va,
                            wide: false,
                            payload: payload as u64,
                            op: match op {
                                1 => AcquireOp::Eq,
                                4 => AcquireOp::Geq,
                                _ => AcquireOp::And,
                            },
                        });
                        ACQUIRE_WAITS.store(true, std::sync::atomic::Ordering::Release);
                        return Err(MethodError::Blocked(format!("host legacy semaphore acquire va {va:#x}: {cur:#x} vs {payload:#x}, channel waits")));
                    }
                    None
                } else {
                    return Err(MethodError::Failed(format!(
                        "host legacy semaphore operation {op:#x} not implemented"
                    )));
                }
            }
            0x20 => {
                mem.fb.flush();
                ch.software_nonstall = true;
                Some("host NON_STALL_INTERRUPT queued after software writes".into())
            }
            0x24 => {
                mem.fb.flush();
                None
            }
            0x28 => {
                h.mem_op[0] = data;
                None
            }
            0x2C => {
                h.mem_op[1] = data;
                None
            }
            0x30 => {
                h.mem_op[2] = data;
                None
            }
            // MEM_OP_D OPERATION 31:27: 5 MEMBAR, 9 MMU_TLB_INVALIDATE, 0xa targeted,
            // others L2 maintenance (clc46f.h:176-192). Nothing is cached here; a TLB
            // invalidate is queued for the host mirrors and the root watch with the page
            // directory it names (pdbwatch.rs `memop_pdb`: MEM_OP_C PDB 0:0 is ONE when 0).
            0x34 => {
                let op = data >> 27;
                MEM_OP_D_OPS[op as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if strict && op != 5 {
                    return Err(MethodError::Failed(format!(
                        "strict management chid {} rejects MEM_OP operation {op:#x}",
                        ch.chid
                    )));
                }
                let what = match op {
                    5 => "membar",
                    9 => "tlb invalidate",
                    0xA => "targeted tlb invalidate",
                    0x16 => "access counter clear",
                    _ => "l2 or other",
                };
                let mut forwarded = "";
                let mut pdb_note = String::new();
                let faults = (op == 9 || op == 0xA).then(|| crate::uvm::fault_op(h.mem_op[0], h.mem_op[1], h.mem_op[2], data)).flatten();
                ch.fault_ops.extend(faults);
                if faults == Some(crate::uvm::FaultOp::Replay) {
                    // It names a page directory that is none, so that no translation goes.
                    forwarded = "; a fault replay";
                } else if op == 9 || op == 0xA {
                    let pdb = crate::pdbwatch::memop_pdb(h.mem_op[2], data);
                    ch.tlb_invalidates.push(pdb);
                    // The executor's own cached translations end here too (fb.rs `ExecTlb`).
                    mem.fb.exec_tlb_invalidate(pdb);
                    pdb_note = match pdb {
                        Some(p) => crate::note!(" pdb {p:?}"),
                        None => " all pdbs".into(),
                    };
                    forwarded = "; queued for the host mirrors";
                }
                mem.fb.flush();
                Some(crate::note!(
                    "host MEM_OP {what} (op {op:#x}, A {:#x} B {:#x} C {:#x}{pdb_note}): no cache to act on{forwarded}",
                    h.mem_op[0], h.mem_op[1], h.mem_op[2]
                ))
            }
            // SET_REFERENCE is GPU-owned USERD state. Strict management publishes it
            // synchronously; no GPU work or completion is implied.
            0x50 if strict => {
                let userd = ch.userd.ok_or_else(|| {
                    MethodError::Failed(format!(
                        "strict management chid {} has no USERD for SET_REFERENCE",
                        ch.chid
                    ))
                })?;
                let at = match userd {
                    Target::Fb(pa) => Target::Fb(pa.checked_add(0x48).ok_or_else(|| {
                        MethodError::Failed("SET_REFERENCE USERD address overflow".into())
                    })?),
                    Target::Sys(pa) => Target::Sys(pa.checked_add(0x48).ok_or_else(|| {
                        MethodError::Failed("SET_REFERENCE USERD address overflow".into())
                    })?),
                    _ => {
                        return Err(MethodError::Failed(
                            "SET_REFERENCE USERD aperture is not writable".into(),
                        ))
                    }
                };
                if !mem.write(at, &data.to_le_bytes()) {
                    return Err(MethodError::Failed(format!(
                        "strict management chid {} SET_REFERENCE USERD write failed",
                        ch.chid
                    )));
                }
                mem.fb.flush();
                Some(format!(
                    "strict management SET_REFERENCE USERD {at:?} = {data:#x} [guest]"
                ))
            }
            0x5C => {
                h.sem_addr_lo = data;
                None
            }
            0x60 => {
                if wide_address && data & !0x1ff_ffff != 0 {
                    return Err(MethodError::Failed(format!("host SEM_ADDR_HI {data:#x}: reserved address bits")));
                }
                h.sem_addr_hi = data;
                None
            }
            0x64 => {
                h.sem_payload_lo = data;
                None
            }
            0x68 => {
                h.sem_payload_hi = data;
                None
            }
            0x6C => {
                // SEM_EXECUTE: OPERATION 2:0, PAYLOAD_SIZE 24, RELEASE_TIMESTAMP 25
                // (clc46f.h:209-241, clca6f.h:35-49); address HI : LO 31:2.
                // clca6f.h:35-49 has 25 upper bits; clc46f.h:202-230 has eight.
                let hi_mask = if wide_address { 0x1ff_ffff } else { 0xff };
                let va = ((h.sem_addr_hi as u64 & hi_mask) << 32) | (h.sem_addr_lo as u64 & !3);
                let wide = data & (1 << 24) != 0;
                let payload = ((h.sem_payload_hi as u64) << 32) | h.sem_payload_lo as u64;
                match data & 7 {
                    1 => {
                        let mut b = [0u8; 16];
                        let size = if data & (1 << 25) != 0 {
                            b[..8].copy_from_slice(&payload.to_le_bytes());
                            b[8..].copy_from_slice(&now().to_le_bytes());
                            16
                        } else if wide {
                            b[..8].copy_from_slice(&payload.to_le_bytes());
                            8
                        } else {
                            b[..4].copy_from_slice(&(payload as u32).to_le_bytes());
                            4
                        };
                        let pieces = ce_pieces(mem, root, false, 0, va, size, ch.software_fb_range)
                            .map_err(MethodError::Failed)?;
                        mem.fb.flush();
                        ce_publish(mem, &pieces, &b[..size as usize], if wide { 8 } else { 4 })
                            .map_err(MethodError::Failed)?;
                        mem.fb.flush();
                        Some(crate::note!(
                            "host semaphore release va {va:#x} payload {payload:#x}{} [guest]",
                            if data & (1 << 25) != 0 {
                                " + timestamp [synthesized]"
                            } else {
                                ""
                            }
                        ))
                    }
                    op @ (0 | 2 | 3) => {
                        let mut b = [0u8; 8];
                        let n = if wide { 8 } else { 4 };
                        let pieces =
                            ce_pieces(mem, root, false, 0, va, n as u64, ch.software_fb_range)
                                .map_err(MethodError::Failed)?;
                        ce_read(mem, &pieces, &mut b[..n]).map_err(MethodError::Failed)?;
                        let cur = u64::from_le_bytes(b);
                        let (cur, want) = if wide {
                            (cur, payload)
                        } else {
                            (cur & 0xFFFF_FFFF, payload & 0xFFFF_FFFF)
                        };
                        let ok = match op {
                            0 => cur == want,
                            2 => cur >= want,
                            // ACQ_CIRC_GEQ: (cur - want) as signed >= 0.
                            _ => {
                                if wide {
                                    (cur.wrapping_sub(want) as i64) >= 0
                                } else {
                                    ((cur as u32).wrapping_sub(want as u32) as i32) >= 0
                                }
                            }
                        };
                        if !ok {
                            ch.acquire_wait = Some(AcquireWait {
                                root,
                                va,
                                wide,
                                payload,
                                op: match op {
                                    0 => AcquireOp::Eq,
                                    2 => AcquireOp::Geq,
                                    _ => AcquireOp::CircGeq,
                                },
                            });
                            ACQUIRE_WAITS.store(true, std::sync::atomic::Ordering::Release);
                            return Err(MethodError::Blocked(format!(
                                "host semaphore acquire va {va:#x} op {op}: {cur:#x} vs {want:#x}, channel waits"
                            )));
                        }
                        None
                    }
                    op => {
                        return Err(MethodError::Failed(format!(
                            "host SEM_EXECUTE op {op} not modelled"
                        )))
                    }
                }
            }
            0x78 => {
                mem.fb.flush();
                None
            }
            a if strict => {
                return Err(MethodError::Failed(format!(
                    "strict management chid {} rejects unmodelled host method {a:#x}",
                    ch.chid
                )))
            }
            a if wide_address => {
                return Err(MethodError::Failed(format!("chid {} rejects unmodelled host method {a:#x}", ch.chid)))
            }
            a => Some(format!("host method {a:#x} = {data:#x} not modelled")),
        })
    }

    fn deferred_management_method(
        ch: &mut Channel,
        binding: u32,
        addr: u32,
        api: u32,
    ) -> Result<Option<String>, MethodError> {
        if addr != 0x200 {
            return Err(MethodError::Failed(format!(
                "strict management chid {} rejects class 0x5080 method {addr:#x}",
                ch.chid
            )));
        }
        let objects = if binding == 0x5080 {
            ch.engine_objects_with_handles()
                .filter_map(|(handle, class, _)| (class == 0x5080).then_some(handle))
                .collect::<Vec<_>>()
        } else {
            u16::try_from(binding)
                .ok()
                .and_then(|id| ch.software_objects.get(&id).copied())
                .filter(|(_, class)| *class == 0x5080)
                .map(|(handle, _)| vec![handle])
                .unwrap_or_default()
        };
        let Some(&object) = objects.first() else {
            return Err(MethodError::Failed(format!(
                "strict management chid {} has no recorded 0x5080 object",
                ch.chid
            )));
        };
        if objects.len() != 1 {
            return Err(MethodError::Failed(format!(
                "strict management chid {} has ambiguous 0x5080 objects",
                ch.chid
            )));
        }
        match ch.deferred {
            None => {
                ch.deferred = Some(DeferredState::Pending { object, api });
                Err(MethodError::Blocked(format!(
                    "strict management chid {} deferred object {object:#x} API {api:#x}",
                    ch.chid
                )))
            }
            Some(DeferredState::Pending {
                object: pending_object,
                api: pending_api,
            }) if (pending_object, pending_api) == (object, api) => {
                Err(MethodError::Blocked(format!(
                    "strict management chid {} still waits for object {object:#x} API {api:#x}",
                    ch.chid
                )))
            }
            Some(DeferredState::Completed {
                object: completed_object,
                api: completed_api,
            }) if (completed_object, completed_api) == (object, api) => {
                ch.deferred = None;
                Ok(Some(format!(
                    "strict management chid {} completed object {object:#x} API {api:#x}",
                    ch.chid
                )))
            }
            Some(state) => Err(MethodError::Failed(format!(
                "strict management chid {} deferred state {state:?} does not match object {object:#x} API {api:#x}",
                ch.chid
            ))),
        }
    }

    fn strict_report_method(
        ch: &mut Channel,
        mem: &mut GpuMem,
        root: Target,
        subch: usize,
        addr: u32,
        data: u32,
    ) -> Result<Option<String>, MethodError> {
        let report = &mut ch.strict_reports[subch];
        match addr {
            0x1b00..=0x1b08 if (addr - 0x1b00) % 4 == 0 => {
                let index = ((addr - 0x1b00) / 4) as usize;
                report.words[index] = data;
                report.initialized |= 1 << index;
                Ok(None)
            }
            0x1b0c => {
                if data != 0x1000_f010 {
                    return Err(MethodError::Failed(format!(
                        "strict C597 REPORT_SEMAPHORE_D {data:#x} is not the captured release"
                    )));
                }
                if report.initialized != 0b111 {
                    return Err(MethodError::Failed(
                        "strict C597 report semaphore A/B/C are not initialized".into(),
                    ));
                }
                let high = report.words[0];
                let low = report.words[1];
                let payload = report.words[2];
                if high & !0xff != 0 || low & 3 != 0 {
                    return Err(MethodError::Failed(format!(
                        "strict C597 report semaphore address {high:#x}:{low:#x} is invalid"
                    )));
                }
                let va = (u64::from(high) << 32) | u64::from(low);
                let pieces = ce_pieces(mem, root, false, 0, va, 4, ch.software_fb_range)
                    .map_err(MethodError::Failed)?;
                mem.fb.flush();
                ce_publish(mem, &pieces, &payload.to_le_bytes(), 4).map_err(MethodError::Failed)?;
                mem.fb.flush();
                report.initialized = 0;
                Ok(Some(format!(
                    "strict C597 report semaphore release va {va:#x} = {payload:#x} [guest]"
                )))
            }
            _ => Err(MethodError::Failed(format!(
                "strict C597 method {addr:#x} = {data:#x} not modelled"
            ))),
        }
    }

    /// The `TURING_COMPUTE_A` stub (E5c): report semaphores, inline-to-memory and its
    /// semaphore run; `SEND_PCAS_*` (a kernel launch) is refused and logged, since it
    /// needs the SMs (the execution wall, part 2); everything else is logged and skipped.
    fn compute_method(
        ch: &mut Channel,
        mem: &mut GpuMem,
        root: Target,
        addr: u32,
        data: u32,
        now: Now<'_>,
    ) -> Option<String> {
        let c = &mut ch.compute;
        match addr {
            // NO_OPERATION, WAIT_FOR_IDLE, INVALIDATE_SHADER_CACHES and the no-op spares:
            // nothing is cached or in flight here.
            0x100 | 0x110 | 0x1F0..=0x1FC | 0x21C => None,
            0x180 => {
                c.line_length_in = data;
                None
            }
            0x184 => {
                c.line_count = data;
                None
            }
            0x188 => {
                c.offset_out.0 = data & 0x1FFFF;
                None
            }
            0x18C => {
                c.offset_out.1 = data;
                None
            }
            0x190 => {
                c.pitch_out = data;
                None
            }
            // LAUNCH_DMA (clc5c0.h:141-172): the data follows as LOAD_INLINE_DATA.
            0x1B0 => {
                let lines = c.line_count.max(1) as usize;
                let bytes = (c.line_length_in as usize).saturating_mul(lines);
                if bytes > 1 << 24 {
                    return Some(format!("compute I2M of {bytes} bytes refused"));
                }
                c.i2m = Some((data, bytes, Vec::with_capacity(bytes)));
                if bytes == 0 {
                    return Self::i2m_finish(c, mem, root, now);
                }
                None
            }
            0x1B4 => {
                let Some((_, want, buf)) = c.i2m.as_mut() else {
                    return Some(format!(
                        "compute LOAD_INLINE_DATA {data:#x} without LAUNCH_DMA"
                    ));
                };
                let take = (*want - buf.len()).min(4);
                buf.extend_from_slice(&data.to_le_bytes()[..take]);
                if buf.len() >= *want {
                    return Self::i2m_finish(c, mem, root, now);
                }
                None
            }
            0x1DC => {
                c.i2m_sem[0] = data & 0xFF;
                None
            }
            0x1E0 => {
                c.i2m_sem[1] = data;
                None
            }
            0x1E4 => {
                c.i2m_sem[2] = data;
                None
            }
            0x2B4 => {
                c.pcas_a = data;
                None
            }
            // SET_SPA_VERSION: nothing executes shaders here.
            0x310 => None,
            // SET_INLINE_QMD_ADDRESS_A/B (clc5c0.h:390-394).
            0x318 => {
                c.qmd_addr.0 = data;
                None
            }
            0x31C => {
                c.qmd_addr.1 = data;
                None
            }
            // LOAD_INLINE_QMD_DATA(i) (clc5c0.h:396): the last dword launches the grid.
            0x320..=0x41C => {
                let i = ((addr - 0x320) / 4) as usize;
                c.qmd.resize(64, 0);
                c.qmd[i] = data;
                if i < 63 {
                    return None;
                }
                ch.launches_refused += 1;
                Some(format!(
                    "compute KERNEL LAUNCH NOT EXECUTED (needs the physical GPU) [execution wall]: {}",
                    describe_qmd(c.qmd_addr, &c.qmd)
                ))
            }
            0x2B8 | 0x2BC => {
                ch.launches_refused += 1;
                Some(format!(
                    "compute KERNEL LAUNCH NOT EXECUTED (needs the physical GPU): {} {data:#x}, QMD at va {:#x} [execution wall]",
                    if addr == 0x2B8 { "SEND_PCAS_B" } else { "SEND_SIGNALING_PCAS_B" },
                    (c.pcas_a as u64) << 8
                ))
            }
            0x1B00 => {
                c.sem[0] = data & 0xFF;
                None
            }
            0x1B04 => {
                c.sem[1] = data;
                None
            }
            0x1B08 => {
                c.sem[2] = data;
                None
            }
            // SET_REPORT_SEMAPHORE_D (clc5c0.h:631-660).
            0x1B0C => {
                let va = ((c.sem[0] as u64) << 32) | c.sem[1] as u64;
                let payload = c.sem[2];
                if data & 3 != 0 {
                    return Some(format!(
                        "compute report semaphore op {} at va {va:#x} not modelled",
                        data & 3
                    ));
                }
                let one_word = data & (1 << 28) != 0;
                let value = if data & (1 << 3) != 0 {
                    let mut b = [0u8; 4];
                    if let Err(e) = mem.read_va(root, va, &mut b) {
                        return Some(format!("compute report semaphore va {va:#x}: {e}"));
                    }
                    let old = u32::from_le_bytes(b);
                    // REDUCTION_OP 11:9 ADD MIN MAX INC DEC AND OR XOR, FORMAT 18:17
                    // 0 unsigned (clc5c0.h:647-660).
                    let signed = (data >> 17) & 3 == 1;
                    compute_reduce((data >> 9) & 7, signed, old, payload)
                } else {
                    payload
                };
                let r = if one_word {
                    mem.write_va(root, va, &value.to_le_bytes())
                } else {
                    let mut b = [0u8; 16];
                    b[..4].copy_from_slice(&value.to_le_bytes());
                    b[8..].copy_from_slice(&now().to_le_bytes());
                    mem.write_va(root, va, &b)
                };
                Some(match r {
                    Ok(()) => format!(
                        "compute report semaphore release va {va:#x} = {value:#x}{} [guest]{}",
                        if one_word {
                            ""
                        } else {
                            " + timestamp [synthesized]"
                        },
                        if data & (1 << 20) != 0 {
                            " (awaken requested, no event posted)"
                        } else {
                            ""
                        }
                    ),
                    Err(e) => format!("compute report semaphore release va {va:#x}: {e}"),
                })
            }
            a => Some(format!("compute method {a:#x} = {data:#x} skipped")),
        }
    }

    /// The end of an inline-to-memory transfer: the data to OFFSET_OUT (pitch layout),
    /// then the optional semaphore release.
    fn i2m_finish(
        c: &mut ComputeState,
        mem: &mut GpuMem,
        root: Target,
        now: Now<'_>,
    ) -> Option<String> {
        let (launch, _, buf) = c.i2m.take()?;
        let dst = ((c.offset_out.0 as u64) << 32) | c.offset_out.1 as u64;
        let mut parts = Vec::new();
        if launch & 1 == 0 {
            parts.push(format!(
                "compute I2M {} bytes to va {dst:#x}: block-linear layout not modelled",
                buf.len()
            ));
        } else {
            let line = (c.line_length_in as usize).max(1);
            let mut res = Ok(());
            for (i, chunk) in buf.chunks(line).enumerate() {
                res = mem.write_va(root, dst + i as u64 * c.pitch_out as u64, chunk);
                if res.is_err() {
                    break;
                }
            }
            parts.push(match res {
                Ok(()) => format!("compute I2M {} bytes -> va {dst:#x} [guest]", buf.len()),
                Err(e) => format!("compute I2M -> va {dst:#x} FAILED: {e}"),
            });
        }
        // COMPLETION_TYPE 5:4 = 2: release the I2M semaphore; STRUCT_SIZE 12 one word.
        if (launch >> 4) & 3 == 2 {
            let va = ((c.i2m_sem[0] as u64) << 32) | c.i2m_sem[1] as u64;
            let r = if launch & (1 << 12) != 0 {
                mem.write_va(root, va, &c.i2m_sem[2].to_le_bytes())
            } else {
                let mut b = [0u8; 16];
                b[..4].copy_from_slice(&c.i2m_sem[2].to_le_bytes());
                b[8..].copy_from_slice(&now().to_le_bytes());
                mem.write_va(root, va, &b)
            };
            parts.push(match r {
                Ok(()) => format!(
                    "compute I2M semaphore va {va:#x} = {:#x} [guest]",
                    c.i2m_sem[2]
                ),
                Err(e) => format!("compute I2M semaphore va {va:#x}: {e}"),
            });
        }
        if (launch >> 8) & 3 != 0 {
            parts.push("interrupt requested (not raised)".into());
        }
        Some(parts.join("; "))
    }

    fn ce_method(
        ch: &mut Channel,
        mem: &mut GpuMem,
        root: Target,
        addr: u32,
        data: u32,
        now: Now<'_>,
        wide_address: bool,
    ) -> Result<Option<String>, MethodError> {
        let c = &mut ch.ce;
        // clc8b5.h:28-32,95-104 and clc5b5.h:39-45,139-154.
        let upper_mask = if wide_address { 0x1ff_ffff } else { 0x1_ffff };
        if wide_address && matches!(addr, 0x240 | 0x400 | 0x408) && data & !upper_mask != 0 {
            return Err(MethodError::Failed(format!("CE upper address {data:#x}: reserved bits")));
        }
        // clc8b5.h:83-94: secure/nondefault copy, scrub and four-word payload
        // need separate handling; no completion may stand in for them.
        if wide_address && addr == 0x300 && data & ((3 << 20) | (1 << 23) | (1 << 27)) != 0 {
            return Err(MethodError::Failed(format!("CE LAUNCH_DMA {data:#x}: unsupported Blackwell mode")));
        }
        match addr {
            0x100 => {}
            0x240 => c.sem_upper = data & upper_mask,
            0x244 => c.sem_lower = data,
            0x248 => c.sem_payload = data,
            0x260 => c.src_phys = data,
            0x264 => c.dst_phys = data,
            0x300 => {
                let (fb_range, slice) = (ch.software_fb_range, ch.ce_slice);
                if let Some(note) = Self::join_batch(&mut ch.ce, mem, root, data, fb_range) {
                    return Ok(Some(note));
                }
                Self::finish_batch(&mut ch.ce, mem)?;
                let mut r = Self::launch_dma(&mut ch.ce, mem, root, data, now, fb_range, slice);
                let t0 = crate::watch::Watch::start();
                while matches!(r, Ok(CeOutcome::OnDevice(_))) && ch.ce.device_wait.as_ref().is_some_and(|w| t0.elapsed() < w.inline) {
                    std::hint::spin_loop();
                    r = Self::launch_dma(&mut ch.ce, mem, root, data, now, fb_range, slice);
                }
                // The device lock is held here: only a short push is worth it, and only once.
                if let Some(w) = &mut ch.ce.device_wait {
                    w.inline = std::time::Duration::ZERO;
                }
                return match r.map_err(MethodError::Failed)? {
                    CeOutcome::Done(note) => {
                        ch.software_nonstall |= (data >> 5) & 3 != 0;
                        Ok(Some(note))
                    }
                    CeOutcome::Sliced(note) => {
                        CE_SLICES_PENDING.store(true, std::sync::atomic::Ordering::Release);
                        Err(MethodError::Blocked(note))
                    }
                    CeOutcome::OnDevice(note) => {
                        DEVICE_CE_WAITS.store(true, std::sync::atomic::Ordering::Release);
                        if let Some(clock) = SLICE_CLOCK.get() {
                            clock.unpark();
                        }
                        Err(MethodError::Blocked(note))
                    }
                };
            }
            0x400 => c.offset_in.0 = data & upper_mask,
            0x404 => c.offset_in.1 = data,
            0x408 => c.offset_out.0 = data & upper_mask,
            0x40C => c.offset_out.1 = data,
            0x410 => c.pitch_in = data,
            0x414 => c.pitch_out = data,
            0x418 => c.line_length_in = data,
            0x41C => c.line_count = data,
            0x700 => c.remap_const_a = data,
            0x704 => c.remap_const_b = data,
            0x708 => c.remap_components = data,
            a => {
                return Err(MethodError::Failed(format!(
                    "ce method {a:#x} = {data:#x} not modelled"
                )))
            }
        }
        Ok(None)
    }

    /// Take the copy of LAUNCH_DMA `v` into the batch ([`CeBatch`]), if it is one for the device
    /// CE that says nothing about its end.
    fn join_batch(c: &mut CeState, mem: &mut GpuMem, root: Target, v: u32, fb_range: Option<(u64, u64)>) -> Option<String> {
        // Pitch layouts, and besides them the type, FLUSH_ENABLE, MULTI_LINE of a single line,
        // FORCE_RMWDISABLE, the address types, the L2 bypasses and DISABLE_PLC.
        const PITCH: u32 = 1 << 7 | 1 << 8;
        const PLAIN: u32 = 7 | PITCH | 1 << 9 | 1 << 11 | 1 << 12 | 1 << 13 | 1 << 20 | 1 << 21 | 1 << 26;
        let n = u64::from(c.line_length_in);
        if v & !PLAIN != 0
            || v & PITCH != PITCH
            || v & (1 << 9) != 0 && c.line_count != 1
            || !matches!(v & 3, 1 | 2)
            || !(DEVCE_VRAM_READ_MIN..=CE_BATCH_COPY).contains(&n)
            || c.progress.is_some()
            || c.device_wait.is_some()
            || c.device_at.is_some()
            || c.batch.as_ref().is_some_and(|b| b.push.is_some() || b.bytes + n > CE_BATCH_BYTES)
        {
            return None;
        }
        let engine = mem.fb.device_ce()?;
        let src = ((c.offset_in.0 as u64) << 32) | c.offset_in.1 as u64;
        let dst = ((c.offset_out.0 as u64) << 32) | c.offset_out.1 as u64;
        let (src_phys, dst_phys) = (v & (1 << 12) != 0, v & (1 << 13) != 0);
        // An address the batch may be writing the page table of.
        if !(src_phys && dst_phys) && c.batch.as_ref().is_some_and(|b| b.physical) {
            return None;
        }
        if mem.fb.ce_packed() {
            let packed = |phys: bool, at: u64| !phys && [at, at.saturating_add(n - 1)].iter().any(|&a| mem.fb.packed_at(Some(mem.sys), root, a));
            if packed(src_phys, src) || packed(dst_phys, dst) {
                return None;
            }
        }
        crate::flight::note("ce plan", n, v.into());
        let from = ce_pieces(mem, root, src_phys, c.src_phys, src, n, fb_range).ok()?;
        let to = ce_pieces(mem, root, dst_phys, c.dst_phys, dst, n, fb_range).ok()?;
        // The first of a batch as for a push of its own ([`Self::launch_dma`]): a small copy that
        // reads no VRAM is the CPU's, unless its target has no window yet.
        let in_vram = |p: &Pieces| p.iter().any(|(t, _)| matches!(t, Target::Fb(_)));
        let cold = || n >= DEVCE_COLD_MIN && to.iter().any(|&(t, n)| matches!(t, Target::Fb(pa) if !mem.fb.window_ready(pa, n)));
        if c.batch.is_none() && n < crate::devce::MIN_BYTES && !in_vram(&from) && !cold() {
            return None;
        }
        let w = {
            let e = engine.lock().unwrap_or_else(|e| e.into_inner());
            if e.off().is_some() {
                return None;
            }
            e.window()
        };
        let ops = crate::devce::plan_copy(&w.view(false), &w.view(false), mem.fb, &|a, n| mem.sys.host_iova(a, n), &from, &to, v & 3 == 1).ok()?;
        let b = c.batch.get_or_insert_default();
        if b.ops.len() + ops.len() > crate::devce::MAX_OPS {
            return None;
        }
        for op in ops {
            crate::devce::append(&mut b.ops, op);
        }
        for &(t, n) in &to {
            if let Target::Fb(pa) = t {
                match b.ranges.last_mut() {
                    Some((a, l)) if *a + *l == pa => *l += n as u64,
                    _ => b.ranges.push((pa, n as u64)),
                }
            }
        }
        b.copies.push((from, to));
        b.bytes += n;
        b.physical |= dst_phys;
        Some(crate::note!("ce memcopy {n} bytes -> {dst:#x} joins a batch of {} [host]", b.copies.len()))
    }

    /// Hand the open batch to the card and wait for it. Blocked: not done yet, the channel comes
    /// back to the same method.
    fn finish_batch(c: &mut CeState, mem: &mut GpuMem) -> Result<(), MethodError> {
        let Some(b) = c.batch.as_mut() else {
            return Ok(());
        };
        let later = |what: String| {
            DEVICE_CE_WAITS.store(true, std::sync::atomic::Ordering::Release);
            if let Some(clock) = SLICE_CLOCK.get() {
                clock.unpark();
            }
            Err(MethodError::Blocked(what))
        };
        // Under the device lock only as long as a push of this size takes, and only once.
        let mut patience = std::time::Duration::ZERO;
        let refused = loop {
            let Some((engine, seq)) = &b.push else {
                let Some(engine) = mem.fb.device_ce() else {
                    break Some("no device CE".to_string());
                };
                let mut e = engine.lock().unwrap_or_else(|e| e.into_inner());
                if e.busy(mem.fb) {
                    return later(crate::note!("ce batch of {} waits for the device CE (busy) [host]", b.copies.len()));
                }
                let (n, chid) = (b.copies.len(), c.chid);
                crate::flight::note("ce planned", b.ops.len() as u64, n as u64);
                match e.submit(mem.fb, &b.ops, chid, b.ranges.clone()) {
                    Ok(seq) => {
                        CE_BATCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        CE_BATCHED.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
                        patience = e.inline(b.bytes) * 3;
                        drop(e);
                        b.push = Some((engine, seq));
                    }
                    Err(why) => break Some(why),
                }
                continue;
            };
            let seq = *seq;
            let t0 = crate::watch::Watch::start();
            let polled = loop {
                let polled = engine.lock().unwrap_or_else(|e| e.into_inner()).poll(mem.fb, seq);
                if polled != crate::devce::Poll::Pending || t0.elapsed() >= patience {
                    break polled;
                }
                std::hint::spin_loop();
            };
            match polled {
                crate::devce::Poll::Done => break None,
                crate::devce::Poll::Pending => return later(crate::note!("ce batch of {} waits for device CE push {seq} [host]", b.copies.len())),
                crate::devce::Poll::Failed(why) => break Some(why),
            }
        };
        let b = c.batch.take().expect("checked");
        let Some(why) = refused else {
            return Ok(());
        };
        eprintln!("vfio-user-nvgpu: device CE: {why}; {} copies in a row run on the CPU", b.copies.len());
        for (from, to) in &b.copies {
            let mut data = Vec::new();
            for &(t, n) in from {
                let at = data.len();
                data.resize(at + n, 0);
                if !mem.read(t, &mut data[at..]) {
                    return Err(MethodError::Failed(format!("CE read {t:?}+{n:#x} failed")));
                }
            }
            let mut done = 0;
            for &(t, n) in to {
                if !mem.write(t, &data[done..done + n]) {
                    return Err(MethodError::Failed(format!("CE write {t:?}+{n:#x} failed")));
                }
                done += n;
                c.wrote_sys |= matches!(t, Target::Sys(_));
            }
        }
        if std::mem::take(&mut c.wrote_sys) {
            CE_SYS_WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            mem.fb.drop_l2_guest_ram();
        }
        Ok(())
    }

    /// uvm_pte_batch_flush_ptes_memset: up to four adjacent 64-bit constants. Only
    /// physical vidmem, so no earlier store can change a later address translation.
    /// Leave every other packet (including a flush or release) to the usual decoder.
    fn pte_fills(
        ch: &mut Channel,
        mem: &mut GpuMem,
        words: &[u32],
        classes: &ChannelClasses,
        notes: &mut Vec<String>,
    ) -> Result<usize, String> {
        let sub = words[0] & (7 << 13);
        let class = ch.bound_class(ch.objects[(sub >> 13) as usize]);
        let c = &mut ch.ce;
        if (class != classes.copy && class != 0) || c.batch.is_some() || c.progress.is_some()
            || c.device_wait.is_some() || c.device_at.is_some() || c.wrote_sys
        {
            return Ok(0);
        }
        let inc = |addr: u32, n: u32| (1u32 << 29) | sub | (n << 16) | (addr >> 2);
        let mut bytes = [0u8; 32];
        let mut start = 0;
        let mut len = 0;
        for p in words.chunks_exact(13).take(4) {
            if p[0] != inc(0x700, 3) || p[3] != 0x0103_0054
                || p[4] != inc(0x264, 1) || p[5] != 0
                || p[6] != inc(0x408, 2) || p[7] > 0x1_ffff
                || p[9] != inc(0x418, 1) || p[10] != 1
                || p[11] != inc(0x300, 1) || !matches!(p[12], 0x2581 | 0x0400_2581)
            {
                break;
            }
            let dst = (u64::from(p[7]) << 32) | u64::from(p[8]);
            if len == 0 {
                start = dst;
            }
            if dst & 7 != 0 || dst != start + len as u64 || dst >> 12 != start >> 12 {
                break;
            }
            bytes[len..len + 4].copy_from_slice(&p[1].to_le_bytes());
            bytes[len + 4..len + 8].copy_from_slice(&p[2].to_le_bytes());
            len += 8;
        }
        // On refusal run the ordinary methods: a valid prefix still has to land.
        let to = Target::Fb(start);
        if len == 0 || ce_reachable(mem, to, len as u64, ch.software_fb_range).is_err() {
            return Ok(0);
        }
        // A failed window map drops the store after the watchers have seen it.
        // On a cold window let the decoder expose only the first entry on failure.
        if len > 8 && !mem.fb.window_ready(mem.fb.remap(start), len) {
            return Ok(0);
        }
        let failed = mem.fb.vram_stats().map_or(0, |s| s.failed);
        let ok = mem.post(to, &bytes[..len]) && mem.fb.vram_stats().map_or(0, |s| s.failed) == failed;
        // The decoder installs the registers and counts the launch before attempting it.
        let executed = if ok { len } else { 8 };
        let used = executed / 8 * 13;
        let last = &words[used - 13..used];
        c.remap_const_a = last[1];
        c.remap_const_b = last[2];
        c.remap_components = last[3];
        c.dst_phys = 0;
        c.offset_out = (last[7], last[8]);
        c.line_length_in = 1;
        ch.methods_done += executed as u64; // eight methods per eight bytes
        if !ok {
            let why = format!("CE fill {to:?}+{len:#x} failed");
            ch.software_failed = true;
            ch.software_failure = Some(why.clone());
            ch.software_nonstall = false;
            return Err(why);
        }
        for off in (0..len).step_by(8).take(MAX_SEGMENT_NOTES.saturating_sub(notes.len())) {
            notes.push(crate::note!("ce memset 8 bytes -> {:?} [guest]", Target::Fb(start + off as u64)));
        }
        Ok(used)
    }

    /// A copy of a few bytes and nothing else, as nvidia-uvm writes page tables: an entry per
    /// LAUNCH_DMA, thousands for one repaired range. `None`: not one of those.
    fn small_copy(
        c: &mut CeState,
        mem: &mut GpuMem,
        root: Target,
        v: u32,
        fb_range: Option<(u64, u64)>,
    ) -> Result<Option<CeOutcome>, String> {
        // DATA_TRANSFER_TYPE, the layouts and the address types; no FLUSH_ENABLE, semaphore,
        // interrupt, MULTI_LINE, REMAP or anything of the general way.
        const PLAIN: u32 = 3 | 1 << 7 | 1 << 8 | 1 << 12 | 1 << 13;
        let n = c.line_length_in as usize;
        if v & !PLAIN != 0
            || !matches!(v & 3, 1 | 2)
            || !(1..=CE_SMALL).contains(&n)
            || c.progress.is_some()
            || c.device_wait.is_some()
            || c.device_at.is_some()
            || mem.fb.ce_packed()
        {
            return Ok(None);
        }
        let src = ((c.offset_in.0 as u64) << 32) | c.offset_in.1 as u64;
        let dst = ((c.offset_out.0 as u64) << 32) | c.offset_out.1 as u64;
        let place = |mem: &GpuMem, phys: bool, mode: u32, at: u64| -> Result<Option<Target>, String> {
            let t = match (phys, mode) {
                (false, _) => match mem.fb.translate_within_page(Some(mem.sys), root, at, n as u64) {
                    Some(t) => t,
                    None => return Ok(None),
                },
                (true, 0) => Target::Fb(at),
                (true, 1 | 2) => Target::Sys(at),
                _ => return Err(format!("CE physical mode/kind {mode:#x} not implemented")),
            };
            ce_reachable(mem, t, n as u64, fb_range)?;
            Ok(Some(t))
        };
        let (Some(from), Some(to)) = (
            place(mem, v & (1 << 12) != 0, c.src_phys, src)?,
            place(mem, v & (1 << 13) != 0, c.dst_phys, dst)?,
        ) else {
            return Ok(None);
        };
        let failed = |mem: &GpuMem| mem.fb.vram_stats().map_or(0, |s| s.failed);
        let before = failed(mem);
        let mut b = [0u8; CE_SMALL];
        if !mem.read(from, &mut b[..n]) || failed(mem) != before {
            return Err(format!("CE read {from:?}+{n:#x} failed"));
        }
        if !mem.post(to, &b[..n]) || failed(mem) != before {
            return Err(format!("CE write {to:?}+{n:#x} failed"));
        }
        c.wrote_sys |= matches!(to, Target::Sys(_));
        // Guest RAM behind the card's L2: the lines go now, for nothing after it may.
        if std::mem::take(&mut c.wrote_sys) {
            CE_SYS_WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            mem.fb.drop_l2_guest_ram();
        }
        Ok(Some(CeOutcome::Done(crate::note!("ce memcopy {n} bytes -> {dst:#x} [guest]"))))
    }

    /// Execute the bounded linear/constant-remap subset before publishing completion.
    /// Unsupported shapes and inaccessible memory leave GPGet and semaphores unchanged. A
    /// transfer runs for at most `budget` per call: a longer one returns
    /// [`CeOutcome::Sliced`] and continues where it stopped at the next call with the same
    /// LAUNCH_DMA, so the device's message loop answers between slices (run P29: a 64 MiB
    /// read-back of VRAM held the loop 6.7 s and QEMU dropped the device at its 5 s reply
    /// timeout; on Linux the scrubber's memsets stalled the desktop).
    fn launch_dma(
        c: &mut CeState,
        mem: &mut GpuMem,
        root: Target,
        v: u32,
        now: Now<'_>,
        fb_range: Option<(u64, u64)>,
        budget: std::time::Duration,
    ) -> Result<CeOutcome, String> {
        if let Some(done) = Self::small_copy(c, mem, root, v, fb_range)? {
            return Ok(done);
        }
        let transfer = v & 3;
        let sem = (v >> 3) & 3;
        let interrupt = (v >> 5) & 3;
        let multi = v & (1 << 9) != 0;
        let remap = v & (1 << 10) != 0;
        let src_phys = v & (1 << 12) != 0;
        let dst_phys = v & (1 << 13) != 0;
        if transfer == 3 || sem == 3 || interrupt == 1 || interrupt == 3 {
            return Err(format!(
                "CE LAUNCH_DMA {v:#x}: unsupported transfer/semaphore/blocking interrupt"
            ));
        }
        if v & (3 << 22) != 0 || v >> 28 != 0 {
            return Err(format!(
                "CE LAUNCH_DMA {v:#x}: protected/reserved operation refused"
            ));
        }
        // SET_REMAP_COMPONENTS as far as this transfer uses it: a constant remap (a memset)
        // reads no source; a general one (a source component or NO_WRITE) runs on the CPU
        // element by element ([`RemapShape`]).
        let shape = if remap && transfer != 0 {
            Some(RemapShape::of(c.remap_components)?)
        } else {
            None
        };
        let general = shape.is_some_and(|s| !s.constant());
        let reads_src = shape.is_none_or(|s| s.reads_source());
        if multi && transfer != 0 && ((v & (1 << 8) == 0) || (reads_src && v & (1 << 7) == 0)) {
            return Err("CE multiline block-linear transfer is not implemented".into());
        }
        let src = ((c.offset_in.0 as u64) << 32) | c.offset_in.1 as u64;
        let dst = ((c.offset_out.0 as u64) << 32) | c.offset_out.1 as u64;
        let sem_va = ((c.sem_upper as u64) << 32) | c.sem_lower as u64;
        // Resolve the completion destination before changing any transfer data.
        let sem_pieces = if sem != 0 {
            ce_pieces(
                mem,
                root,
                false,
                0,
                sem_va,
                if sem == 1 { 4 } else { 16 },
                fb_range,
            )?
        } else {
            Vec::new()
        };
        if sem == 2 && v & (1 << 19) != 0 {
            return Err("CE four-word semaphore reduction is not implemented".into());
        }
        let mut parts = Vec::new();
        if transfer != 0 {
            let lines = if multi { c.line_count as u64 } else { 1 };
            let bytes_per_line = if remap {
                (c.line_length_in as u64)
                    .checked_mul((((c.remap_components >> 16) & 3) + 1) as u64)
                    .and_then(|n| n.checked_mul((((c.remap_components >> 24) & 3) + 1) as u64))
                    .ok_or("CE remap size overflow")?
            } else {
                c.line_length_in as u64
            };
            // With a remap LINE_LENGTH_IN counts elements: the source reads NUM_SRC_COMPONENTS
            // components of each, the destination writes NUM_DST_COMPONENTS.
            let src_bytes_per_line = match shape {
                Some(s) => (c.line_length_in as u64)
                    .checked_mul(s.src_elem() as u64)
                    .ok_or("CE remap size overflow")?,
                None => bytes_per_line,
            };
            let bytes = bytes_per_line
                .checked_mul(lines)
                .ok_or("CE transfer size overflow")?;
            // A memset (constant remap) writes the guest's own memory with no buffer the
            // size of the transfer, so it gets the larger fill budget: the guest's scrubber
            // clears freed allocations in one LAUNCH_DMA (132448256 bytes seen, 615 with
            // scrub-on-free, 2026-09-28). A copy keeps the copy budget.
            let max = if remap && !reads_src {
                CE_MAX_FILL_BYTES
            } else {
                CE_MAX_BYTES
            };
            if lines > CE_MAX_LINES
                || bytes_per_line > max
                || bytes > max
                || (reads_src && src_bytes_per_line.saturating_mul(lines) > max)
            {
                return Err(format!(
                    "CE transfer {lines} lines/{bytes} bytes exceeds software budget"
                ));
            }
            // A transfer that fits one slice is validated whole before its first write; a
            // longer one chunk by chunk (a fault then stops it part-way, as on hardware, and
            // no completion is published). Physical addresses never become host physical
            // addresses (ce_pieces checks each piece against the guest's own memory).
            let key = CeKey {
                v,
                src,
                dst,
                lines,
                bytes_per_line,
                components: c.remap_components,
            };
            let row_at = |base: u64, pitch: u32, line: u64| {
                base.checked_add(if multi { line * pitch as u64 } else { 0 })
            };
            let what = if general {
                "remap"
            } else if remap {
                "memset"
            } else {
                "memcopy"
            };
            // The device CE (devce.rs): a large transfer's bytes on the device-owned host copy
            // engine, submitted once and waited for through the held replay (the vfio-user
            // loop never waits for it). The guest's semaphore follows as on the CPU path; a
            // failed or refused device CE leaves the transfer to the CPU, never an RC.
            let mut on_device = None;
            // Memory the guest maps compressible: only the engine reads and writes it as such,
            // however short the transfer. The CPU would take the raw words. A surface is of one
            // kind, so the first and the last byte say it; when they differ the CPU's way stays.
            let last = lines.saturating_sub(1);
            let ends = |phys: bool, base: u64, pitch: u32, len: u64| {
                if phys || !mem.fb.ce_packed() {
                    return (false, false);
                }
                let end = row_at(base, pitch, last).and_then(|a| a.checked_add(len.max(1) - 1));
                let at = |a: u64| mem.fb.packed_at(Some(mem.sys), root, a);
                (at(base), end.is_some_and(at))
            };
            let from = if reads_src { ends(src_phys, src, c.pitch_in, src_bytes_per_line) } else { (false, false) };
            let to = ends(dst_phys, dst, c.pitch_out, bytes_per_line);
            let (from_packed, to_packed) = (from.0 && from.1, to.0 && to.1);
            let packed = from_packed || to_packed;
            let mut refused = None;
            let mut to_cpu = false;
            // Not yet begun by the CPU.
            let fresh = c.progress.is_none();
            if let Some(w) = c.device_wait.take().filter(|w| w.key == key) {
                let polled = w
                    .engine
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .poll(mem.fb, w.seq);
                match polled {
                    crate::devce::Poll::Done => {
                        if let Some((pa, want)) = &w.check {
                            let mut got = vec![0u8; want.len()];
                            if !mem.read(Target::Fb(*pa), &mut got) || &got != want {
                                DEVCE_NO_WRITE_BAD
                                    .store(true, std::sync::atomic::Ordering::Relaxed);
                                parts.push(format!(
                                    "ERROR device CE: NO_WRITE remap (components {:#x}) left {got:02x?} at FB {pa:#x}, the class says {want:02x?}; later NO_WRITE remaps stay on the CPU",
                                    c.remap_components
                                ));
                            }
                        }
                        match w.next {
                            Some((line, offset)) => c.device_at = Some(CeProgress { key, line, offset }),
                            None => on_device = Some(w.seq),
                        }
                    }
                    crate::devce::Poll::Pending => {
                        let seq = w.seq;
                        c.device_wait = Some(w);
                        return Ok(CeOutcome::OnDevice(crate::note!(
                            "ce {what} of {bytes} bytes waits for device CE push {seq} [host]"
                        )));
                    }
                    crate::devce::Poll::Failed(why) => {
                        parts.push(format!("device CE: {why}; this transfer runs on the CPU"));
                        (c.progress, c.device_at) = (None, None);
                        to_cpu = true;
                    }
                }
            }
            if on_device.is_none()
                && !to_cpu
                && c.progress.is_none()
                // A remap that reads no source (constants and NO_WRITE components) runs on
                // the host engine as the guest set it; a remap copy stays on the CPU.
                && shape.is_none_or(|s| !s.reads_source())
                && !(general && DEVCE_NO_WRITE_BAD.load(std::sync::atomic::Ordering::Relaxed))
                && !(general && to_packed)
                && (bytes >= crate::devce::MIN_BYTES || packed || (!remap && bytes >= DEVCE_VRAM_READ_MIN))
            {
                if let Some(engine) = mem.fb.device_ce() {
                    let mut e = engine.lock().unwrap_or_else(|e| e.into_inner());
                    // Not planned for nothing: a transfer of this size waits for its turn.
                    if (bytes >= crate::devce::MIN_BYTES || packed) && e.busy(mem.fb) {
                        return Ok(CeOutcome::OnDevice(crate::note!(
                            "ce {what} of {bytes} bytes waits for the device CE (busy) [host]"
                        )));
                    }
                    let at = c.device_at.take().filter(|p| p.key == key).map(|p| (p.line, p.offset));
                    crate::flight::note("ce plan", bytes, v.into());
                    if e.off().is_none() {
                        let w = e.window();
                        let elem = shape.map_or(1, |s| s.dst_elem()) as u64;
                        // From `at` to the end, or (`part`) as much as one push takes: the
                        // operations, the FB ranges they write, and where the next push begins.
                        #[allow(clippy::type_complexity)]
                        let plan_from =
                            |at: (u64, u64), part: bool| -> Result<(Vec<crate::devce::Op>, Vec<(u64, u64)>, Option<(u64, u64)>), String> {
                                let (mut from, mut to) = (Vec::new(), Vec::new());
                                let mut runs = [crate::devce::RunCount::default(); 2];
                                let mut next = None;
                                let (mut line, mut offset) = at;
                                while line < lines {
                                    let s_at = row_at(src, c.pitch_in, line).and_then(|a| a.checked_add(offset)).ok_or("overflow")?;
                                    let d_at = row_at(dst, c.pitch_out, line).and_then(|a| a.checked_add(offset)).ok_or("overflow")?;
                                    let mut n = bytes_per_line - offset;
                                    if part {
                                        n = n.min(DEVCE_PART_STEP / elem * elem);
                                    }
                                    let s = match remap {
                                        true => Vec::new(),
                                        false => ce_pieces(mem, root, src_phys, c.src_phys, s_at, n, fb_range)?,
                                    };
                                    let d = ce_pieces(mem, root, dst_phys, c.dst_phys, d_at, n, fb_range)?;
                                    if part {
                                        runs[0].add(&s);
                                        runs[1].add(&d);
                                        if runs[0].runs + runs[1].runs > crate::devce::MAX_OPS && !to.is_empty() {
                                            next = Some((line, offset));
                                            break;
                                        }
                                    }
                                    from.extend(s);
                                    to.extend(d);
                                    offset += n;
                                    if offset >= bytes_per_line {
                                        (line, offset) = (line + 1, 0);
                                    }
                                }
                                // A small copy goes to the device CE only when it reads VRAM:
                                // the CPU reads VRAM through the BAR1 windows at about 10 MB/s
                                // (Windows C81: 63512 CPU copies, 19.9 s), while writes and guest
                                // RAM reads are fast on the CPU, unless a page goes where no
                                // window is mapped: every new block of managed memory.
                                let cold = |to: &[(Target, usize)]| {
                                    bytes >= DEVCE_COLD_MIN
                                        && to.iter().any(|&(t, n)| matches!(t, Target::Fb(pa) if !mem.fb.window_ready(pa, n)))
                                };
                                if !remap
                                    && !packed
                                    && bytes < crate::devce::MIN_BYTES
                                    && !from.iter().any(|(t, _)| matches!(t, Target::Fb(_)))
                                    && !cold(&to)
                                {
                                    return Err("a small copy without a VRAM source stays on the CPU".into());
                                }
                                let ops = if remap {
                                    let r = crate::devce::Remap {
                                        const_a: c.remap_const_a,
                                        const_b: c.remap_const_b,
                                        // No component reads the source here, so
                                        // NUM_SRC_COMPONENTS (21:20) is ONE, as in the
                                        // engine's own memsets: nothing else changes.
                                        components: c.remap_components & !(3 << 20),
                                    };
                                    crate::devce::plan_fill(
                                        &w.view(to_packed),
                                        mem.fb,
                                        &|a, n| mem.sys.host_iova(a, n),
                                        &to,
                                        elem,
                                        r,
                                    )?
                                } else {
                                    crate::devce::plan_copy(&w.view(from_packed), &w.view(to_packed), mem.fb, &|a, n| mem.sys.host_iova(a, n), &from, &to, false)?
                                };
                                // The written FB ranges, merged where contiguous.
                                let mut ranges: Vec<(u64, u64)> = Vec::new();
                                for &(t, n) in &to {
                                    if let Target::Fb(pa) = t {
                                        match ranges.last_mut() {
                                            Some((a, l)) if *a + *l == pa => *l += n as u64,
                                            _ => ranges.push((pa, n as u64)),
                                        }
                                    }
                                }
                                Ok((ops, ranges, next))
                            };
                        let plan = match at {
                            Some(at) => plan_from(at, true),
                            // A general remap is checked in its first element: one push or none.
                            None => plan_from((0, 0), false).or_else(|why| match why == crate::devce::TOO_MANY && !general {
                                true => plan_from((0, 0), true),
                                false => Err(why),
                            }),
                        };
                        // A NO_WRITE remap: the first element's old bytes, to check the result.
                        let check = match (&plan, shape) {
                            (Ok((_, ranges, _)), Some(s)) if general => {
                                ranges.first().and_then(|&(pa, _)| {
                                    let mut old = vec![0u8; s.dst_elem()];
                                    mem.read(Target::Fb(pa), &mut old).then(|| {
                                        let (out, mask) =
                                            s.apply(&[], 1, c.remap_const_a, c.remap_const_b);
                                        for (i, b) in old.iter_mut().enumerate() {
                                            if mask[i] {
                                                *b = out[i];
                                            }
                                        }
                                        (pa, old)
                                    })
                                })
                            }
                            _ => None,
                        };
                        refused = plan.as_ref().err().cloned();
                        if let Some((ops, ranges, next)) =
                            plan.ok().filter(|_| !general || check.is_some())
                        {
                            crate::flight::note("ce planned", ops.len() as u64, ranges.len() as u64);
                            match e.submit(mem.fb, &ops, c.chid, ranges) {
                                Ok(seq) => {
                                    let inline = e.inline(if next.is_some() || at.is_some() { u64::MAX } else { bytes });
                                    if at.is_none() && next.is_some() {
                                        DEVCE_IN_PARTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    }
                                    drop(e);
                                    c.device_wait = Some(DeviceWait {
                                        key,
                                        seq,
                                        next,
                                        inline,
                                        engine,
                                        check,
                                    });
                                    return Ok(CeOutcome::OnDevice(crate::note!(
                                        "ce {what} of {bytes} bytes submitted to the device CE as push {seq} ({} op(s)) [host]",
                                        ops.len()
                                    )));
                                }
                                Err(why) if why.contains("busy") => {
                                    c.device_at = at.map(|(line, offset)| CeProgress { key, line, offset });
                                    return Ok(CeOutcome::OnDevice(crate::note!(
                                        "ce {what} of {bytes} bytes waits for the device CE (busy) [host]"
                                    )));
                                }
                                Err(why) => refused = Some(why),
                            }
                        }
                        // Compressed memory with a page the guest had in the BAR1 pool a moment
                        // ago: the page goes home first, then the card takes the transfer.
                        if refused.is_some() && packed {
                            let mut ranges = Vec::new();
                            for line in 0..lines {
                                let mut add = |phys: bool, how: u32, base: u64, pitch: u32, len: u64| -> Result<(), String> {
                                    let at = row_at(base, pitch, line).ok_or("overflow")?;
                                    let pieces = ce_pieces(mem, root, phys, how, at, len, fb_range)?;
                                    ranges.extend(pieces.iter().filter_map(|&(t, n)| match t {
                                        Target::Fb(pa) => Some((pa, n as u64)),
                                        _ => None,
                                    }));
                                    Ok(())
                                };
                                if reads_src {
                                    add(src_phys, c.src_phys, src, c.pitch_in, src_bytes_per_line)?;
                                }
                                add(dst_phys, c.dst_phys, dst, c.pitch_out, bytes_per_line)?;
                            }
                            if crate::bar1pool::send_home(mem.fb, &ranges) {
                                c.device_at = at.map(|(line, offset)| CeProgress { key, line, offset });
                                return Ok(CeOutcome::OnDevice(crate::note!(
                                    "ce {what} of {bytes} bytes waits for pages of the BAR1 pool to go home [host]"
                                )));
                            }
                        }
                    }
                    // The CPU goes on where the card stopped.
                    c.progress = at.map(|(line, offset)| CeProgress { key, line, offset });
                }
            }
            if (from.0 || from.1 || to.0 || to.1) && on_device.is_none() && fresh {
                CE_RAW_PACKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mut first = CE_RAW_FIRST.lock().unwrap_or_else(|e| e.into_inner());
                if first.len() < 4 {
                    first.push(format!(
                        "{what} of {lines} x {bytes_per_line} bytes, compressed at (first, last byte) source {from:?}, target {to:?}, components {:#x}: {}",
                        c.remap_components,
                        refused.as_deref().unwrap_or("not a transfer for the device CE")
                    ));
                }
            }
            c.device_at = None;
            let (mut line, mut offset) = match c.progress.take() {
                // Done on the device CE: nothing left for the CPU.
                _ if on_device.is_some() => (lines, 0),
                Some(p) if p.key == key => (p.line, p.offset),
                _ => {
                    // One chunk is resolved whole below, before its first write.
                    if bytes <= CE_VALIDATE_WHOLE && (lines > 1 || bytes > CE_ONE_CHUNK) {
                        for line in 0..lines {
                            let s_at = row_at(src, c.pitch_in, line)
                                .ok_or("CE source address overflow")?;
                            let d_at = row_at(dst, c.pitch_out, line)
                                .ok_or("CE destination address overflow")?;
                            if reads_src {
                                ce_pieces(
                                    mem,
                                    root,
                                    src_phys,
                                    c.src_phys,
                                    s_at,
                                    src_bytes_per_line,
                                    fb_range,
                                )?;
                            }
                            ce_pieces(
                                mem,
                                root,
                                dst_phys,
                                c.dst_phys,
                                d_at,
                                bytes_per_line,
                                fb_range,
                            )?;
                        }
                    }
                    (0, 0)
                }
            };
            let elem = if remap && !general {
                remap_elem(c)?
            } else {
                Vec::new()
            };
            // A fill chunk is written from one pattern buffer; a copy chunk is read into a
            // buffer first (VRAM reads through the BAR1 windows ran at 10 MB/s, run P29). A
            // general remap works in whole destination elements (a row is a whole number of
            // them, so every chunk and slice starts on one).
            let chunk = match shape {
                // Masked stores that go run by run cost about 1.7 us each (C91): 16 KiB keeps
                // such a chunk near 2 ms, inside the slice bound.
                Some(s) if general => {
                    let e = s.dst_elem() as u64;
                    ((16 << 10) / e).max(1) * e
                }
                Some(_) => CE_FILL_CHUNK as u64,
                None => CE_COPY_CHUNK as u64,
            };
            let mut data = Vec::new();
            let start = crate::watch::Watch::start();
            while line < lines {
                let s_at = row_at(src, c.pitch_in, line)
                    .and_then(|a| a.checked_add(offset))
                    .ok_or("CE source address overflow")?;
                let d_at = row_at(dst, c.pitch_out, line)
                    .and_then(|a| a.checked_add(offset))
                    .ok_or("CE destination address overflow")?;
                let n = (bytes_per_line - offset).min(chunk);
                let to = ce_pieces(mem, root, dst_phys, c.dst_phys, d_at, n, fb_range)?;
                c.wrote_sys |= to.iter().any(|(t, _)| matches!(t, Target::Sys(_)));
                if let Some(s) = shape.filter(|_| general) {
                    // Elements [first, first + count) of this row.
                    let first = offset / s.dst_elem() as u64;
                    let count = (n / s.dst_elem() as u64) as usize;
                    data.clear();
                    if s.reads_source() {
                        let s_at = row_at(src, c.pitch_in, line)
                            .and_then(|a| a.checked_add(first * s.src_elem() as u64))
                            .ok_or("CE source address overflow")?;
                        let len = (count * s.src_elem()) as u64;
                        let from = ce_pieces(mem, root, src_phys, c.src_phys, s_at, len, fb_range)?;
                        data.resize(len as usize, 0);
                        ce_read(mem, &from, &mut data)?;
                    }
                    let (out, mask) = s.apply(&data, count, c.remap_const_a, c.remap_const_b);
                    ce_write_masked(mem, &to, &out, &mask)?;
                } else if remap {
                    // The pattern continues at this offset of the row.
                    let phase = (offset % elem.len().max(1) as u64) as usize;
                    let rotated: Vec<u8> = elem[phase..]
                        .iter()
                        .chain(&elem[..phase])
                        .copied()
                        .collect();
                    ce_fill(mem, &to, &rotated)?;
                } else {
                    let from = ce_pieces(mem, root, src_phys, c.src_phys, s_at, n, fb_range)?;
                    data.resize(n as usize, 0);
                    ce_read(mem, &from, &mut data)?;
                    ce_write(mem, &to, &data)?;
                }
                offset += n;
                if offset == bytes_per_line {
                    line += 1;
                    offset = 0;
                }
                if line < lines && start.elapsed() >= budget {
                    mem.fb.flush();
                    c.progress = Some(CeProgress { key, line, offset });
                    return Ok(CeOutcome::Sliced(format!(
                        "ce {what} {} of {bytes} bytes in this slice's {} us; continued in the next slice [guest]",
                        line * bytes_per_line + offset,
                        start.elapsed().as_micros()
                    )));
                }
            }
            let dst_desc = if dst_phys {
                crate::note!(
                    "{:?}",
                    if c.dst_phys & 3 == 0 {
                        Target::Fb(dst)
                    } else {
                        Target::Sys(dst)
                    }
                )
            } else {
                crate::note!("va {dst:#x}")
            };
            parts.push(crate::note!(
                "ce {what} {bytes} bytes -> {dst_desc}{} [guest{}]",
                if general {
                    format!(" (components {:#x})", c.remap_components)
                } else {
                    String::new()
                },
                on_device.map_or(String::new(), |seq| format!(", device CE push {seq}"))
            ));
        }
        // BAR1 WC stores must be visible before a CPU/GPU waiter observes completion. A launch
        // without one (FLUSH_ENABLE 2:2 included) leaves that to whatever publishes next:
        // nvidia-uvm writes page tables an entry per launch.
        let publishes = sem != 0 || interrupt != 0 || v & (1 << 2) != 0;
        if publishes {
            mem.fb.flush();
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        }
        // A copy engine writes guest RAM through the card's L2, so no line of it stays old.
        // The CPU wrote behind the L2 here: it drops its lines before a waiter goes on.
        if std::mem::take(&mut c.wrote_sys) {
            CE_SYS_WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            mem.fb.drop_l2_guest_ram();
        }
        if sem == 1 {
            let payload = if v & (1 << 19) != 0 {
                let mut b = [0u8; 4];
                ce_read(mem, &sem_pieces, &mut b)?;
                let op = (v >> 14) & 0xF;
                if op > 7 {
                    return Err(format!("CE semaphore reduction {op} not implemented"));
                }
                // The helper argument is unsigned: SIGN_UNSIGNED=1 (clc5b5.h).
                reduce(op, v & (1 << 18) != 0, u32::from_le_bytes(b), c.sem_payload)
            } else {
                c.sem_payload
            };
            ce_publish(mem, &sem_pieces, &payload.to_le_bytes(), 4)?;
            parts.push(crate::note!(
                "ce semaphore release va {sem_va:#x} = {payload:#x} [guest]"
            ));
        } else if sem == 2 {
            let mut b = [0u8; 16];
            b[..4].copy_from_slice(&c.sem_payload.to_le_bytes());
            let now = now();
            b[8..].copy_from_slice(&now.to_le_bytes());
            ce_publish(mem, &sem_pieces, &b, 4)?;
            parts.push(crate::note!("ce semaphore release (four words) va {sem_va:#x} = {:#x} [guest] + timestamp {now} [synthesized]", c.sem_payload));
        }
        if publishes {
            mem.fb.flush();
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        }
        if interrupt == 2 {
            parts.push("non-stall interrupt queued after completion".into());
        }
        if parts.is_empty() {
            parts.push(format!("ce LAUNCH_DMA {v:#x}: nothing to do"));
        }
        Ok(CeOutcome::Done(match parts.len() {
            1 => parts.remove(0),
            _ => parts.join("; "),
        }))
    }
}

// Explicit CPU-work and allocation limits, independent of guest-supplied dimensions.
/// A copy's bound: no buffer the size of the transfer is allocated (it runs in
/// [`CE_COPY_CHUNK`] pieces and [`CE_SLICE`]s), so a copy may cover the guest's own memory
/// as a memset may.
const CE_MAX_BYTES: u64 = 4 << 30;
/// The longest one call of the software CE works on a transfer before the rest continues in
/// the next slice: the vfio-user loop answers within that (QEMU's reply timeout is 5 s) and
/// the guest's other channels run in between. 40 ms until 2026-09-29; 4 ms since, so a
/// slice under the device lock stays within a few milliseconds (execution.md §9.7).
const CE_SLICE: std::time::Duration = std::time::Duration::from_millis(4);
/// The longest a software channel's run works through its GPFIFO under the device lock
/// before it stops between two entries; the slice clock (the device's `ce-slices` thread,
/// 1 ms) continues it at the same GPGet (llm/design/vfio/execution.md §9.7). A doorbell only
/// promises that the entries run eventually; the channel's own entries, semaphores and
/// events keep their order, and other channels run in between as on the GPU. Windows C67:
/// software doorbells of the KMD's channel held the lock 516-562 ms.
pub const RUN_BUDGET: std::time::Duration = std::time::Duration::from_millis(2);
/// A copy that reads VRAM goes to the device CE from this size on (below
/// [`crate::devce::MIN_BYTES`] the rest stays on the CPU): at 10 MB/s a CPU read of 1 KiB of
/// VRAM costs about 100 us, a device CE push and its completion about as much.
const DEVCE_VRAM_READ_MIN: u64 = 1 << 10;
/// A transfer in several pushes is planned in steps of this size: at most 17 pages of 4 KiB.
const DEVCE_PART_STEP: u64 = 64 << 10;
/// Transfers that took more than one push.
pub static DEVCE_IN_PARTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// One that writes VRAM without a window (fb.rs `FbStore::window_ready`) from this size on: a
/// device CE push takes about 6 us, a window 0.2 ms.
const DEVCE_COLD_MIN: u64 = 4 << 10;
/// The longest copy a batch takes, and its bytes together ([`CeBatch`]).
const CE_BATCH_COPY: u64 = 64 << 10;
const CE_BATCH_BYTES: u64 = crate::devce::INLINE_BYTES;
/// Pushes of a batch, and the copies in them.
pub static CE_BATCHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static CE_BATCHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// A copy's chunk between two slice checks: 64 KiB take 6.5 ms at the 10 MB/s of VRAM reads
/// through the BAR1 windows (run P29), so a slice ends within about 11 ms.
const CE_COPY_CHUNK: usize = 64 << 10;
/// The most [`Registry::small_copy`] takes.
const CE_SMALL: usize = 256;
/// Every kind of transfer takes this much in its first chunk.
const CE_ONE_CHUNK: u64 = 8 << 10;
/// Transfers up to this size are validated whole before their first write.
const CE_VALIDATE_WHOLE: u64 = 16 << 20;
/// A memset's bound: at most the guest's own memory it may address (ce_pieces checks each
/// piece against the guest FB and registered RAM), written in [`CE_FILL_CHUNK`] pieces.
const CE_MAX_FILL_BYTES: u64 = 4 << 30;
const CE_FILL_CHUNK: usize = 1 << 20;
const CE_MAX_LINES: u64 = 4096;

fn ce_pieces(
    mem: &GpuMem,
    root: Target,
    physical: bool,
    mode: u32,
    address: u64,
    len: u64,
    fb_range: Option<(u64, u64)>,
) -> Result<Vec<(Target, usize)>, String> {
    address
        .checked_add(len)
        .ok_or("CE address range overflow")?;
    if len > CE_MAX_FILL_BYTES {
        return Err("CE range exceeds software budget".into());
    }
    if physical && (mode & 3 == 3 || mode & !3 != 0) {
        return Err(format!("CE physical mode/kind {mode:#x} not implemented"));
    }
    let failed = mem.fb.vram_stats().map_or(0, |s| s.failed);
    let pieces = if physical {
        // A physical range is contiguous: one piece, checked whole below.
        let t = if mode & 3 == 0 {
            Target::Fb(address)
        } else {
            Target::Sys(address)
        };
        if len == 0 {
            Vec::new()
        } else {
            vec![(t, len as usize)]
        }
    } else {
        mem.pieces(root, address, len)?
    };
    if mem.fb.vram_stats().map_or(0, |s| s.failed) != failed {
        return Err("CE page-table read failed while resolving the address".into());
    }
    for &(target, n) in &pieces {
        ce_reachable(mem, target, n as u64, fb_range)?;
    }
    Ok(pieces)
}

/// Whether the software CE may touch `n` bytes at `target`: memory of the guest's.
fn ce_reachable(mem: &GpuMem, target: Target, n: u64, fb_range: Option<(u64, u64)>) -> Result<(), String> {
    let ok = match target {
        // The device's private pages (fb.rs `FbLayout::private_ranges`: the owned-GFXP
        // slots, the device CE's and the invalidator's pages) are no VM backing.
        Target::Fb(pa) => pa.checked_add(n).is_some_and(|end| {
            end <= mem.fb.size()
                && fb_range.is_none_or(|(lo, hi)| pa >= lo && end <= hi)
                && !mem.fb.private_overlaps(pa, n)
        }),
        Target::Sys(pa) => mem.sys.covers(pa, n),
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(format!("CE range {target:?}+{n:#x} outside VM backing"))
    }
}

fn ce_read(mem: &GpuMem, pieces: &[(Target, usize)], data: &mut [u8]) -> Result<(), String> {
    let mut off = 0;
    for &(target, n) in pieces {
        let failed = mem.fb.vram_stats().map_or(0, |s| s.failed);
        if !mem.read(target, &mut data[off..off + n])
            || mem.fb.vram_stats().map_or(0, |s| s.failed) != failed
        {
            return Err(format!("CE read {target:?}+{n:#x} failed"));
        }
        off += n;
    }
    Ok(())
}

/// Posted as in [`ce_fill`]: whatever tells of the bytes flushes them first.
fn ce_write(mem: &mut GpuMem, pieces: &[(Target, usize)], data: &[u8]) -> Result<(), String> {
    let mut off = 0;
    for &(target, n) in pieces {
        let failed = mem.fb.vram_stats().map_or(0, |s| s.failed);
        if !mem.post(target, &data[off..off + n])
            || mem.fb.vram_stats().map_or(0, |s| s.failed) != failed
        {
            return Err(format!("CE write {target:?}+{n:#x} failed"));
        }
        off += n;
    }
    Ok(())
}

/// Write completion metadata before its payload: a later-page failure cannot expose
/// a completed payload while its timestamp/body is still missing.
fn ce_publish(
    mem: &mut GpuMem,
    pieces: &[(Target, usize)],
    data: &[u8],
    payload: usize,
) -> Result<(), String> {
    let Some(&(first, first_len)) = pieces.first() else {
        return Err("empty semaphore destination".into());
    };
    let pa = match first {
        Target::Fb(pa) | Target::Sys(pa) => pa,
        _ => return Err("invalid semaphore aperture".into()),
    };
    if pa & (payload as u64 - 1) != 0 || first_len < payload {
        return Err("unaligned or fragmented semaphore payload refused".into());
    }
    if data.len() > payload {
        let mut tail = Vec::new();
        if first_len > payload {
            let at = match first {
                Target::Fb(pa) => Target::Fb(pa + payload as u64),
                Target::Sys(pa) => Target::Sys(pa + payload as u64),
                _ => unreachable!(),
            };
            tail.push((at, first_len - payload));
        }
        tail.extend_from_slice(&pieces[1..]);
        ce_write(mem, &tail, &data[payload..])?;
    }
    mem.fb.flush();
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    ce_write(mem, &[(first, payload)], &data[..payload])?;
    mem.fb.flush();
    Ok(())
}

/// The error type of a method that has to wait.
#[derive(Debug)]
enum MethodError {
    Blocked(String),
    Failed(String),
}

/// Where a pushbuffer segment stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    /// At its end: the entry is done.
    End,
    /// At a host semaphore acquire not yet satisfied (resumed at that method).
    Blocked,
    /// After the `MEM_OP` TLB invalidates of a held shadow root (resumed after them,
    /// [`Registry::doorbell_holding`]), or after a fault operation ([`Registry::fault_stops`]).
    HeldAtInvalidate,
}

/// What [`Registry::doorbell_holding`] hands the software executor's `MEM_OP` TLB
/// invalidates to (the page directory each names, `None`: all); returns the trace notes.
/// Returns the notes and, when the shadows are not applied yet, what to wait for.
pub type OnInvalidates<'a> =
    dyn FnMut(&Registry, &mut GpuMem, &[Option<Target>]) -> (Vec<String>, Option<ShadowWait>) + 'a;
/// The shadow worker's jobs a stopped channel waits for.
pub type ShadowWait = std::sync::Arc<crate::invgate::Waiter>;

/// Whether host method `a` belongs to a TLB invalidate that asks for nothing else: the operands
/// `MEM_OP_A` to `C`, or a `MEM_OP_D` that invalidates and replays or cancels no fault.
fn plain_invalidate(operands: &[u32; 3], a: u32, data: u32) -> bool {
    let [x, y, z] = *operands;
    match a {
        0x28 | 0x2C | 0x30 => true,
        0x34 => matches!(data >> 27, 9 | 0xA) && crate::uvm::fault_op(x, y, z, data).is_none(),
        _ => false,
    }
}

/// The notes one pushbuffer segment leaves: a segment may hold two million methods.
const MAX_SEGMENT_NOTES: usize = 4096;

/// Rounds of invalidate, shadow apply and continue per doorbell; a channel still stopped
/// after them continues through the held-doorbell replay (its invalidates are handed over).
const MAX_INVALIDATE_ROUNDS: usize = 256;

/// The passes of [`Registry::run_released`] in one ring.
const RELEASED_PASSES: usize = 16;

/// One memset line from the remap constants: LINE_LENGTH_IN elements of
/// NUM_DST_COMPONENTS (25:24, +1) components of COMPONENT_SIZE (17:16, +1)
/// bytes, each component from CONST_A (4) or CONST_B (5) (clc5b5.h:155-206).
/// Write the element `elem` repeated over `pieces` (the destination rows of a memset),
/// in [`CE_FILL_CHUNK`] writes, the pattern continuing across pieces.
fn ce_fill(mem: &mut GpuMem, pieces: &[(Target, usize)], elem: &[u8]) -> Result<(), String> {
    let e = elem.len().max(1);
    // One chunk of whole elements plus one element of slack for the phase at a piece start;
    // never longer than the fill itself (Windows C83: every memset, 8 bytes or not, built a
    // 1 MiB pattern first, about a millisecond each).
    let total: usize = pieces.iter().map(|&(_, n)| n).sum();
    let reps = total.min(CE_FILL_CHUNK).div_ceil(e) + 1;
    let mut pattern: Vec<u8> = Vec::with_capacity(reps * e);
    pattern.extend_from_slice(&elem[..elem.len().min(e)]);
    if pattern.is_empty() {
        pattern.push(0);
    }
    while pattern.len() < reps * e {
        let n = pattern.len().min(reps * e - pattern.len());
        pattern.extend_from_within(..n);
    }
    let mut row_off = 0usize;
    for &(target, n) in pieces {
        let mut done = 0usize;
        while done < n {
            let len = (n - done).min(CE_FILL_CHUNK);
            let phase = (row_off + done) % e;
            let at = match target {
                Target::Fb(pa) => Target::Fb(pa + done as u64),
                Target::Sys(pa) => Target::Sys(pa + done as u64),
                t => t,
            };
            let failed = mem.fb.vram_stats().map_or(0, |s| s.failed);
            if !mem.post(at, &pattern[phase..phase + len])
                || mem.fb.vram_stats().map_or(0, |s| s.failed) != failed
            {
                return Err(format!("CE fill {at:?}+{len:#x} failed"));
            }
            done += len;
        }
        row_off += n;
    }
    Ok(())
}

/// `SET_REMAP_COMPONENTS_DST_*` selects (clc5b5.h:160-191): SRC_X..SRC_W are 0-3.
const REMAP_CONST_A: u8 = 4;
const REMAP_CONST_B: u8 = 5;
const REMAP_NO_WRITE: u8 = 6;

/// `SET_REMAP_COMPONENTS` (clc5b5.h:159-206): DST_X/Y/Z/W (2:0, 6:4, 10:8, 14:12) each
/// select a source component (SRC_X..SRC_W, 0-3), CONST_A (4), CONST_B (5) or NO_WRITE (6);
/// COMPONENT_SIZE (17:16), NUM_SRC_COMPONENTS (21:20) and NUM_DST_COMPONENTS (25:24) are
/// one less than the size in bytes and the counts. With the remap on, LINE_LENGTH_IN counts
/// elements: a source element is NUM_SRC_COMPONENTS components of COMPONENT_SIZE bytes, a
/// destination element NUM_DST_COMPONENTS of them. A NO_WRITE component keeps the
/// destination's bytes: they are not written at all (Heaven on Windows, C87/C88: a remap
/// with DST_Z NO_WRITE on the KMD's paging channel, until lf23 an RC and a TDR).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RemapShape {
    comp: usize,
    nsrc: usize,
    ndst: usize,
    /// The select of each destination component; the first `ndst` are used.
    sel: [u8; 4],
}

impl RemapShape {
    /// The shape of `components`; a select of a source component beyond
    /// NUM_SRC_COMPONENTS or the reserved select 7 is refused (an RC, as before).
    fn of(components: u32) -> Result<Self, String> {
        let comp = ((components >> 16) & 3) as usize + 1;
        let nsrc = ((components >> 20) & 3) as usize + 1;
        let ndst = ((components >> 24) & 3) as usize + 1;
        let mut sel = [REMAP_NO_WRITE; 4];
        for (k, s) in sel.iter_mut().enumerate().take(ndst) {
            let v = ((components >> (4 * k)) & 7) as u8;
            if v <= 3 && v as usize >= nsrc {
                return Err(format!(
                    "remap component {k} selects source component {v} of {nsrc} (components {components:#x})"
                ));
            }
            if v == 7 {
                return Err(format!(
                    "remap component {k} selects 7, reserved (components {components:#x})"
                ));
            }
            *s = v;
        }
        Ok(RemapShape {
            comp,
            nsrc,
            ndst,
            sel,
        })
    }

    fn used(&self) -> &[u8] {
        &self.sel[..self.ndst]
    }

    /// Every destination component a constant: a memset ([`remap_elem`], [`ce_fill`]).
    fn constant(&self) -> bool {
        self.used()
            .iter()
            .all(|&s| s == REMAP_CONST_A || s == REMAP_CONST_B)
    }

    fn reads_source(&self) -> bool {
        self.used().iter().any(|&s| s <= 3)
    }

    fn src_elem(&self) -> usize {
        self.comp * self.nsrc
    }

    fn dst_elem(&self) -> usize {
        self.comp * self.ndst
    }

    /// `count` destination elements from `src` (`count` source elements, empty when no
    /// component reads it) and the constants: the bytes and which of them are written.
    fn apply(&self, src: &[u8], count: usize, a: u32, b: u32) -> (Vec<u8>, Vec<bool>) {
        let (e, c) = (self.dst_elem(), self.comp);
        let (ca, cb) = (a.to_le_bytes(), b.to_le_bytes());
        let mut out = vec![0u8; count * e];
        let mut mask = vec![false; count * e];
        for i in 0..count {
            for (k, &s) in self.used().iter().enumerate() {
                let bytes = match s {
                    REMAP_CONST_A => &ca[..c],
                    REMAP_CONST_B => &cb[..c],
                    REMAP_NO_WRITE => continue,
                    s => {
                        let from = i * self.src_elem() + s as usize * c;
                        &src[from..from + c]
                    }
                };
                let at = i * e + k * c;
                out[at..at + c].copy_from_slice(bytes);
                mask[at..at + c].fill(true);
            }
        }
        (out, mask)
    }
}

/// Write the bytes of `data` that `mask` marks over `pieces`; unmarked bytes (NO_WRITE
/// components) are never touched. A VRAM piece is one write ([`FakeFb::write_guest_masked`])
/// where that is possible, else each run of marked bytes is.
fn ce_write_masked(
    mem: &mut GpuMem,
    pieces: &[(Target, usize)],
    data: &[u8],
    mask: &[bool],
) -> Result<(), String> {
    let failed = |mem: &GpuMem| mem.fb.vram_stats().map_or(0, |s| s.failed);
    let mut off = 0usize;
    for &(target, n) in pieces {
        let (data, mask) = (&data[off..off + n], &mask[off..off + n]);
        off += n;
        let before = failed(mem);
        if let Target::Fb(pa) = target {
            if mem.fb.write_guest_masked(pa, data, mask) {
                if failed(mem) != before {
                    return Err(format!("CE write {target:?}+{n:#x} failed"));
                }
                continue;
            }
        }
        for (i, j) in crate::fb::marked_runs(mask) {
            let at = match target {
                Target::Fb(pa) => Target::Fb(pa + i as u64),
                Target::Sys(pa) => Target::Sys(pa + i as u64),
                t => t,
            };
            if !mem.write(at, &data[i..j]) || failed(mem) != before {
                return Err(format!("CE write {at:?}+{:#x} failed", j - i));
            }
        }
    }
    Ok(())
}

/// One element of a constant remap (memset): the components the remap selects, each the
/// component size wide.
fn remap_elem(c: &CeState) -> Result<Vec<u8>, String> {
    let comp = ((c.remap_components >> 16) & 3) as usize + 1;
    let ncomp = ((c.remap_components >> 24) & 3) as usize + 1;
    let mut elem = Vec::with_capacity(comp * ncomp);
    for k in 0..ncomp {
        let sel = (c.remap_components >> (4 * k)) & 7;
        let v = match sel {
            4 => c.remap_const_a,
            5 => c.remap_const_b,
            s => {
                return Err(format!(
                    "remap component {k} selects {s}: not a constant remap (RemapShape::apply runs it)"
                ))
            }
        };
        elem.extend_from_slice(&v.to_le_bytes()[..comp]);
    }
    Ok(elem)
}

/// A Turing QMD as far as the refused launch needs describing. The QMD V02_02 layout is
/// not in the vendored tree; the field positions are those of NVIDIA's public
/// `clc5c0qmd.h` (open-gpu-doc) and were checked against the first launch observed
/// (E5c: the release semaphore in dwords 23-25 is the value the CE channel then waits
/// for). The raw dwords are logged as well.
fn describe_qmd(addr: (u32, u32), q: &[u32]) -> String {
    let at = ((addr.0 as u64) << 40) | ((addr.1 as u64) << 8);
    let release = ((q[24] as u64 & 0xFF) << 32) | q[23] as u64;
    let raw: Vec<String> = q.iter().map(|d| format!("{d:08x}")).collect();
    format!(
        "QMD at va {at:#x}; grid {}x{}x{}; release0 va {release:#x} payload {:#x} (enable bit {}) is NOT written; raw [{}]",
        q[12],
        q[13] & 0xFFFF,
        q[14] & 0xFFFF,
        q[25],
        q[24] >> 31,
        raw.join(" ")
    )
}

/// A compute report-semaphore reduction (`clc5c0.h:647-660`: ADD, MIN, MAX, INC, DEC,
/// AND, OR, XOR); INC and DEC wrap at the payload as in [`reduce`].
fn compute_reduce(op: u32, signed: bool, old: u32, p: u32) -> u32 {
    match op {
        0 => old.wrapping_add(p),
        1 if signed => (old as i32).min(p as i32) as u32,
        1 => old.min(p),
        2 if signed => (old as i32).max(p as i32) as u32,
        2 => old.max(p),
        3 => reduce(6, true, old, p),
        4 => reduce(7, true, old, p),
        5 => old & p,
        6 => old | p,
        _ => old ^ p,
    }
}

/// A semaphore reduction (`clc5b5.h:109-124`); INC and DEC wrap at the payload
/// as the host class documents for its REDUCTION_INC/DEC.
fn reduce(op: u32, unsigned: bool, old: u32, p: u32) -> u32 {
    match op {
        0 if unsigned => old.min(p),
        0 => (old as i32).min(p as i32) as u32,
        1 if unsigned => old.max(p),
        1 => (old as i32).max(p as i32) as u32,
        2 => old ^ p,
        3 => old & p,
        4 => old | p,
        5 => old.wrapping_add(p),
        6 => {
            if old >= p {
                0
            } else {
                old + 1
            }
        }
        7 => {
            if old == 0 || old > p {
                p
            } else {
                old - 1
            }
        }
        _ => p,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod hostile;
    mod uvm_batch;

    const TURING_CHANNEL_GPFIFO_A: u32 = 0xC46F;
    const TURING_DMA_COPY_A: u32 = 0xC5B5;
    const GP100_UVM_SW: u32 = 0xC076;

    /// The TU106 classes (chips/tu106/chip.toml), which the tests push by number.
    fn classes() -> ChannelClasses {
        let c = crate::fixture::rtx2070().chip.data().channel;
        assert_eq!(
            (c.gpfifo, c.copy, c.uvm_sw),
            (TURING_CHANNEL_GPFIFO_A, TURING_DMA_COPY_A, GP100_UVM_SW)
        );
        c
    }
    use crate::msgq::tests::queue_fixture;

    /// Guest RAM at 0x4000_0000 (1 MiB file), fake FB of 64 MiB. VA 0x1000_0000
    /// maps 16 small pages: VA page k → FB 0x100000 + k*4K for k < 8, and guest
    /// RAM 0x4000_0000 + (k-8)*4K for k >= 8.
    fn world(tag: &str) -> (FakeFb, GuestMemory, std::path::PathBuf, Target) {
        let (sys, _, _, path) = queue_fixture(tag);
        let mut fb = FakeFb::new(64 << 20);
        let (root, pd2, pd1, pd0, pt) = (0x10000u64, 0x11000, 0x12000, 0x13000, 0x14000);
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        // VA 0x1000_0000: PD1 index 0 (bits 37:29), PD0 index 0x80 (bits 28:21).
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0 + 16 * 0x80 + 8, vid(pt));
        for k in 0..16u64 {
            let pte = if k < 8 {
                (((0x100000 + k * 0x1000) >> 12) << 8) | 1
            } else {
                (((0x4000_0000 + (k - 8) * 0x1000) >> 12) << 8) | 0b101
            };
            fb.write_u64(pt + 8 * k, pte);
        }
        (fb, sys, path, Target::Fb(root))
    }

    fn inc(subch: u32, addr: u32, data: &[u32]) -> Vec<u32> {
        let mut v = vec![(1 << 29) | ((data.len() as u32) << 16) | (subch << 13) | (addr >> 2)];
        v.extend_from_slice(data);
        v
    }

    fn channel_params(chid: u32, gpfifo_va: u64, userd_pa: u64, vas: u32) -> Vec<u8> {
        let mut b = vec![0u8; <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_SIZE as usize];
        let put = |b: &mut [u8], o: usize, v: &[u8]| b[o..o + v.len()].copy_from_slice(v);
        put(
            &mut b,
            <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_gpFifoOffset,
            &gpfifo_va.to_le_bytes(),
        );
        put(
            &mut b,
            <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_gpFifoEntries,
            &32u32.to_le_bytes(),
        );
        let flags = (1u32 << 21) | ((chid / 8) << 12) | ((chid % 8) << 8);
        put(
            &mut b,
            <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_flags,
            &flags.to_le_bytes(),
        );
        put(
            &mut b,
            <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_hVASpace,
            &vas.to_le_bytes(),
        );
        put(
            &mut b,
            <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_userdMem,
            &userd_pa.to_le_bytes(),
        );
        put(
            &mut b,
            <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_userdMem + 16,
            &ADDR_FBMEM.to_le_bytes(),
        );
        put(
            &mut b,
            <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_engineType,
            &0x0Du32.to_le_bytes(),
        );
        b
    }

    fn software_fixture(
        tag: &str,
        pb: &[u32],
    ) -> (FakeFb, GuestMemory, std::path::PathBuf, Registry) {
        let (mut fb, sys, path, root) = world(tag);
        let mut reg = Registry::new(classes());
        reg.vaspaces.insert((1, 0x20), Some(root));
        let mut params = channel_params(9, 0x1000_0000, 0x20_0000, 0x20);
        let off = <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_flags;
        let flags = rd32(&params, off) | (1 << 5);
        params[off..off + 4].copy_from_slice(&flags.to_le_bytes());
        reg.record_alloc(1, 0x10, 0x40, TURING_CHANNEL_GPFIFO_A, &params)
            .unwrap();
        let bytes: Vec<u8> = pb.iter().flat_map(|w| w.to_le_bytes()).collect();
        assert!(sys.write(0x4000_0000, &bytes));
        fb.write_u64(0x100000, 0x1000_8000 | (((pb.len() as u64) << 10) << 32));
        fb.write(0x20_0000 + USERD_GP_PUT, &1u32.to_le_bytes());
        (fb, sys, path, reg)
    }

    fn physical_fill(dst: u64, elements: u32) -> Vec<u32> {
        let mut pb = inc(0, 0, &[TURING_DMA_COPY_A]);
        pb.extend(inc(0, 0x700, &[0xAABB_CCDD, 0, 0x0003_0004]));
        pb.extend(inc(0, 0x264, &[0]));
        pb.extend(inc(0, 0x408, &[(dst >> 32) as u32, dst as u32]));
        pb.extend(inc(0, 0x418, &[elements]));
        pb.extend(inc(0, 0x240, &[0, 0x1000_9004, 1]));
        // The first Windows CE-utils launch, including physical destination, pitch,
        // constant remap, flush, one-word semaphore, and DISABLE_PLC.
        pb.extend(inc(0, 0x300, &[0x0400_258e]));
        pb
    }

    /// `MEM_OP_A..D` of a targeted TLB invalidate (OPERATION 0xa) of the vidmem page
    /// directory `pdb`, or of every page directory (`None`), as nvidia-uvm pushes it.
    fn memop_invalidate(pdb: Option<u64>) -> Vec<u32> {
        let (c, d) = match pdb {
            Some(p) => ((p as u32) & 0xFFFF_F000, (0xA << 27) | ((p >> 32) as u32 & 0x7FF_FFFF)),
            None => (1, 0xA << 27),
        };
        inc(0, 0x28, &[0, 0, c, d])
    }

    /// A 64-bit legacy semaphore release of `payload` at VA `va` (the fixture maps VA
    /// 0x1000_8000.. to guest RAM 0x4000_0000..).
    fn release(va: u32, payload: u32) -> Vec<u32> {
        inc(0, 0x10, &[0, va, payload, 0x0110_0002])
    }

    /// What `on_invalidates` saw at each call: the invalidates, the two semaphores (guest
    /// RAM 0x4000_1000 and 0x4000_1010) and the channel's GPGet.
    type Seen = Vec<(Vec<Option<Target>>, Option<u32>, Option<u32>, u32)>;

    fn doorbell_seen(
        tag: &str,
        pb: &[u32],
        hold: Option<std::collections::BTreeSet<u64>>,
    ) -> (Seen, String, FakeFb, GuestMemory, Registry) {
        let (mut fb, sys, path, mut reg) = software_fixture(tag, pb);
        let mut seen: Seen = Vec::new();
        let notes = {
            let mut mem = GpuMem {
                fb: &mut fb,
                sys: &sys,
            };
            reg.doorbell_holding(
                &mut mem,
                9,
                &std::collections::BTreeSet::new(),
                hold,
                &mut |reg, mem, inv| {
                    seen.push((
                        inv.to_vec(),
                        mem.sys.read_u32(0x4000_1000),
                        mem.sys.read_u32(0x4000_1010),
                        reg.channel(9).unwrap().gp_get,
                    ));
                    (vec!["shadow applied".to_string()], None)
                },
            )
            .join("\n")
        };
        std::fs::remove_file(path).ok();
        (seen, notes, fb, sys, reg)
    }

    /// The Xid 31 of 2026-09-28 (llm/research/shadow-fault-race-2026-09-28.md): nvidia-uvm
    /// maps a CUDA allocation with PTE writes, a `MEM_OP` TLB invalidate of the VA space's
    /// root and the semaphore release it waits for, all on its software CE channel. With
    /// the root held the push stops right after the invalidate, so the release reaches the
    /// guest only after `on_invalidates` (the dispatcher's shadow apply) returned.
    #[test]
    fn a_memop_invalidate_of_a_held_root_releases_nothing_before_the_shadow_is_applied() {
        let mut pb = memop_invalidate(Some(0x1_0000));
        pb.extend(release(0x1000_9000, 1));
        let hold = Some([0x1_0000u64].into());
        let (seen, notes, fb, sys, reg) = doorbell_seen("memop-hold", &pb, hold);
        assert_eq!(seen, vec![(vec![Some(Target::Fb(0x1_0000))], Some(0), Some(0), 0)]);
        assert!(notes.contains("stopped after a TLB invalidate of a shadow root"), "{notes}");
        assert!(notes.contains("shadow applied"), "{notes}");
        // Continued after the apply: released, GPGet past the entry, nothing left stopped,
        // the invalidate handed over once.
        assert_eq!(sys.read_u32(0x4000_1000), Some(1));
        assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 1);
        assert!(reg.blocked_software_channels().is_empty());
        assert!(reg.tlb_invalidates.is_empty());
        assert!(reg.memop_hold.is_none());
    }

    /// A shadow that takes longer: the doorbell returns without the release, further
    /// doorbells run nothing, and the first run after the worker's job continues the push.
    #[test]
    fn a_channel_waits_for_a_slow_shadow_without_blocking_the_doorbell() {
        let mut pb = memop_invalidate(Some(0x1_0000));
        pb.extend(release(0x1000_9000, 1));
        let (mut fb, sys, path, mut reg) = software_fixture("memop-slow", &pb);
        let mut mem = GpuMem { fb: &mut fb, sys: &sys };
        let progress = std::sync::Arc::new(crate::invgate::Progress::default());
        progress.begin(7, 0x1_0000);
        let off = std::collections::BTreeSet::new();
        let hold = Some(std::collections::BTreeSet::from([0x1_0000u64]));
        let mut asked = 0;
        for _ in 0..3 {
            reg.doorbell_holding(&mut mem, 9, &off, hold.clone(), &mut |_, _, _| {
                asked += 1;
                let target = crate::invgate::Target::Roots(vec![(0x1_0000, 7)]);
                (Vec::new(), Some(crate::invgate::Waiter::new(progress.clone(), target)))
            });
            assert_eq!(sys.read_u32(0x4000_1000), Some(0));
            assert_eq!(reg.blocked_software_channels(), vec![9]);
            assert_eq!(progress.urgent_roots(), vec![0x1_0000]);
        }
        assert_eq!(asked, 1, "the invalidate is handed over once");
        progress.finish(7);
        reg.doorbell_holding(&mut mem, 9, &off, hold, &mut |_, _, _| unreachable!());
        assert_eq!(sys.read_u32(0x4000_1000), Some(1));
        assert!(reg.blocked_software_channels().is_empty());
        assert!(progress.urgent_roots().is_empty());
        std::fs::remove_file(path).ok();
    }

    /// Neither the replay nor a doorbell of the guest loses a channel that still waits: with
    /// it lost, the guest waits for its paging channel until it resets the adapter.
    #[test]
    fn a_channel_that_waits_for_the_shadow_stays_on_the_replay_list() {
        let mut pb = memop_invalidate(Some(0x1_0000));
        pb.extend(release(0x1000_9000, 1));
        let (mut fb, sys, path, reg) = software_fixture("memop-replay", &pb);
        let mut mem = GpuMem { fb: &mut fb, sys: &sys };
        let f = crate::fixture::rtx2070();
        let mut d = crate::ctrl::Dispatcher::new(f.chip.data(), &f.identity(4 << 30), None);
        d.channels = reg;
        let progress = std::sync::Arc::new(crate::invgate::Progress::default());
        progress.begin(7, 0x1_0000);
        let hold = Some(std::collections::BTreeSet::from([0x1_0000u64]));
        d.channels.doorbell_holding(&mut mem, 9, &Default::default(), hold, &mut |_, _, _| {
            let target = crate::invgate::Target::Roots(vec![(0x1_0000, 7)]);
            (Vec::new(), Some(crate::invgate::Waiter::new(progress.clone(), target)))
        });
        d.dstate.rc.held.insert(9);
        for _ in 0..2 {
            d.replay_held(&mut mem);
            assert!(d.dstate.rc.held.contains(&9), "after a replay");
            d.doorbell(&mut mem, 9);
            assert!(d.dstate.rc.held.contains(&9), "after a doorbell");
            assert_eq!(sys.read_u32(0x4000_1000), Some(0));
        }
        // Its first root page is another VA space's root by now, and the guest names that one.
        // The watch holds host channels for it; this one runs in software.
        let root = d.channels.vas_root((1, 0x20)).unwrap();
        let first = Target::Fb(0x5_0000);
        d.channels.pdb_watch_mut().set_root((1, 0x20), Some(first));
        d.channels.pdb_watch_mut().set_root((1, 0x20), Some(root));
        d.channels.note_guest_invalidate(Some(first));
        assert!(d.channels.root_mismatch(9).is_some());
        progress.finish(7);
        d.replay_held(&mut mem);
        assert_eq!(sys.read_u32(0x4000_1000), Some(1));
        assert!(d.dstate.rc.held.is_empty());
        std::fs::remove_file(path).ok();
    }

    /// The order before the fix, still the order without a hold: the release is in guest
    /// memory before the dispatcher sees the invalidate (the window a host channel with an
    /// untrapped USERD ran the guest's next work in).
    #[test]
    fn without_a_hold_the_release_comes_before_the_invalidate_is_handed_over() {
        let mut pb = memop_invalidate(Some(0x1_0000));
        pb.extend(release(0x1000_9000, 1));
        let (seen, notes, ..) = doorbell_seen("memop-nohold", &pb, None);
        assert_eq!(seen, vec![(vec![Some(Target::Fb(0x1_0000))], Some(1), Some(0), 1)]);
        assert!(!notes.contains("stopped after"), "{notes}");
        // Another root held: the same.
        let (seen, ..) = doorbell_seen("memop-other", &pb, Some([0x2_0000u64].into()));
        assert_eq!(seen, vec![(vec![Some(Target::Fb(0x1_0000))], Some(1), Some(0), 1)]);
    }

    /// Two invalidates in one push (the root, then every page directory): the push stops
    /// after each, every method runs once, and each release follows its invalidate's apply.
    #[test]
    fn every_held_invalidate_of_a_push_stops_it_once() {
        let mut pb = memop_invalidate(Some(0x1_0000));
        pb.extend(release(0x1000_9000, 1));
        pb.extend(memop_invalidate(None));
        pb.extend(release(0x1000_9010, 2));
        let hold = Some([0x1_0000u64].into());
        let (seen, notes, fb, sys, reg) = doorbell_seen("memop-two", &pb, hold);
        assert_eq!(
            seen,
            vec![
                (vec![Some(Target::Fb(0x1_0000))], Some(0), Some(0), 0),
                (vec![None], Some(1), Some(0), 0),
            ]
        );
        assert_eq!(notes.matches("stopped after a TLB invalidate").count(), 2, "{notes}");
        assert_eq!((sys.read_u32(0x4000_1000), sys.read_u32(0x4000_1010)), (Some(1), Some(2)));
        assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 1);
        assert!(reg.blocked_software_channels().is_empty());
    }

    /// Invalidates that follow each other directly are answered by one shadow update, before
    /// anything after them runs: a release, a membar, or the end of the push.
    #[test]
    fn held_invalidates_in_a_row_stop_a_push_once() {
        let (a, all) = (Some(Target::Fb(0x1_0000)), None);
        let row = || [memop_invalidate(Some(0x1_0000)), memop_invalidate(None), memop_invalidate(Some(0x1_0000))].concat();
        for (tag, then) in [("release", vec![]), ("membar", inc(0, 0x28, &[0, 0, 0, 5 << 27])), ("end", vec![])] {
            let mut pb = row();
            pb.extend(then);
            if tag != "end" {
                pb.extend(release(0x1000_9000, 1));
            }
            let (seen, notes, fb, sys, reg) = doorbell_seen(&format!("memop-row-{tag}"), &pb, Some([0x1_0000u64].into()));
            assert_eq!(seen, vec![(vec![a, all, a], Some(0), Some(0), 0)], "{tag}");
            assert_eq!(notes.matches("stopped after a TLB invalidate").count(), 1, "{notes}");
            assert_eq!(sys.read_u32(0x4000_1000), Some(u32::from(tag != "end")), "{tag}");
            assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 1);
            assert!(reg.blocked_software_channels().is_empty());
        }
    }

    /// A replay in the row is no plain invalidate: it runs after the shadow update.
    #[test]
    fn a_replay_after_a_held_invalidate_waits_for_the_shadow() {
        let mut pb = memop_invalidate(Some(0x1_0000));
        // MEM_OP_C REPLAY 4:2 START, no page directory named.
        pb.extend(inc(0, 0x28, &[0, 0, 1 << 2 | 1, 9 << 27]));
        let (seen, _, _, _, reg) = doorbell_seen("memop-replay", &pb, Some([0x1_0000u64].into()));
        assert_eq!(seen, vec![(vec![Some(Target::Fb(0x1_0000))], Some(0), Some(0), 0)]);
        assert_eq!(reg.fault_ops.len(), 1);
    }

    /// A physical FB-to-FB copy of `len` bytes from `src` to `dst` (CeState only).
    fn physical_copy(src: u64, dst: u64, len: u32) -> CeState {
        CeState {
            offset_in: ((src >> 32) as u32, src as u32),
            offset_out: ((dst >> 32) as u32, dst as u32),
            line_length_in: len,
            ..Default::default()
        }
    }

    /// LAUNCH_DMA of a physical-to-physical pitch copy, no semaphore, no interrupt.
    const PHYS_COPY: u32 = 0x3182;

    /// A copy into guest RAM makes the card's L2 drop its lines, once per copy and after the
    /// last byte is written; a copy into the FB does not.
    #[test]
    fn a_copy_into_guest_ram_drops_the_cards_l2_lines() {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        let (mut fb, sys, path, root) = world("ce-l2-drop");
        let drops = std::sync::Arc::new(AtomicU64::new(0));
        let seen = drops.clone();
        fb.set_l2_drop(Some(std::sync::Arc::new(move || {
            seen.fetch_add(1, Relaxed);
        })));
        let mut gm = GpuMem { fb: &mut fb, sys: &sys };
        // DST_PHYS_MODE's target 1 is coherent system memory (clc5b5.h).
        for (target, dst, want) in [(0, 0x4000, 0), (1, 0x4000_0000, 1), (1, 0x4000_0000, 2)] {
            let mut ce = physical_copy(0, dst, 0x1000);
            ce.dst_phys = target;
            let r = Registry::launch_dma(&mut ce, &mut gm, root, PHYS_COPY, &|| 1, None, CE_SLICE);
            assert!(matches!(r, Ok(CeOutcome::Done(_))), "{r:?}");
            assert_eq!(drops.load(Relaxed), want);
        }
        // In slices: only the last one, when every byte is there.
        let mut ce = physical_copy(0, 0x4000_0000, 0x1_8000);
        ce.dst_phys = 1;
        let mut slices = 0;
        while let CeOutcome::Sliced(_) =
            Registry::launch_dma(&mut ce, &mut gm, root, PHYS_COPY, &|| 1, None, std::time::Duration::ZERO).unwrap()
        {
            slices += 1;
            assert_eq!(drops.load(Relaxed), 2);
        }
        assert!(slices > 0);
        assert_eq!(drops.load(Relaxed), 3);
        std::fs::remove_file(path).ok();
    }

    /// Runs P29/P29b and the Linux scrub stalls: a 1 GiB software copy never holds the
    /// caller (the vfio-user loop) longer than the slice bound; each call ends within
    /// CE_SLICE plus one chunk, returns Sliced and continues where it stopped.
    #[test]
    fn a_1_gib_software_copy_never_holds_the_loop_longer_than_the_slice_bound() {
        let (_, sys, path, root) = world("ce-slice-1g");
        let mut fb = FakeFb::new(4 << 30);
        let mut gm = GpuMem {
            fb: &mut fb,
            sys: &sys,
        };
        let mut ce = physical_copy(0, 1 << 30, 1 << 30);
        let bound = CE_SLICE + std::time::Duration::from_millis(10);
        // The copy's own time is this thread's CPU time: the slice ends by the clock, so a
        // slice never works longer than the bound, but a thread descheduled under parallel
        // load (the test harness) may take longer by the wall clock. The wall clock is only
        // checked against a loose sanity bound.
        let cpu = || {
            let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            // SAFETY: a valid clock id and a local timespec.
            unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
            std::time::Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
        };
        let mut done = 0u64;
        for _ in 0..4 {
            let (t, c) = (std::time::Instant::now(), cpu());
            let r = Registry::launch_dma(&mut ce, &mut gm, root, PHYS_COPY, &|| 1, None, CE_SLICE);
            let (took, worked) = (t.elapsed(), cpu() - c);
            assert!(worked <= bound, "one slice worked {worked:?}");
            assert!(took <= std::time::Duration::from_secs(1), "one slice took {took:?}");
            assert!(matches!(r, Ok(CeOutcome::Sliced(_))), "{r:?}");
            let p = ce.progress.expect("a sliced copy keeps its progress");
            let now = p.line * p.key.bytes_per_line + p.offset;
            assert!(now > done && now < 1 << 30, "progress {done} -> {now}");
            done = now;
        }
        std::fs::remove_file(path).ok();
    }

    /// Endless software work: a second of it runs with the short pauses, then the clock rests as
    /// long as it works; idle time gives the credit back. Short runs between the long ones do
    /// not get more than half a core either.
    #[test]
    fn the_slice_clock_rests_when_its_credit_is_used_up() {
        use std::time::Duration;
        let short = Duration::from_micros(50);
        let run = RUN_BUDGET;
        let mut p = SlicePace::default();
        assert_eq!(p.pause(None), Duration::from_millis(1));
        for _ in 0..2 {
            // Each pass takes 2 ms and gives 50 us back: 1 s is gone after 513.
            for k in 0..512 {
                assert_eq!(p.pause(Some(run)), short, "pass {k}");
            }
            assert_eq!(p.pause(Some(run)), run);
            assert_eq!(p.pause(Some(run)), run);
            for _ in 0..1000 {
                assert_eq!(p.pause(None), Duration::from_millis(1));
            }
            assert_eq!(p.credit, RUN_CREDIT);
        }
        for cut in [1, 10, 100] {
            let (mut p, mut worked, mut rested) = (SlicePace::default(), Duration::ZERO, Duration::ZERO);
            for k in 0..20_000 {
                let took = if k % cut == 0 { run / 4 } else { run };
                worked += took;
                rested += p.pause(Some(took));
            }
            assert!(worked <= rested + RUN_CREDIT + run, "{cut}: {worked:?} of work, {rested:?} of rest");
        }
    }

    /// A sliced copy and a sliced fill end exactly as a whole one: every byte once, the fill
    /// pattern continuing across slices (3-byte elements), the progress cleared at the end.
    #[test]
    fn sliced_transfers_complete_exactly() {
        let (mut fb, sys, path, root) = world("ce-slice-exact");
        let n = 3 * CE_COPY_CHUNK as u32 + 4099;
        let src: Vec<u8> = (0..n).map(|i| (i * 7 + i / 251) as u8).collect();
        assert!(fb.write(0x100_0000, &src));
        let mut gm = GpuMem {
            fb: &mut fb,
            sys: &sys,
        };
        let zero = std::time::Duration::ZERO;
        let mut ce = physical_copy(0x100_0000, 0x200_0000, n);
        let mut slices = 0;
        loop {
            match Registry::launch_dma(&mut ce, &mut gm, root, PHYS_COPY, &|| 1, None, zero).unwrap() {
                CeOutcome::Sliced(_) | CeOutcome::OnDevice(_) => slices += 1,
                CeOutcome::Done(note) => {
                    assert!(note.contains(&format!("memcopy {n} bytes")), "{note}");
                    break;
                }
            }
        }
        assert_eq!(slices, 3, "one chunk per slice with a zero budget");
        assert!(ce.progress.is_none());
        let mut got = vec![0u8; n as usize];
        assert!(gm.fb.read(0x200_0000, &mut got));
        assert!(got == src, "the sliced copy differs");
        // A constant-remap fill of 3-byte elements (COMPONENT_SIZE 3, one component: the
        // constant A), 2.5 chunks.
        let elements = (5 * CE_FILL_CHUNK as u32 / 2) / 3 + 1;
        let mut fill = CeState {
            offset_out: (0, 0x300_0000),
            line_length_in: elements,
            remap_const_a: 0x00C3_B2A1,
            remap_components: 0x0002_0004,
            ..Default::default()
        };
        // Physical destination, constant remap, pitch.
        let v = 0x2582;
        let mut fills = 0;
        while let CeOutcome::Sliced(_) =
            Registry::launch_dma(&mut fill, &mut gm, root, v, &|| 1, None, zero).unwrap()
        {
            fills += 1;
        }
        assert_eq!(fills, 2);
        let mut b = vec![0u8; elements as usize * 3];
        assert!(gm.fb.read(0x300_0000, &mut b));
        assert!(
            b.chunks(3).all(|c| c == [0xA1, 0xB2, 0xC3]),
            "fill pattern broken"
        );
        std::fs::remove_file(path).ok();
    }

    /// Through the channel: a sliced LAUNCH_DMA holds the channel at that method (a blocked
    /// software channel, replayed by the held path); its semaphore is released and GPGet
    /// advances only when the last slice is done.
    #[test]
    fn a_sliced_launch_releases_its_semaphore_only_at_the_end() {
        let mut pb = physical_fill(0x30_0000, 3 * CE_FILL_CHUNK as u32);
        pb.extend(inc(0, 0x20, &[0]));
        let (mut fb, sys, path, mut reg) = software_fixture("ce-slice-chan", &pb);
        reg.software_fb_range = Some((0, 64 << 20));
        reg.ce_slice = std::time::Duration::ZERO;
        let mut runs = 0;
        loop {
            reg.doorbell(
                &mut GpuMem {
                    fb: &mut fb,
                    sys: &sys,
                },
                9,
            );
            runs += 1;
            if reg.blocked_software_channels().is_empty() {
                break;
            }
            assert_eq!(reg.software_channel_idle(9), Some(false), "sliced CE work is not idle");
            assert_eq!(
                sys.read_u32(0x4000_1004),
                Some(0),
                "released before the end"
            );
            assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 0);
            assert!(runs < 64, "never finished");
        }
        assert!(runs > 1, "the fill was not sliced");
        assert_eq!(reg.software_channel_idle(9), Some(true));
        assert!(ce_work_pending());
        assert_eq!(sys.read_u32(0x4000_1004), Some(1));
        assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 1);
        assert_eq!(
            fb.read_u64(0x30_0000 + 12 * CE_FILL_CHUNK as u64 - 8)
                .unwrap() as u32,
            0xAABB_CCDD
        );
        std::fs::remove_file(path).ok();
    }

    /// A device-CE double (devce.rs `Engine`): a push completes after `delay` polls, when it
    /// runs its operations on the store behind the model's back, as the host engine would;
    /// with `fail` its first poll reports a failure and the engine stays off.
    struct TestEngine {
        window: crate::devce::Window,
        delay: u32,
        fail: bool,
        polls: u32,
        ops: Vec<crate::devce::Op>,
        pushes: crate::devce::Pushes,
        submitted: usize,
        off: Option<String>,
        /// Whether a done push writes its bytes (off for the timing test's 1 GiB).
        execute: bool,
        inline: std::time::Duration,
        /// Every operation handed over.
        seen: Vec<crate::devce::Op>,
    }

    impl TestEngine {
        fn shared(
            len: u64,
            delay: u32,
            fail: bool,
        ) -> std::sync::Arc<std::sync::Mutex<TestEngine>> {
            std::sync::Arc::new(std::sync::Mutex::new(TestEngine {
                window: crate::devce::Window {
                    guest_base: 0,
                    len,
                    dva: 1 << 32,
                    packed: None,
                    ram: std::sync::Arc::new([]),
                },
                delay,
                fail,
                polls: 0,
                ops: Vec::new(),
                pushes: Default::default(),
                submitted: 0,
                off: None,
                execute: true,
                inline: std::time::Duration::ZERO,
                seen: Vec::new(),
            }))
        }
    }

    impl crate::devce::Engine for TestEngine {
        fn window(&self) -> crate::devce::Window {
            self.window.clone()
        }
        fn inline(&self, _: u64) -> std::time::Duration {
            self.inline
        }
        fn pushes(&mut self) -> &mut crate::devce::Pushes {
            &mut self.pushes
        }
        fn start(&mut self, _fb: &mut FakeFb, _seq: u32, ops: &[crate::devce::Op]) -> Result<(), String> {
            self.polls = 0;
            self.submitted += 1;
            self.seen.extend(ops);
            self.ops = ops.to_vec();
            Ok(())
        }
        fn turn_off(&mut self, why: String) {
            self.off = Some(why);
        }
        fn timeout(&self) -> std::time::Duration {
            if self.fail { std::time::Duration::ZERO } else { crate::devce::TIMEOUT }
        }
        fn finished(&mut self, fb: &mut FakeFb, _seq: u32) -> bool {
            use crate::devce::Op;
            self.polls += 1;
            if self.fail || self.polls < self.delay {
                return false;
            }
            let ops = std::mem::take(&mut self.ops);
            if !self.execute {
                return true;
            }
            let pa = |dva: u64| {
                let view = self.window.packed.filter(|p| dva >= *p).unwrap_or(self.window.dva);
                self.window.guest_base + (dva - view)
            };
            for op in ops {
                match op {
                    Op::Fill {
                        dst,
                        elements,
                        remap,
                    } => {
                        let comp = ((remap.components >> 16) & 3) as usize + 1;
                        let ncomp = ((remap.components >> 24) & 3) as usize + 1;
                        let sel = |k: usize| (remap.components >> (4 * k)) & 7;
                        let mut elem = Vec::new();
                        for k in 0..ncomp {
                            let v = if sel(k) == 5 {
                                remap.const_b
                            } else {
                                remap.const_a
                            };
                            elem.extend_from_slice(&v.to_le_bytes()[..comp]);
                        }
                        if (0..ncomp).any(|k| sel(k) == 6) {
                            // NO_WRITE: the engine stores only the other components.
                            for i in 0..elements {
                                for k in (0..ncomp).filter(|&k| sel(k) != 6) {
                                    let at = i * elem.len() as u64 + (k * comp) as u64;
                                    fb.write_behind(pa(dst) + at, &elem[k * comp..(k + 1) * comp]);
                                }
                            }
                            continue;
                        }
                        let bytes: Vec<u8> = elem
                            .iter()
                            .copied()
                            .cycle()
                            .take(elements as usize * elem.len())
                            .collect();
                        fb.write_behind(pa(dst), &bytes);
                    }
                    Op::Copy { src, dst, len, .. } => {
                        let mut b = vec![0u8; len as usize];
                        assert!(fb.read(pa(src), &mut b));
                        fb.write_behind(pa(dst), &b);
                    }
                }
            }
            true
        }
        fn off(&self) -> Option<String> {
            self.off.clone()
        }
    }

    fn fill_const(dst: u64, elements: u32, value: u32) -> Vec<u32> {
        let mut pb = physical_fill(dst, elements);
        pb[3] = value;
        pb
    }

    fn doorbell_until_done(fb: &mut FakeFb, sys: &GuestMemory, reg: &mut Registry) -> usize {
        let mut runs = 0;
        loop {
            reg.doorbell(&mut GpuMem { fb, sys }, 9);
            runs += 1;
            if reg.blocked_software_channels().is_empty() {
                return runs;
            }
            assert_eq!(
                sys.read_u32(0x4000_1004),
                Some(0),
                "released before the end"
            );
            assert!(runs < 256, "never finished");
        }
    }

    /// A large fill runs on the device CE: submitted once, waited for through the held
    /// replay, its bytes written by the engine, the semaphore released and GPGet advanced
    /// only after the engine is done.
    #[test]
    fn a_large_fill_runs_on_the_device_ce_and_completes_after_it() {
        let mut pb = physical_fill(0x30_0000, 1 << 18);
        pb.extend(inc(0, 0x20, &[0]));
        let (mut fb, sys, path, mut reg) = software_fixture("devce-fill", &pb);
        reg.software_fb_range = Some((0, 64 << 20));
        let engine = TestEngine::shared(48 << 20, 4, false);
        fb.set_device_ce(Some(engine.clone()));
        let runs = doorbell_until_done(&mut fb, &sys, &mut reg);
        assert_eq!(runs, 5, "one submit, three pending polls, the done poll");
        assert_eq!(engine.lock().unwrap().submitted, 1);
        assert_eq!(sys.read_u32(0x4000_1004), Some(1));
        assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 1);
        assert_eq!(
            fb.read_u64(0x30_0000 + (1 << 20) - 8).unwrap() as u32,
            0xAABB_CCDD
        );
        std::fs::remove_file(path).ok();
    }

    /// What the guest maps with a generic compressible kind goes through the engine's
    /// compressible view, however short it is; everything else as before.
    #[test]
    fn transfers_of_compressed_memory_use_the_compressible_view() {
        use crate::devce::Op;
        const PACKED: u64 = 2 << 32;
        // A 2 MiB page of `kind` at VA 0x20_0000, FB 0x40_0000.
        let run = |kind: u64, packed: Option<u64>, pb: &[u32]| {
            let mut pb = pb.to_vec();
            pb.extend(inc(0, 0x20, &[0]));
            let (mut fb, sys, path, mut reg) = software_fixture(&format!("devce-packed-{kind:x}-{}", packed.is_some()), &pb);
            reg.software_fb_range = Some((0, 64 << 20));
            fb.write_u64(0x13000 + 16, kind << 56 | (0x40_0000 >> 12) << 8 | 1);
            fb.write(0x40_0100, &[0x5A; 64]);
            let engine = TestEngine::shared(48 << 20, 2, false);
            engine.lock().unwrap().window.packed = packed;
            fb.set_device_ce(Some(engine.clone()));
            doorbell_until_done(&mut fb, &sys, &mut reg);
            assert_eq!(sys.read_u32(0x4000_1004), Some(1));
            std::fs::remove_file(path).ok();
            let seen = engine.lock().unwrap().seen.clone();
            (seen, fb)
        };
        // 64 bytes of a constant to a virtual address.
        let mut fill = physical_fill(0x20_0040, 16);
        *fill.last_mut().unwrap() = 0x0400_058e;
        for (kind, packed, want) in [
            (0x09, Some(PACKED), Some(PACKED + 0x40_0040)),
            (0x08, Some(PACKED), Some(PACKED + 0x40_0040)),
            (0x06, Some(PACKED), None),
            (0x0E, Some(PACKED), None),
            (0x09, None, None),
        ] {
            let (seen, fb) = run(kind, packed, &fill);
            let dst: Vec<u64> = seen.iter().map(|o| match *o { Op::Fill { dst, .. } | Op::Copy { dst, .. } => dst }).collect();
            assert_eq!(dst, Vec::from_iter(want), "kind {kind:#x}");
            assert_eq!(fb.read_u64(0x40_0040), Some(0xAABB_CCDD_AABB_CCDD));
        }
        // 64 bytes from there to an uncompressed page: each side in its own view.
        let mut copy = inc(0, 0, &[TURING_DMA_COPY_A]);
        copy.extend(inc(0, 0x400, &[0, 0x20_0100, 0, 0x1000_3000]));
        copy.extend(inc(0, 0x418, &[64]));
        copy.extend(inc(0, 0x240, &[0, 0x1000_9004, 1]));
        copy.extend(inc(0, 0x300, &[0x18e]));
        let (seen, fb) = run(0x09, Some(PACKED), &copy);
        assert_eq!(seen, [Op::Copy { src: PACKED + 0x40_0100, dst: (1 << 32) + 0x10_3000, len: 64, pipelined: false }]);
        assert_eq!(fb.read_u64(0x10_3000), Some(0x5A5A_5A5A_5A5A_5A5A));
    }

    /// A fill of compressed memory with a page in the BAR1 pool: retired, it goes home and the
    /// engine takes the fill; still mapped by the guest, the CPU does it.
    #[test]
    fn a_fill_of_compressed_memory_waits_for_a_retired_pool_page() {
        use crate::bar1pool::{poll, NoGpu};
        use crate::devce::Op;
        const PACKED: u64 = 2 << 32;
        const X: u64 = 0x40_1000;
        for retired in [true, false] {
            // 2 MiB of a constant to VA 0x20_0000, a compressible page at FB 0x40_0000.
            let mut pb = physical_fill(0x20_0000, 1 << 19);
            *pb.last_mut().unwrap() = 0x0400_058e;
            pb.extend(inc(0, 0x20, &[0]));
            let (mut fb, sys, path, mut reg) = software_fixture(&format!("devce-pool-{retired}"), &pb);
            reg.software_fb_range = Some((0, 64 << 20));
            fb.write_u64(0x13000 + 16, 0x09 << 56 | (0x40_0000 >> 12) << 8 | 1);
            let engine = TestEngine::shared(48 << 20, 2, false);
            engine.lock().unwrap().window.packed = Some(PACKED);
            fb.set_device_ce(Some(engine.clone()));
            // The guest's BAR1 tables over the area, whose page 5 maps X.
            let t = |k: u64| 0x80_0000 + k * 0x1000;
            for k in 0..3 {
                fb.write_u64(t(k), (t(k + 1) >> 12) << 8 | 2);
            }
            fb.write_u64(t(3) + 8, (t(4) >> 12) << 8 | 2);
            fb.set_bar1_pool(t(0), 40 << 20, 2 << 20, (0, 40 << 20));
            fb.write_u64(t(4) + 8 * 5, (X >> 12) << 8 | 1);
            assert!(poll(&mut fb, &mut NoGpu));
            assert_eq!(fb.remap(X), (40 << 20) + 0x5000);
            if retired {
                fb.write_u64(t(4) + 8 * 5, 0);
                assert!(poll(&mut fb, &mut NoGpu));
                for _ in 0..3 {
                    reg.doorbell(&mut GpuMem { fb: &mut fb, sys: &sys }, 9);
                    assert_eq!((reg.blocked_software_channels().len(), engine.lock().unwrap().submitted), (1, 0), "waits");
                }
                assert!(poll(&mut fb, &mut NoGpu), "the parked batch");
                assert_eq!(fb.remap(X), X);
            }
            doorbell_until_done(&mut fb, &sys, &mut reg);
            let seen = engine.lock().unwrap().seen.clone();
            match retired {
                true => assert!(matches!(seen[..], [Op::Fill { dst, .. }] if dst == PACKED + 0x40_0000), "{seen:?}"),
                false => assert!(seen.is_empty(), "{seen:?}"),
            }
            for at in [0x40_0000, X, 0x5F_FFF8] {
                assert_eq!(fb.read_u64(at), Some(0xAABB_CCDD_AABB_CCDD), "{at:#x}");
            }
            std::fs::remove_file(path).ok();
        }
    }

    /// A 4 MiB copy out of 1024 small pages that lie apart in VRAM, `lines` lines, the target
    /// physical at 32 MiB with `gap` bytes after each line. Returns the engine and the pages.
    fn scattered_copy(tag: &str, lines: u32, gap: u32) -> (FakeFb, GuestMemory, std::path::PathBuf, Registry, std::sync::Arc<std::sync::Mutex<TestEngine>>) {
        let len = (4 << 20) / lines;
        let mut pb = inc(0, 0, &[TURING_DMA_COPY_A]);
        pb.extend(inc(0, 0x264, &[0]));
        pb.extend(inc(0, 0x400, &[0, 0x40_0000, 0, 0x200_0000, len, len + gap, len, lines]));
        pb.extend(inc(0, 0x240, &[0, 0x1000_9004, 1]));
        pb.extend(inc(0, 0x300, &[0x238e]));
        pb.extend(inc(0, 0x20, &[0]));
        let (mut fb, sys, path, mut reg) = software_fixture(tag, &pb);
        reg.software_fb_range = Some((0, 64 << 20));
        for k in 0..1024u64 {
            let pa = 0x100_0000 + (k ^ 1) * 0x1000;
            fb.write_u64(0x15000 + 8 * k, (pa >> 12) << 8 | 1);
            fb.write(pa, &(0..1024u32).flat_map(|w| (k as u32 * 1024 + w).to_le_bytes()).collect::<Vec<_>>());
        }
        for t in 0..2u64 {
            fb.write_u64(0x13000 + 16 * (2 + t) + 8, (0x15 + t) << 8 | 0b010);
        }
        let engine = TestEngine::shared(48 << 20, 2, false);
        fb.set_device_ce(Some(engine.clone()));
        (fb, sys, path, reg, engine)
    }

    fn scattered_copy_arrived(fb: &FakeFb, lines: u64, gap: u64) {
        let len = (4 << 20) / lines;
        for l in 0..lines {
            let mut got = vec![0u8; len as usize];
            assert!(fb.read(0x200_0000 + l * (len + gap), &mut got));
            for (i, w) in got.chunks(4).enumerate() {
                assert_eq!(u32::from_le_bytes(w.try_into().unwrap()), (l * len / 4) as u32 + i as u32, "line {l}");
            }
        }
    }

    /// A copy with more pieces than one push takes: several pushes, one semaphore at the end.
    #[test]
    fn a_copy_of_many_pieces_takes_several_pushes_of_the_device_ce() {
        // One target run: 27 steps of 16 pages a push. A target run per line of a page: 14.
        for (lines, gap, pushes) in [(1, 0, 3), (1024, 0x1000, 5)] {
            let (mut fb, sys, path, mut reg, engine) = scattered_copy(&format!("devce-parts-{lines}"), lines, gap);
            doorbell_until_done(&mut fb, &sys, &mut reg);
            assert_eq!(engine.lock().unwrap().submitted, pushes, "{lines} lines");
            assert_eq!(engine.lock().unwrap().seen.len(), 1024, "every page once");
            assert_eq!(sys.read_u32(0x4000_1004), Some(1));
            scattered_copy_arrived(&fb, lines.into(), gap.into());
            std::fs::remove_file(path).ok();
        }
    }

    /// The engine hangs in the second push, or is off after the first: the CPU ends the copy.
    #[test]
    fn a_copy_in_parts_ends_on_the_cpu_when_the_device_ce_stops() {
        for hang in [true, false] {
            let (mut fb, sys, path, mut reg, engine) = scattered_copy(&format!("devce-parts-stop-{hang}"), 1, 0);
            let want = if hang { 2 } else { 1 };
            while engine.lock().unwrap().submitted < want {
                reg.doorbell(&mut GpuMem { fb: &mut fb, sys: &sys }, 9);
                assert_eq!(sys.read_u32(0x4000_1004), Some(0));
            }
            match hang {
                true => engine.lock().unwrap().fail = true,
                false => engine.lock().unwrap().off = Some("off".into()),
            }
            doorbell_until_done(&mut fb, &sys, &mut reg);
            assert_eq!(engine.lock().unwrap().submitted, want);
            assert_eq!(sys.read_u32(0x4000_1004), Some(1));
            scattered_copy_arrived(&fb, 1, 0);
            std::fs::remove_file(path).ok();
        }
    }

    /// Page after page in one segment, as Windows moves managed memory: one push for all, the
    /// guest's semaphore after it, a copy that reads what an earlier one wrote included. The
    /// same bytes when the card does not take the push.
    #[test]
    fn small_copies_in_a_row_are_one_push() {
        let page = |src: u64, dst: u64, launch: u32| {
            let mut pb = inc(0, 0x400, &[(src >> 32) as u32, src as u32, (dst >> 32) as u32, dst as u32]);
            pb.extend(inc(0, 0x418, &[0x1000, 1]));
            pb.extend(inc(0, 0x300, &[launch]));
            pb
        };
        for (fail, delay, how) in [(false, 1, 2), (false, 4, 2), (true, 1, 2), (false, 1, 1)] {
            let phys: u32 = 0x0400_3180 | how;
            let mut pb = inc(0, 0, &[TURING_DMA_COPY_A]);
            pb.extend(inc(0, 0x260, &[0, 0]));
            pb.extend(inc(0, 0x240, &[0, 0x1000_9004, 1]));
            for i in 0..20 {
                pb.extend(page(0x40_0000 + 0x3000 * i, 0x50_0000 + 0x1000 * i, phys));
            }
            pb.extend(page(0x50_0000, 0x60_0000, phys));
            // A fill in between ends the batch; two more copies are the next, at the segment's end.
            pb.extend(inc(0, 0x700, &[0xAABB_CCDD, 0, 0x0003_0004]));
            pb.extend(inc(0, 0x408, &[0, 0x60_1000]));
            pb.extend(inc(0, 0x418, &[2]));
            pb.extend(inc(0, 0x300, &[0x0400_2586]));
            pb.extend(inc(0, 0x300, &[1 << 3 | 4]));
            pb.extend(page(0x60_0000, 0x61_0000, phys));
            pb.extend(page(0x61_0000, 0x62_0000, phys));
            let (mut fb, sys, path, mut reg) = software_fixture(&format!("devce-batch-{fail}-{delay}"), &pb);
            reg.software_fb_range = Some((0, 64 << 20));
            for i in 0..20u64 {
                fb.write(0x40_0000 + 0x3000 * i, &[i as u8 + 1; 0x1000]);
            }
            let engine = TestEngine::shared(48 << 20, delay, fail);
            fb.set_device_ce(Some(engine.clone()));
            let mut runs = 0;
            loop {
                reg.doorbell(&mut GpuMem { fb: &mut fb, sys: &sys }, 9);
                runs += 1;
                if reg.blocked_software_channels().is_empty() {
                    break;
                }
                let done = fb.read_u64(0x50_0000 + 0x1000 * 19) == Some(0x1414_1414_1414_1414);
                assert!(sys.read_u32(0x4000_1004) == Some(0) || done, "released before the bytes");
                assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 0, "the segment is not over");
                assert!(runs < 64, "never finished");
            }
            let got = engine.lock().unwrap();
            if fail {
                assert_eq!(got.submitted, 1, "then it is off");
            } else {
                assert_eq!((got.submitted, got.seen.len()), (2, 23), "two pushes for 23 copies");
            }
            assert_eq!(sys.read_u32(0x4000_1004), Some(1));
            assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 1);
            for i in 0..20u64 {
                assert_eq!(fb.read_u64(0x50_0FF8 + 0x1000 * i), Some(u64::from_ne_bytes([i as u8 + 1; 8])));
            }
            assert_eq!(fb.read_u64(0x62_0FF8), Some(0x0101_0101_0101_0101), "each reads what the one before wrote");
            assert_eq!(fb.read_u64(0x60_1000), Some(0xAABB_CCDD_AABB_CCDD));
            std::fs::remove_file(path).ok();
        }
    }

    /// A push whose channel never looks again (freed, switched off) ends with the engine's word.
    /// Before, the engine stayed busy and every later large copy of the guest waited for good.
    #[test]
    fn a_push_nobody_asks_for_does_not_hold_the_next() {
        use crate::devce::{Engine, Op, Poll};
        let mut pb = physical_fill(0x30_0000, 1 << 18);
        pb.extend(inc(0, 0x20, &[0]));
        let (mut fb, sys, path, mut reg) = software_fixture("devce-orphan", &pb);
        reg.software_fb_range = Some((0, 64 << 20));
        let engine = TestEngine::shared(48 << 20, 3, false);
        fb.set_device_ce(Some(engine.clone()));
        let (from, to) = (1 << 32 | 0x50_0000, 1 << 32 | 0x60_0000);
        fb.write(0x50_0000, &[0x5A; 64]);
        let orphan = engine.lock().unwrap().submit(&mut fb, &[Op::Copy { src: from, dst: to, len: 64, pipelined: false }], 5, vec![(0x60_0000, 64)]).unwrap();
        doorbell_until_done(&mut fb, &sys, &mut reg);
        assert_eq!(sys.read_u32(0x4000_1004), Some(1), "the next one is done");
        assert_eq!(engine.lock().unwrap().submitted, 2);
        assert_eq!(fb.read_u64(0x60_0000), Some(0x5A5A_5A5A_5A5A_5A5A));
        // Its channel comes back after all.
        assert_eq!(engine.lock().unwrap().poll(&mut fb, orphan), Poll::Done);
        std::fs::remove_file(path).ok();
    }

    /// Only the doorbell that submits a push waits for it at once. A later look at the same push
    /// is one poll and leaves the wait to the slice clock, which holds no device lock.
    #[test]
    fn a_push_is_waited_for_under_the_lock_only_once() {
        let mut pb = physical_fill(0x30_0000, 1 << 18);
        pb.extend(inc(0, 0x20, &[0]));
        let (mut fb, sys, path, mut reg) = software_fixture("devce-inline", &pb);
        reg.software_fb_range = Some((0, 64 << 20));
        let engine = TestEngine::shared(48 << 20, u32::MAX, false);
        engine.lock().unwrap().inline = std::time::Duration::from_millis(2);
        fb.set_device_ce(Some(engine.clone()));
        let mut look = || {
            let mut gm = GpuMem { fb: &mut fb, sys: &sys };
            reg.doorbell(&mut gm, 9);
            let e = engine.lock().unwrap();
            (e.submitted, e.polls)
        };
        let (submitted, first) = look();
        assert!(submitted == 1 && first > 1, "{first}");
        assert_eq!(look(), (1, first + 1));
        assert_eq!(look(), (1, first + 2));
        std::fs::remove_file(path).ok();
    }

    /// The state dump's reading of a push: an acquire and a release by incrementing methods, an
    /// execute by an immediate one, and a method count past the push's end.
    #[test]
    fn host_semaphores_of_a_push_are_found() {
        let inc = |m: u32, n: u32| 1 << 29 | n << 16 | m >> 2;
        let words = [
            inc(0x5c, 5), 0x1000_0010, 0x12, 7, 0, 3, // acquire circular >= 7
            inc(0x5c, 4), 0x20, 0, 9, 1, 4 << 29 | 1 << 16 | 0x6c >> 2, // release by an immediate
            inc(0x5c, 9), 0x30,
        ];
        let raw: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let s = host_semaphores(&raw, false);
        let got: Vec<_> = s.iter().map(|s| (s.op(), s.va, s.payload)).collect();
        assert_eq!(got, [("acquire circular >=", 0x12_1000_0010, 7), ("release", 0x20, 0x1_0000_0009)]);
    }

    #[test]
    fn blackwell_high_semaphore_does_not_write_its_low_alias() {
        let (sys, _, _, path) = queue_fixture("gb-high-sem");
        let mut fb = FakeFb::new(64 << 20).with_mmu_format("gmmu-v3-57bit");
        let root = 0x10000u64;
        for (index, base, pa) in [(0, 0x11000, 0x4000_1000), (1, 0x16000, 0x4000_0000)] {
            // hopper/gh100/dev_mmu.h:52-128,130-188: PD4..PD0, small PT, sys PTE.
            assert!(fb.write_u64(root + index * 8, base | 2));
            for level in 0..3 {
                assert!(fb.write_u64(base + level * 0x1000, (base + (level + 1) * 0x1000) | 2));
            }
            assert!(fb.write_u64(base + 0x3008, (base + 0x4000) | 2));
            assert!(fb.write_u64(base + 0x4008, pa | 5));
        }
        let c = crate::fixture::rtx5060ti().chip.data().channel;
        let mut reg = Registry::new(c);
        reg.record_alloc(1, 0x10, 0x40, c.gpfifo, &channel_params(9, 0, 0x20_0000, 0))
            .unwrap();
        let ch = reg.channels.get_mut(&9).unwrap();
        let mut mem = GpuMem { fb: &mut fb, sys: &sys };
        let mut host = |a, v, wide| Registry::host_method(ch, &mut mem, Target::Fb(root), 0, a, v, &|| 0, false, wide);
        assert!(host(0x5c, 0x1000, true).is_ok());
        assert!(host(0x60, 0x100_0000, true).is_ok());
        assert!(host(0x64, 0x1234_5678, true).is_ok());
        assert!(host(0x6c, 1, true).is_ok());
        assert_eq!(sys.read_u32(0x4000_0000), Some(0x1234_5678));
        assert_eq!(sys.read_u32(0x4000_1000), Some(0));
        assert!(host(0x60, 0x200_0000, true).is_err(), "bit 57 is reserved");
        assert!(host(0x60, 0x100_0000, false).is_ok());
        assert!(host(0x64, 0x8765_4321, false).is_ok());
        assert!(host(0x6c, 1, false).is_ok());
        assert_eq!(sys.read_u32(0x4000_0000), Some(0x1234_5678));
        assert_eq!(sys.read_u32(0x4000_1000), Some(0x8765_4321));
        let mut ce = |a, v, wide| Registry::ce_method(ch, &mut mem, Target::Fb(root), a, v, &|| 0, wide);
        for a in [0x240, 0x400, 0x408] {
            assert!(ce(a, 0x100_0000, true).is_ok());
        }
        assert_eq!((ch.ce.sem_upper, ch.ce.offset_in.0, ch.ce.offset_out.0), (0x100_0000, 0x100_0000, 0x100_0000));
        let mut ce = |a, v, wide| Registry::ce_method(ch, &mut mem, Target::Fb(root), a, v, &|| 0, wide);
        assert!(ce(0x240, 0x200_0000, true).is_err());
        for a in [0x240, 0x400, 0x408] {
            assert!(ce(a, 0x100_0000, false).is_ok());
        }
        assert_eq!((ch.ce.sem_upper, ch.ce.offset_in.0, ch.ce.offset_out.0), (0, 0, 0));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn blackwell_same_vector_on_two_runlists_keeps_both_channels() {
        let chip = crate::fixture::rtx5060ti().chip.data();
        let mut reg = Registry::new(chip.channel).with_runlists(&chip.device_info.engines);
        for (engine, object) in [(0x0d, 0x41), (0x10, 0x42)] {
            let mut params = channel_params(9, 0x1200_0000, 0x20_0000, 0);
            let off = <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_engineType;
            params[off..off + 4].copy_from_slice(&u32::to_le_bytes(engine));
            assert!(reg.record_alloc(1, 0x10, object, chip.channel.gpfifo, &params).is_some());
        }
        assert_eq!(reg.channel_for_token(0x4001_0009).map(|c| c.h_object), Some(0x41));
        assert_eq!(reg.channel_for_token(0x4002_0009).map(|c| c.h_object), Some(0x42));
        reg.record_free(1, 0x41);
        assert!(reg.channel_for_token(0x4001_0009).is_none());
        assert_eq!(reg.channel_for_token(0x4002_0009).map(|c| c.h_object), Some(0x42));
    }

    /// The device's private pages (its own copy engine's page tables and rings) are no
    /// memory for a guest pushbuffer: neither the compute class's inline copy, nor its
    /// report semaphore, nor a host semaphore release reaches them through a guest PTE.
    #[test]
    fn software_methods_do_not_reach_the_private_pages() {
        // VA 0x1000_1000 and 0x1000_2000 map FB 0x10_1000 (private) and 0x10_2000 (guest).
        for (private, va) in [(true, 0x1000_1000u32), (false, 0x1000_2000)] {
            let inline = {
                let mut pb = inc(1, 0x0, &[0xC5C0]);
                pb.extend(inc(1, 0x180, &[8, 1, 0, va, 8]));
                pb.extend(inc(1, 0x1B0, &[1]));
                pb.push((3 << 29) | (2 << 16) | (1 << 13) | (0x1B4 >> 2));
                pb.extend([0xDEAD_BEEF, 0x0123_4567]);
                pb
            };
            let report = {
                let mut pb = inc(1, 0x0, &[0xC5C0]);
                pb.extend(inc(1, 0x1B00, &[0, va, 5, 1 << 28]));
                pb
            };
            for (what, pb) in [("inline", inline), ("report", report), ("release", release(va, 5))] {
                let (mut fb, sys, path, mut reg) = software_fixture("private-pages", &pb);
                let pa = 0x10_0000 + u64::from(va & 0xF000);
                fb.write(pa, &[0x5A; 64]);
                fb.set_private(vec![(0x10_1000, 0x10_2000)]);
                let log = reg.doorbell(&mut GpuMem { fb: &mut fb, sys: &sys }, 9).join("\n");
                let mut got = [0u8; 64];
                assert!(fb.read(pa, &mut got));
                assert_eq!(got == [0x5A; 64], private, "{what} at {va:#x}: {log}");
                std::fs::remove_file(path).ok();
            }
        }
    }

    /// The short way for a few bytes stores what the general one does, and refuses what it does.
    #[test]
    fn a_small_copy_stores_its_bytes_and_no_others() {
        let push = |len: u32| {
            let mut pb = inc(0, 0, &[TURING_DMA_COPY_A]);
            pb.extend(inc(0, 0x264, &[0]));
            pb.extend(inc(0, 0x400, &[0, 0x1000_9200, 0, 0x30_0010]));
            pb.extend(inc(0, 0x418, &[len]));
            pb.extend(inc(0, 0x300, &[0x182 | 1 << 13]));
            pb
        };
        let data: Vec<u8> = (0..300u32).map(|i| i as u8 | 1).collect();
        for (len, private) in [(1usize, false), (8, false), (255, false), (256, false), (257, false), (8, true), (257, true)] {
            let (mut fb, sys, path, mut reg) = software_fixture("ce-small", &push(len as u32));
            reg.software_fb_range = Some((0, 64 << 20));
            assert!(sys.write(0x4000_1200, &data));
            fb.write(0x30_0000, &[0xEE; 0x200]);
            if private {
                fb.set_private(vec![(0x30_0000, 0x30_1000)]);
            }
            let log = reg.doorbell(&mut GpuMem { fb: &mut fb, sys: &sys }, 9).join("\n");
            let mut got = [0u8; 0x200];
            assert!(fb.read(0x30_0000, &mut got));
            let end = 0x10 + if private { 0 } else { len };
            assert_eq!(got[0x10..end], data[..end - 0x10], "{len}: {log}");
            assert!(got[..0x10].iter().chain(&got[end..]).all(|b| *b == 0xEE), "{len}: {log}");
            assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, u32::from(!private), "{log}");
            std::fs::remove_file(path).ok();
        }
    }

    /// A large remap with NO_WRITE components and no source (Windows C91: 210 of them,
    /// 36.8 s of CPU slices at about 9 MB/s) runs on the device CE with the guest's
    /// components; the engine leaves the NO_WRITE bytes alone.
    #[test]
    fn a_large_no_write_remap_runs_on_the_device_ce() {
        let elements = 1u32 << 13;
        let mut pb = physical_fill(0x30_0000, elements);
        // X CONST_A, Y CONST_B, Z/W NO_WRITE; COMPONENT_SIZE FOUR, NUM_DST_COMPONENTS FOUR.
        pb[3..6].copy_from_slice(&[0x1122_3344, 0x5566_7788, 0x0303_6654]);
        pb.extend(inc(0, 0x20, &[0]));
        let (mut fb, sys, path, mut reg) = software_fixture("devce-nowrite", &pb);
        reg.software_fb_range = Some((0, 64 << 20));
        let len = elements as usize * 16;
        assert!(fb.write(0x30_0000, &vec![0xEE; len]));
        let engine = TestEngine::shared(48 << 20, 2, false);
        fb.set_device_ce(Some(engine.clone()));
        doorbell_until_done(&mut fb, &sys, &mut reg);
        assert_eq!(engine.lock().unwrap().submitted, 1, "one device-CE push");
        assert_eq!(sys.read_u32(0x4000_1004), Some(1));
        let mut got = vec![0u8; len];
        assert!(fb.read(0x30_0000, &mut got));
        for (i, e) in got.chunks(16).enumerate() {
            let want = [0x44, 0x33, 0x22, 0x11, 0x88, 0x77, 0x66, 0x55];
            assert_eq!(&e[..8], &want, "element {i}");
            assert_eq!(&e[8..], &[0xEE; 8], "NO_WRITE bytes of element {i}");
        }
        std::fs::remove_file(path).ok();
    }

    /// Condition 3 of the review: a page-table page inside a large device-CE fill. The
    /// cached walk of that table sees the fill (its leaves are gone), as it would after a
    /// CPU write.
    #[test]
    fn a_device_ce_fill_over_a_page_table_drops_the_cached_walk() {
        let mut pb = fill_const(0x80_0000, 1 << 16, 0);
        pb.extend(inc(0, 0x20, &[0]));
        let (mut fb, sys, path, mut reg) = software_fixture("devce-walk", &pb);
        reg.software_fb_range = Some((0, 64 << 20));
        // A second tree at 0x80_0000 whose PT page 0x80_4000 maps 8 VRAM pages.
        let (root, pd2, pd1, pd0, pt) = (0x80_0000u64, 0x80_1000, 0x80_2000, 0x80_3000, 0x80_4000);
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0 + 16 * 0x80 + 8, vid(pt));
        for k in 0..8u64 {
            fb.write_u64(pt + 8 * k, (((0x100000 + k * 0x1000) >> 12) << 8) | 1);
        }
        fb.walk_update(None, Target::Fb(root), 1 << 16);
        let leaves = |fb: &FakeFb| fb.with_walk(Target::Fb(root), |c| c.leaf_count()).unwrap();
        assert_eq!(leaves(&fb), 8);
        fb.set_device_ce(Some(TestEngine::shared(48 << 20, 2, false)));
        doorbell_until_done(&mut fb, &sys, &mut reg);
        assert_eq!(fb.read_u64(pt).unwrap(), 0, "the engine cleared the table");
        fb.walk_update(None, Target::Fb(root), 1 << 16);
        assert_eq!(leaves(&fb), 0, "the cached walk re-read the cleared table");
        std::fs::remove_file(path).ok();
    }

    /// Condition 5: a device CE that fails leaves the transfer to the CPU, with one note,
    /// and no RC of the guest channel; the engine stays off for later transfers.
    #[test]
    fn a_failed_device_ce_falls_back_to_the_cpu_without_an_rc() {
        let mut pb = physical_fill(0x30_0000, 1 << 18);
        pb.extend(inc(0, 0x20, &[0]));
        let (mut fb, sys, path, mut reg) = software_fixture("devce-fail", &pb);
        reg.software_fb_range = Some((0, 64 << 20));
        let engine = TestEngine::shared(48 << 20, 1, true);
        fb.set_device_ce(Some(engine.clone()));
        doorbell_until_done(&mut fb, &sys, &mut reg);
        assert_eq!(sys.read_u32(0x4000_1004), Some(1));
        assert_eq!(
            fb.read_u64(0x30_0000 + (1 << 20) - 8).unwrap() as u32,
            0xAABB_CCDD
        );
        let events = reg.take_software_events();
        assert!(
            events.iter().all(|e| e.failure.is_none()),
            "no RC for a device-internal failure"
        );
        assert!(engine.lock().unwrap().off.is_some());
        std::fs::remove_file(path).ok();
    }

    /// Condition 2: with the device CE, no call of the software CE holds the loop longer
    /// than the slice bound, even for a 1 GiB fill the engine takes long to finish.
    #[test]
    fn a_device_ce_transfer_never_holds_the_loop_longer_than_the_slice_bound() {
        let (_, sys, path, root) = world("devce-bound");
        let mut fb = FakeFb::new(2 << 30);
        let engine = TestEngine::shared(2 << 30, 20, false);
        engine.lock().unwrap().execute = false;
        fb.set_device_ce(Some(engine.clone()));
        let mut gm = GpuMem {
            fb: &mut fb,
            sys: &sys,
        };
        let mut ce = CeState {
            offset_out: (0, 0x1000_0000),
            line_length_in: 1 << 28,
            remap_const_a: 0x1234_5678,
            remap_components: 0x0003_0004,
            ..Default::default()
        };
        let bound = CE_SLICE + std::time::Duration::from_millis(10);
        let mut calls = 0;
        loop {
            let t = std::time::Instant::now();
            let r =
                Registry::launch_dma(&mut ce, &mut gm, root, 0x2582, &|| 1, None, CE_SLICE).unwrap();
            assert!(t.elapsed() <= bound, "a call took {:?}", t.elapsed());
            calls += 1;
            if let CeOutcome::Done(note) = r {
                assert!(note.contains("device CE push 1"), "{note}");
                break;
            }
            assert!(calls < 64);
        }
        assert_eq!(calls, 21);
        assert_eq!(engine.lock().unwrap().submitted, 1);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn physical_ce_then_legacy_release_and_nonstall_complete_in_order() {
        let mut pb = physical_fill(0x30_0000, 1);
        pb.extend(inc(0, 0x10, &[0, 0x1000_9000, 1, 0x0110_0002]));
        pb.extend(inc(0, 0x20, &[0]));
        let (mut fb, sys, path, mut reg) = software_fixture("ce-legacy-complete", &pb);
        reg.software_fb_range = Some((0, 64 << 20));
        assert!(reg.channel(9).unwrap().privileged());
        let notes = reg
            .doorbell(
                &mut GpuMem {
                    fb: &mut fb,
                    sys: &sys,
                },
                9,
            )
            .join("\n");
        assert!(!notes.contains("not modelled"), "{notes}");
        assert_eq!(fb.read_u64(0x30_0000).unwrap() as u32, 0xAABB_CCDD);
        assert_eq!(sys.read_u32(0x4000_1004), Some(1));
        assert_eq!(sys.read_u32(0x4000_1000), Some(1));
        assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 1);
        let events = reg.take_software_events();
        assert_eq!(events.len(), 1);
        assert!(events[0].nonstall && events[0].failure.is_none());
        std::fs::remove_file(path).ok();
    }

    /// A software CE fill into the device's private pages (an owned-GFXP slot of the VM's
    /// slice, inside the software FB range) is refused as outside VM backing, like any other
    /// range the guest does not own; nothing is written there.
    #[test]
    fn a_software_ce_fill_into_a_gfxp_slot_is_refused() {
        let mut pb = physical_fill(0x30_0000, 1);
        pb.extend(inc(0, 0x10, &[0, 0x1000_9000, 99, 0x0110_0002]));
        pb.extend(inc(0, 0x20, &[0]));
        let (mut fb, sys, path, mut reg) = software_fixture("ce-gfxp-slot", &pb);
        reg.software_fb_range = Some((0, 0x100_0000));
        fb.set_private(vec![(0x30_0000, 0x40_0000)]);
        fb.write_u64(0x30_0000, 0x5a5a);
        reg.doorbell(
            &mut GpuMem {
                fb: &mut fb,
                sys: &sys,
            },
            9,
        );
        let events = reg.take_software_events();
        assert_eq!(events.len(), 1);
        assert!(events[0]
            .failure
            .as_ref()
            .unwrap()
            .contains("outside VM backing"));
        assert_eq!(fb.read_u64(0x30_0000), Some(0x5a5a));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn failed_physical_ce_never_releases_semaphore_or_advances_gpget() {
        let mut pb = physical_fill(0x30_0000, 1);
        pb.extend(inc(0, 0x10, &[0, 0x1000_9000, 99, 0x0110_0002]));
        pb.extend(inc(0, 0x20, &[0]));
        let (mut fb, sys, path, mut reg) = software_fixture("ce-failed-range", &pb);
        // Tables/USERD are valid, but the destination is outside the VM reservation.
        reg.software_fb_range = Some((0, 0x28_0000));
        reg.doorbell(
            &mut GpuMem {
                fb: &mut fb,
                sys: &sys,
            },
            9,
        );
        assert_eq!(sys.read_u32(0x4000_1004), Some(0));
        assert_eq!(sys.read_u32(0x4000_1000), Some(0));
        assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 0);
        let events = reg.take_software_events();
        assert_eq!(events.len(), 1);
        assert!(events[0]
            .failure
            .as_ref()
            .unwrap()
            .contains("outside VM backing"));
        assert!(!events[0].nonstall);
        reg.doorbell(
            &mut GpuMem {
                fb: &mut fb,
                sys: &sys,
            },
            9,
        );
        assert!(
            reg.take_software_events().is_empty(),
            "terminal failure must not repeat writes/events"
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn ce_refuses_overflow_budget_and_unknown_physical_kind_before_completion() {
        let (mut fb, sys, path, root) = world("ce-bounds");
        let mut gm = GpuMem {
            fb: &mut fb,
            sys: &sys,
        };
        let mut ce = CeState {
            offset_out: (u32::MAX, u32::MAX),
            line_length_in: 1,
            remap_components: 0x0003_0004,
            sem_lower: 0x1000_9000,
            sem_payload: 7,
            ..Default::default()
        };
        assert!(
            Registry::launch_dma(&mut ce, &mut gm, root, 0x0400_258e, &|| 1, None, CE_SLICE)
                .unwrap_err()
                .contains("overflow")
        );
        ce.offset_out = (0, 0x30_0000);
        ce.line_length_in = u32::MAX;
        assert!(
            Registry::launch_dma(&mut ce, &mut gm, root, 0x0400_258e, &|| 1, None, CE_SLICE)
                .unwrap_err()
                .contains("budget")
        );
        // Zero rows must not hide an oversized per-row staging allocation.
        ce.line_count = 0;
        assert!(
            Registry::launch_dma(&mut ce, &mut gm, root, 0x0400_278e, &|| 1, None, CE_SLICE)
                .unwrap_err()
                .contains("budget")
        );
        ce.line_length_in = 1;
        ce.dst_phys = 3;
        assert!(
            Registry::launch_dma(&mut ce, &mut gm, root, 0x0400_258e, &|| 1, None, CE_SLICE)
                .unwrap_err()
                .contains("mode/kind")
        );
        assert_eq!(sys.read_u32(0x4000_1000), Some(0));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn legacy_acquire_blocks_and_resumes_without_repeating_earlier_work() {
        let pb = inc(0, 0x10, &[0, 0x1000_9000, 7, 1]);
        let (mut fb, sys, path, mut reg) = software_fixture("ce-acquire-resume", &pb);
        reg.doorbell(
            &mut GpuMem {
                fb: &mut fb,
                sys: &sys,
            },
            9,
        );
        assert_eq!(reg.blocked_software_channels(), vec![9]);
        assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 0);
        assert!(sys.write(0x4000_1000, &7u32.to_le_bytes()));
        reg.doorbell(
            &mut GpuMem {
                fb: &mut fb,
                sys: &sys,
            },
            9,
        );
        assert!(reg.blocked_software_channels().is_empty());
        assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 1);
        std::fs::remove_file(path).ok();
    }

    /// A blocked acquire is kept on the channel (`AcquireWait`) and re-read without a
    /// doorbell: not ready while the semaphore lags, ready once the release lands, and the
    /// wait is gone after the channel's next run (C79: the Windows KMD's channel waited for
    /// the next unrelated doorbell, up to 401 ms).
    #[test]
    fn a_blocked_acquire_is_rechecked_without_a_doorbell() {
        let pb = inc(0, 0x10, &[0, 0x1000_9000, 7, 4]);
        let (mut fb, sys, path, mut reg) = software_fixture("ce-acquire-recheck", &pb);
        reg.doorbell(&mut GpuMem { fb: &mut fb, sys: &sys }, 9);
        assert_eq!(reg.blocked_software_channels(), vec![9]);
        assert_eq!(reg.software_channel_idle(9), Some(false));
        assert_eq!(
            reg.channel(9).and_then(|c| c.acquire_wait).map(|w| (w.va, w.payload, w.op)),
            Some((0x1000_9000, 7, AcquireOp::Geq))
        );
        assert!(acquire_waits_pending());
        assert!(reg.ready_acquires(&GpuMem { fb: &mut fb, sys: &sys }).is_empty());
        assert!(acquire_waits_pending(), "still waiting: the flag stays for the next tick");
        assert!(sys.write(0x4000_1000, &9u32.to_le_bytes()));
        assert_eq!(reg.ready_acquires(&GpuMem { fb: &mut fb, sys: &sys }), vec![9]);
        reg.doorbell(&mut GpuMem { fb: &mut fb, sys: &sys }, 9);
        assert!(reg.blocked_software_channels().is_empty());
        assert_eq!(reg.channel(9).and_then(|c| c.acquire_wait), None);
        assert_eq!(reg.software_channel_idle(9), Some(true));
        assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 1);
        std::fs::remove_file(path).ok();
    }

    /// KNOWN BUG #1 (Windows step 23): a deferred NV2080_CTRL_CMD_FIFO_UPDATE_CHANNEL_INFO
    /// on a channel the device executes. The ring switches after the entry that carries the
    /// 0x5080 method with its API handle; nothing of the old ring runs again, and the new
    /// ring's first entry runs from the new USERD's GPGet.
    #[test]
    fn a_software_channel_moves_to_its_new_ring_at_the_deferred_method() {
        let mut pb = inc(5, 0, &[0x5080]);
        pb.extend(inc(5, 0x200, &[0x4000_007e]));
        let (mut fb, sys, path, mut reg) = software_fixture("ring-switch", &pb);
        reg.record_alloc(1, 0x40, 0x77, 0x5080, &[]).unwrap();
        // The new ring: 16 entries at VA 0x1000_1000 (FB 0x101000), USERD at FB 0x20_1000,
        // one entry published: a semaphore release of 0x55 (pushbuffer at VA 0x1000_8100).
        let release = inc(0, 0x10, &[0, 0x1000_9000, 0x55, 0x0110_0002]);
        let bytes: Vec<u8> = release.iter().flat_map(|w| w.to_le_bytes()).collect();
        assert!(sys.write(0x4000_0100, &bytes));
        fb.write_u64(0x101000, 0x1000_8100 | (((release.len() as u64) << 10) << 32));
        fb.write(0x20_1000 + USERD_GP_GET, &0u32.to_le_bytes());
        fb.write(0x20_1000 + USERD_GP_PUT, &1u32.to_le_bytes());
        let generation = reg.channel(9).unwrap().generation;
        let switch = RingSwitch {
            api: 0x4000_007e,
            target: 9,
            target_generation: generation,
            userd: Target::Fb(0x20_1000),
            gpfifo_va: 0x1000_1000,
            entries: 16,
        };
        reg.add_ring_switch(9, switch).unwrap();
        assert!(reg.add_ring_switch(9, switch).is_err(), "one registration per handle");

        let first = reg.doorbell(&mut GpuMem { fb: &mut fb, sys: &sys }, 9);
        assert!(first.iter().any(|n| n.contains("moves to its new ring after this entry")), "{first:?}");
        assert!(first.iter().any(|n| n.contains("ring switched at gp 1 of 32 entries")), "{first:?}");
        assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 1, "the old ring's entry done");
        let ch = reg.channel(9).unwrap();
        assert_eq!((ch.userd, ch.gpfifo_va, ch.gpfifo_entries), (Some(Target::Fb(0x20_1000)), 0x1000_1000, 16));
        assert_eq!(sys.read_u32(0x4000_1000), Some(0), "the new ring has not run yet");

        let second = reg.doorbell(&mut GpuMem { fb: &mut fb, sys: &sys }, 9);
        assert_eq!(sys.read_u32(0x4000_1000), Some(0x55), "{second:?}");
        assert_eq!(fb.read_u64(0x20_1000 + USERD_GP_GET).unwrap() as u32, 1);
        assert!(!reg.remove_ring_switch(9, 0x4000_007e), "consumed at its method");
        std::fs::remove_file(path).ok();
    }

    /// A REMOVE_API of a registered ring migration drops it: its method no longer switches.
    #[test]
    fn a_removed_ring_migration_does_not_switch() {
        let mut pb = inc(5, 0, &[0x5080]);
        pb.extend(inc(5, 0x200, &[0x4000_007e]));
        let (mut fb, sys, path, mut reg) = software_fixture("ring-switch-removed", &pb);
        reg.record_alloc(1, 0x40, 0x77, 0x5080, &[]).unwrap();
        let generation = reg.channel(9).unwrap().generation;
        reg.add_ring_switch(
            9,
            RingSwitch {
                api: 0x4000_007e,
                target: 9,
                target_generation: generation,
                userd: Target::Fb(0x20_1000),
                gpfifo_va: 0x1000_1000,
                entries: 16,
            },
        )
        .unwrap();
        assert!(reg.remove_ring_switch(9, 0x4000_007e));
        let notes = reg.doorbell(&mut GpuMem { fb: &mut fb, sys: &sys }, 9);
        assert!(!notes.iter().any(|n| n.contains("ring switched")), "{notes:?}");
        assert_eq!(reg.channel(9).unwrap().gpfifo_entries, 32);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn deferred_management_yields_then_resumes_exactly_once() {
        let mut pb = inc(5, 0, &[0x5080]);
        pb.extend(inc(5, 0x200, &[0x4000_0003]));
        pb.extend(inc(0, 0x10, &[0, 0x1000_9000, 9, 0x0110_0002]));
        let (mut fb, sys, path, mut reg) = software_fixture("deferred-management", &pb);
        reg.record_alloc(1, 0x40, 0x77, 0x5080, &[]).unwrap();
        reg.enable_deferred_management(9).unwrap();

        let first = reg.doorbell(
            &mut GpuMem {
                fb: &mut fb,
                sys: &sys,
            },
            9,
        );
        assert!(first.iter().any(|n| n.contains("deferred object 0x77")));
        assert_eq!(reg.pending_deferred(), vec![(9, 0x77, 0x4000_0003)]);
        assert_eq!(sys.read_u32(0x4000_1000), Some(0));
        assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 0);

        reg.complete_deferred(9, 0x4000_0003, Ok(())).unwrap();
        assert!(reg.pending_deferred().is_empty());
        assert!(reg.complete_deferred(9, 0x4000_0003, Ok(())).is_err());
        let second = reg.doorbell(
            &mut GpuMem {
                fb: &mut fb,
                sys: &sys,
            },
            9,
        );
        assert!(second.iter().any(|n| n.contains("completed object 0x77")));
        assert_eq!(sys.read_u32(0x4000_1000), Some(9));
        assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 1);
        assert!(reg.pending_deferred().is_empty());
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn management_takeover_recovers_only_bounded_set_object_prefix() {
        let mut pb = inc(5, 0, &[0x5080]);
        pb.extend(inc(5, 8, &[0]));
        let (mut fb, sys, path, mut reg) = software_fixture("management-takeover", &pb);
        reg.record_alloc(1, 0x40, 0x77, 0x5080, &[]).unwrap();
        reg.channel_mut(9).unwrap().mirrored = true;
        let plan = reg
            .preview_deferred_takeover(
                &GpuMem {
                    fb: &mut fb,
                    sys: &sys,
                },
                9,
                1,
            )
            .unwrap();
        assert_eq!(reg.channel(9).unwrap().objects[5], 0);
        assert!(reg.channel(9).unwrap().mirrored);
        assert_eq!(reg.channel(9).unwrap().gp_get, 0);
        reg.apply_deferred_takeover(plan).unwrap();
        assert_eq!(reg.channel(9).unwrap().objects[5], 0x5080);
        assert!(!reg.channel(9).unwrap().mirrored);
        assert_eq!(reg.channel(9).unwrap().gp_get, 1);
        assert!(reg
            .preview_deferred_takeover(
                &GpuMem {
                    fb: &mut fb,
                    sys: &sys,
                },
                9,
                33,
            )
            .is_err());
        std::fs::remove_file(path).ok();

        let pb = inc(0, 0x10, &[1]);
        let (mut fb, sys, path, mut reg) = software_fixture("management-bad-prefix", &pb);
        reg.record_alloc(1, 0x40, 0x77, 0x5080, &[]).unwrap();
        reg.channel_mut(9).unwrap().mirrored = true;
        let error = reg
            .preview_deferred_takeover(
                &GpuMem {
                    fb: &mut fb,
                    sys: &sys,
                },
                9,
                1,
            )
            .unwrap_err();
        assert!(error.contains("not SET_OBJECT/NOP"), "{error}");
        assert!(error.contains("entry 0/1"), "{error}");
        assert!(error.contains("bound class 0x0"), "{error}");
        assert!(error.contains("method 0x10, data 0x1"), "{error}");
        assert!(error.contains("entry 2 dwords, raw[0..2]"), "{error}");
        assert!(reg.channel(9).unwrap().mirrored);
        assert_eq!(reg.channel(9).unwrap().gp_get, 0);
        std::fs::remove_file(path).ok();

        let pb = inc(5, 0, &[0x5080]);
        let (mut fb, sys, path, mut reg) = software_fixture("management-stale-plan", &pb);
        reg.record_alloc(1, 0x40, 0x77, 0x5080, &[]).unwrap();
        reg.channel_mut(9).unwrap().mirrored = true;
        let plan = reg
            .preview_deferred_takeover(
                &GpuMem {
                    fb: &mut fb,
                    sys: &sys,
                },
                9,
                1,
            )
            .unwrap();
        reg.record_free(1, 0x40);
        reg.record_alloc(
            1,
            0x10,
            0x40,
            TURING_CHANNEL_GPFIFO_A,
            &channel_params(9, 0x1000_0000, 0x20_0000, 0x20),
        );
        reg.channel_mut(9).unwrap().mirrored = true;
        assert!(reg.apply_deferred_takeover(plan).is_err());
        assert_eq!(reg.channel(9).unwrap().objects[5], 0);
        assert_eq!(reg.channel(9).unwrap().gp_get, 0);
        std::fs::remove_file(path).ok();

        let pb = inc(5, 0, &[1]);
        let (mut fb, sys, path, mut reg) = software_fixture("management-unknown-history", &pb);
        reg.record_alloc(1, 0x40, 0x77, 0x5080, &[]).unwrap();
        reg.record_alloc(1, 0x40, 0x78, 0xdead, &[]).unwrap();
        reg.record_free(1, 0x78);
        reg.channel_mut(9).unwrap().mirrored = true;
        let before = reg.channel(9).unwrap().objects;
        let error = reg
            .preview_deferred_takeover(
                &GpuMem {
                    fb: &mut fb,
                    sys: &sys,
                },
                9,
                1,
            )
            .unwrap_err();
        assert!(error.contains("ID sequence is not modelled"), "{error}");
        let ch = reg.channel(9).unwrap();
        assert!(ch.mirrored);
        assert_eq!(ch.gp_get, 0);
        assert_eq!(ch.objects, before);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn deferred_target_retirement_records_only_valid_harvested_position() {
        let (mut fb, sys, path, mut reg) =
            software_fixture("deferred-target-retire", &inc(0, 8, &[0]));
        let generation = reg.channel(9).unwrap().generation;
        reg.channel_mut(9).unwrap().mirrored = true;
        let before = {
            let ch = reg.channel(9).unwrap();
            (ch.gp_get, ch.gp_put_seen, ch.mirrored)
        };
        assert!(reg.retire_deferred_target(9, generation + 1, 1).is_err());
        assert_eq!(
            {
                let ch = reg.channel(9).unwrap();
                (ch.gp_get, ch.gp_put_seen, ch.mirrored)
            },
            before
        );
        assert!(reg.retire_deferred_target(9, generation, 32).is_err());
        assert_eq!(
            {
                let ch = reg.channel(9).unwrap();
                (ch.gp_get, ch.gp_put_seen, ch.mirrored)
            },
            before
        );

        reg.retire_deferred_target(9, generation, 1).unwrap();
        let ch = reg.channel(9).unwrap();
        assert_eq!((ch.gp_get, ch.gp_put_seen, ch.mirrored), (1, 1, false));
        assert!(!reg.pending(
            &GpuMem {
                fb: &mut fb,
                sys: &sys,
            },
            9,
        ));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn captured_management_prefix_is_pure_state_and_resolves_software_id() {
        let words = [
            0x20014000, 0x0000a140, 0x20016000, 0x0000902d, 0x20016222, 0x00000001, 0x200160a4,
            0x00000000, 0x200160a7, 0x00000000, 0x200160ab, 0x00000003, 0x20016201, 0x000000cf,
            0x20046210, 0x00000000, 0x00000001, 0x00000000, 0x00000001, 0x20046214, 0x00000000,
            0x00000000, 0x00000000, 0x00000000, 0x20046230, 0x00000000, 0x00000001, 0x00000000,
            0x00000001, 0x20018000, 0x0000c5b5, 0x20010000, 0x0000c597, 0x20020041, 0x00000001,
            0x20233600, 0x20012000, 0x0000c5c0, 0x20022041, 0x00000001, 0x20233600, 0x2001a000,
            0x00000001,
        ];
        let (mut fb, sys, path, mut reg) = software_fixture("captured-management-prefix", &words);
        reg.record_alloc(1, 0x40, 0x77, 0x5080, &[]).unwrap();
        reg.channel_mut(9).unwrap().mirrored = true;
        let plan = reg
            .preview_deferred_takeover(
                &GpuMem {
                    fb: &mut fb,
                    sys: &sys,
                },
                9,
                1,
            )
            .unwrap();
        reg.apply_deferred_takeover(plan).unwrap();
        let ch = reg.channel(9).unwrap();
        assert_eq!(ch.objects[3], 0x902d);
        assert_eq!(ch.objects[2], 0xa140);
        assert_eq!(ch.objects[1], 0xc5c0);
        assert_eq!(ch.objects[5], 1);
        assert_eq!(ch.bound_class(1), 0x5080);
        assert_eq!(ch.software_objects.get(&1), Some(&(0x77, 0x5080)));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn captured_deferred_sequence_publishes_report_only_after_both_completions() {
        let sequence = || {
            let mut pb = inc(0, 0x10, &[0, 0x1000_9000, 2, 0x1001]);
            pb.extend(inc(2, 0, &[0xa140]));
            pb.extend(inc(0, 0x50, &[0]));
            pb.extend(inc(5, 0x200, &[0x4000_0002]));
            pb.extend(inc(0, 0x50, &[0]));
            pb.extend(inc(5, 0x200, &[0x4000_0003]));
            pb.extend(inc(0, 0x1b00, &[0, 0x1000_9000, 3, 0x1000_f010]));
            pb
        };
        let prepare = |tag: &str| {
            let (fb, sys, path, mut reg) = software_fixture(tag, &sequence());
            reg.record_alloc(1, 0x40, 0x77, 0x5080, &[]).unwrap();
            let ch = reg.channel_mut(9).unwrap();
            ch.objects[0] = 0xc597;
            ch.objects[5] = 1;
            reg.enable_deferred_management(9).unwrap();
            (fb, sys, path, reg)
        };
        let (mut fb, sys, path, mut reg) = prepare("captured-deferred-sequence");
        assert!(sys.write(0x4000_1000, &2u32.to_le_bytes()));
        fb.write(0x20_0000 + 0x48, &0x55u32.to_le_bytes());
        let ring = |reg: &mut Registry, fb: &mut FakeFb, sys: &GuestMemory| {
            reg.run_deferred_one(&mut GpuMem { fb, sys }, 9)
        };
        ring(&mut reg, &mut fb, &sys);
        assert_eq!(reg.pending_deferred(), vec![(9, 0x77, 0x4000_0002)]);
        assert_eq!(sys.read_u32(0x4000_1000), Some(2));
        assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 0);
        assert_eq!(fb.read_u64(0x20_0000 + 0x48).unwrap() as u32, 0);
        reg.complete_deferred(9, 0x4000_0002, Ok(())).unwrap();
        ring(&mut reg, &mut fb, &sys);
        assert_eq!(reg.pending_deferred(), vec![(9, 0x77, 0x4000_0003)]);
        assert_eq!(sys.read_u32(0x4000_1000), Some(2));
        reg.complete_deferred(9, 0x4000_0003, Ok(())).unwrap();
        ring(&mut reg, &mut fb, &sys);
        assert_eq!(sys.read_u32(0x4000_1000), Some(3));
        assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 1);
        std::fs::remove_file(path).ok();

        let (mut fb, sys, path, mut reg) = prepare("captured-deferred-failure");
        assert!(sys.write(0x4000_1000, &2u32.to_le_bytes()));
        ring(&mut reg, &mut fb, &sys);
        reg.complete_deferred(9, 0x4000_0002, Err("refused".into()))
            .unwrap();
        ring(&mut reg, &mut fb, &sys);
        assert_eq!(sys.read_u32(0x4000_1000), Some(2));
        assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 0);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn strict_report_rejects_uncaptured_d_without_publishing() {
        let pb = inc(0, 0x1b00, &[0, 0x1000_9000, 3, 0x1000_f011]);
        let (mut fb, sys, path, mut reg) = software_fixture("strict-report-d", &pb);
        reg.record_alloc(1, 0x40, 0x77, 0x5080, &[]).unwrap();
        let ch = reg.channel_mut(9).unwrap();
        ch.objects[0] = 0xc597;
        reg.enable_deferred_management(9).unwrap();
        assert!(sys.write(0x4000_1000, &2u32.to_le_bytes()));
        reg.run_deferred_one(
            &mut GpuMem {
                fb: &mut fb,
                sys: &sys,
            },
            9,
        );
        assert_eq!(sys.read_u32(0x4000_1000), Some(2));
        assert_eq!(fb.read_u64(0x20_0000 + USERD_GP_GET).unwrap() as u32, 0);
        assert!(reg.take_software_events()[0]
            .failure
            .as_deref()
            .unwrap()
            .contains("not the captured release"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn strict_management_rejects_unmodelled_work_and_failed_completion_is_fatal() {
        let mut pb = inc(5, 0, &[0x5080]);
        pb.extend(inc(5, 0x200, &[7]));
        let (mut fb, sys, path, mut reg) = software_fixture("deferred-failure", &pb);
        reg.record_alloc(1, 0x40, 0x77, 0x5080, &[]).unwrap();
        reg.enable_deferred_management(9).unwrap();
        reg.doorbell(
            &mut GpuMem {
                fb: &mut fb,
                sys: &sys,
            },
            9,
        );
        reg.complete_deferred(9, 7, Err("host refused".into()))
            .unwrap();
        let events = reg.take_software_events();
        assert_eq!(events.len(), 1);
        assert!(events[0]
            .failure
            .as_deref()
            .unwrap()
            .contains("host refused"));
        assert!(reg.complete_deferred(9, 7, Ok(())).is_err());
        std::fs::remove_file(path).ok();

        let pb = inc(5, 0, &[0xc597])
            .into_iter()
            .chain(inc(5, 0x100, &[1]))
            .collect::<Vec<_>>();
        let (mut fb, sys, path, mut reg) = software_fixture("strict-unmodelled", &pb);
        reg.record_alloc(1, 0x40, 0x77, 0x5080, &[]).unwrap();
        reg.enable_deferred_management(9).unwrap();
        reg.doorbell(
            &mut GpuMem {
                fb: &mut fb,
                sys: &sys,
            },
            9,
        );
        let events = reg.take_software_events();
        assert_eq!(events.len(), 1);
        assert!(events[0]
            .failure
            .as_deref()
            .unwrap()
            .contains("strict C597 method 0x100"));
        std::fs::remove_file(path).ok();
    }

    /// A software run stops between two GPFIFO entries once its budget is spent
    /// ([`RUN_BUDGET`], execution.md §9.7): the entries before ran with their semaphore
    /// release, GPGet stands after them, the channel waits for the slice clock, and the next
    /// run continues at the same GPGet with the rest, in order.
    /// The Windows driver's paging channel: every operation is followed by about thirty entries
    /// that name one push without a method. They are read in one piece and skipped, in order
    /// and around the ring's end, and a push that was empty is read again after other work.
    #[test]
    fn entries_that_repeat_an_empty_push_are_skipped_in_order() {
        let (mut fb, sys, _path, _root) = world("padding");
        let mut reg = Registry::new(classes());
        reg.record_alloc(1, 0x10, 0x20, FERMI_VASPACE_A, &[]);
        let mut pdes = vec![0u8; 40 + 24 * 6];
        pdes[40..48].copy_from_slice(&0x10000u64.to_le_bytes());
        pdes[56..60].copy_from_slice(&1u32.to_le_bytes());
        reg.record_server_reserved_pdes(1, 0x20, &pdes);
        let mut tsg = vec![0u8; 20];
        tsg[8..12].copy_from_slice(&0x20u32.to_le_bytes());
        reg.record_alloc(1, 0x10, 0x30, KEPLER_CHANNEL_GROUP_A, &tsg);
        reg.record_alloc(
            1,
            0x30,
            0x40,
            TURING_CHANNEL_GPFIFO_A,
            &channel_params(9, 0x1000_0000, 0x20_0000, 0),
        )
        .unwrap();
        // Two pushbuffers in guest RAM (VA pages 8 and 9): host semaphore releases of 1
        // and 2 into VA page 10 (GPA 0x4000_2000).
        let push = |payload: u32| -> Vec<u8> {
            inc(0, 0x5C, &[0x1000_A000, 0x0, payload, 0, 1])
                .iter()
                .flat_map(|d| d.to_le_bytes())
                .collect()
        };
        let entry = |va: u32, dwords: u32| (u64::from(dwords) << 42 | u64::from(va)).to_le_bytes();
        let (work, pad) = (entry(0x1000_8000, 6), entry(0x1000_9000, 1));
        let entries = reg.channels().next().unwrap().gpfifo_entries;
        let mut put = 0;
        for round in 1..=5 {
            assert!(sys.write(0x4000_0000, &push(round)));
            for k in 0..20 {
                let e = if k == 0 { work } else { pad };
                fb.write(0x100000 + 8 * u64::from((put + k) % entries), &e);
            }
            put = (put + 20) % entries;
            fb.write(0x20_0000 + USERD_GP_PUT, &put.to_le_bytes());
            let mut mem = GpuMem { fb: &mut fb, sys: &sys };
            reg.doorbell(&mut mem, (1 << 16) | 9);
            assert_eq!(sys.read_u32(0x4000_2000), Some(round));
            assert_eq!(mem.read_u32(Target::Fb(0x20_0000 + USERD_GP_GET)), Some(put));
            assert_eq!(reg.channels().next().unwrap().entries_done, u64::from(20 * round));
        }
        // The release makes a method of the empty push (host method 0x50, immediate data): the
        // entry after it is read again.
        let release: Vec<u8> = inc(0, 0x5C, &[0x1000_9000, 0, 0x8000_0014, 0, 1]).iter().flat_map(|d| d.to_le_bytes()).collect();
        assert!(sys.write(0x4000_0000, &release));
        for (k, e) in [pad, pad, work, pad].iter().enumerate() {
            fb.write(0x100000 + 8 * u64::from((put + k as u32) % entries), e);
        }
        fb.write(0x20_0000 + USERD_GP_PUT, &((put + 4) % entries).to_le_bytes());
        let before = reg.channels().next().unwrap().methods_done;
        reg.doorbell(&mut GpuMem { fb: &mut fb, sys: &sys }, (1 << 16) | 9);
        assert_eq!(reg.channels().next().unwrap().methods_done - before, 6);
    }

    #[test]
    fn a_run_past_its_budget_stops_between_entries_and_continues_in_order() {
        let (mut fb, sys, _path, _root) = world("budget");
        let mut reg = Registry::new(classes());
        reg.record_alloc(1, 0x10, 0x20, FERMI_VASPACE_A, &[]);
        let mut pdes = vec![0u8; 40 + 24 * 6];
        pdes[40..48].copy_from_slice(&0x10000u64.to_le_bytes());
        pdes[56..60].copy_from_slice(&1u32.to_le_bytes());
        reg.record_server_reserved_pdes(1, 0x20, &pdes);
        let mut tsg = vec![0u8; 20];
        tsg[8..12].copy_from_slice(&0x20u32.to_le_bytes());
        reg.record_alloc(1, 0x10, 0x30, KEPLER_CHANNEL_GROUP_A, &tsg);
        reg.record_alloc(
            1,
            0x30,
            0x40,
            TURING_CHANNEL_GPFIFO_A,
            &channel_params(9, 0x1000_0000, 0x20_0000, 0),
        )
        .unwrap();
        // Two pushbuffers in guest RAM (VA pages 8 and 9): host semaphore releases of 1
        // and 2 into VA page 10 (GPA 0x4000_2000).
        let push = |payload: u32| -> Vec<u8> {
            inc(0, 0x5C, &[0x1000_A000, 0x0, payload, 0, 1])
                .iter()
                .flat_map(|d| d.to_le_bytes())
                .collect()
        };
        let (p1, p2) = (push(1), push(2));
        assert!(sys.write(0x4000_0000, &p1));
        assert!(sys.write(0x4000_1000, &p2));
        let entry = |va: u32, len: usize| -> Vec<u8> {
            let mut e = va.to_le_bytes().to_vec();
            e.extend_from_slice(&(((len / 4) as u32) << 10).to_le_bytes());
            e
        };
        let mut gp = entry(0x1000_8000, p1.len());
        gp.extend(entry(0x1000_9000, p2.len()));
        fb.write(0x100000, &gp);
        fb.write(0x20_0000 + USERD_GP_PUT, &2u32.to_le_bytes());
        let mut mem = GpuMem {
            fb: &mut fb,
            sys: &sys,
        };
        reg.run_budget = std::time::Duration::ZERO;
        let all = reg.doorbell(&mut mem, (1 << 16) | 9).join("\n");
        assert!(all.contains("run stopped at gp 1"), "{all}");
        assert_eq!(sys.read_u32(0x4000_2000), Some(1), "the first entry's release");
        assert_eq!(mem.read_u32(Target::Fb(0x20_0000 + USERD_GP_GET)), Some(1));
        // Held for the slice clock (its flag is process-wide, so other tests share it).
        assert_eq!(reg.blocked_software_channels(), vec![9]);
        // The next run (the slice clock's held replay) continues with the second entry.
        reg.run_budget = std::time::Duration::from_secs(1);
        reg.doorbell(&mut mem, (1 << 16) | 9);
        assert_eq!(sys.read_u32(0x4000_2000), Some(2), "the second release, after the first");
        assert_eq!(mem.read_u32(Target::Fb(0x20_0000 + USERD_GP_GET)), Some(2));
        assert!(reg.blocked_software_channels().is_empty());
        assert_eq!(reg.channels().next().unwrap().entries_done, 2);
    }

    #[test]
    fn uvm_style_pushes_execute() {
        let (mut fb, sys, path, _root) = world("channel");
        let mut reg = Registry::new(classes());
        let (clock, _) = crate::gpuclock::GpuClock::for_test(1_791_558_986_000_000_000);
        reg.set_gpu_clock(clock);
        // A VAS whose root arrives by COPY_SERVER_RESERVED_PDES, a TSG, a channel.
        reg.record_alloc(1, 0x10, 0x20, FERMI_VASPACE_A, &[]);
        let mut pdes = vec![0u8; 40 + 24 * 6];
        pdes[40..48].copy_from_slice(&0x10000u64.to_le_bytes());
        pdes[56..60].copy_from_slice(&1u32.to_le_bytes());
        reg.record_server_reserved_pdes(1, 0x20, &pdes);
        let mut tsg = vec![0u8; 20]; // sizeof NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS
        tsg[8..12].copy_from_slice(&0x20u32.to_le_bytes());
        reg.record_alloc(1, 0x10, 0x30, KEPLER_CHANNEL_GROUP_A, &tsg);
        // GPFIFO at VA page 0 (FB 0x100000), USERD at FB 0x200000, chid 9.
        let note = reg
            .record_alloc(
                1,
                0x30,
                0x40,
                TURING_CHANNEL_GPFIFO_A,
                &channel_params(9, 0x1000_0000, 0x20_0000, 0),
            )
            .unwrap();
        assert!(note.contains("chid 9"), "{note}");
        assert_eq!(reg.channels().next().unwrap().vas, Some((1, 0x20)));

        // Pushbuffer in guest RAM at VA page 8 (GPA 0x4000_0000): what
        // channel_init and uvm_page_tree_init push.
        let sem_va = 0x1000_9000u64; // VA page 9 = GPA 0x4000_1000
        let mut pb = Vec::new();
        pb.extend(inc(0, 0x0, &[TURING_DMA_COPY_A]));
        pb.extend(inc(5, 0x0, &[GP100_UVM_SW]));
        // memset_8 of 64 bytes at FB 0x300000 by physical address.
        pb.extend(inc(4, 0x700, &[0xAABB_CCDD, 0x1122_3344, 0x0103_0054]));
        pb.extend(inc(4, 0x264, &[0]));
        pb.extend(inc(4, 0x408, &[0, 0x30_0000]));
        pb.extend(inc(4, 0x418, &[8]));
        pb.extend(inc(4, 0x300, &[(1 << 13) | (1 << 10) | 2]));
        // Host WFI + membar, then the CE tracking semaphore release.
        pb.extend(inc(0, 0x78, &[0]));
        pb.extend(inc(0, 0x28, &[0, 0, 0, 5 << 27]));
        pb.extend(inc(4, 0x240, &[(sem_va >> 32) as u32, sem_va as u32, 7]));
        pb.extend(inc(4, 0x300, &[(1 << 3) | 4]));
        // A copy from the semaphore page to VA page 1 (FB 0x101000), 4 bytes.
        pb.extend(inc(4, 0x400, &[0, sem_va as u32, 0, 0x1000_1000]));
        pb.extend(inc(4, 0x418, &[4]));
        pb.extend(inc(4, 0x300, &[2]));
        // Host semaphore release with timestamp into VA page 10.
        pb.extend(inc(0, 0x5C, &[0x1000_A000, 0x0, 0x55, 0, 1 | (1 << 25)]));
        let bytes: Vec<u8> = pb.iter().flat_map(|d| d.to_le_bytes()).collect();
        assert!(sys.write(0x4000_0000, &bytes));
        // GPFIFO entry 0 → VA 0x1000_8000, length in dwords; entry 1 a NOP control entry.
        let e0 = 0x1000_8000u32;
        let e1 = (pb.len() as u32) << 10;
        let mut gp = e0.to_le_bytes().to_vec();
        gp.extend_from_slice(&e1.to_le_bytes());
        gp.extend_from_slice(&0u64.to_le_bytes());
        fb.write(0x100000, &gp);
        fb.write(0x20_0000 + USERD_GP_PUT, &2u32.to_le_bytes());

        let mut mem = GpuMem {
            fb: &mut fb,
            sys: &sys,
        };
        let notes = reg.doorbell(&mut mem, (1 << 16) | 9);
        let all = notes.join("\n");
        assert!(all.contains("memset 64 bytes -> Fb(3145728)"), "{all}");
        assert!(
            all.contains("ce semaphore release va 0x10009000 = 0x7"),
            "{all}"
        );
        let mut q = [0u8; 8];
        mem.fb.read(0x30_0000 + 56, &mut q);
        assert_eq!(u64::from_le_bytes(q), 0x1122_3344_AABB_CCDD);
        assert_eq!(sys.read_u32(0x4000_1000), Some(7));
        assert_eq!(mem.read_u32(Target::Fb(0x101000)), Some(7));
        assert_eq!(sys.read_u32(0x4000_2000), Some(0x55));
        assert_eq!(sys.read_u64(0x4000_2008), Some(1_791_558_986_000_000_000));
        assert_eq!(mem.read_u32(Target::Fb(0x20_0000 + USERD_GP_GET)), Some(2));
        let ch = reg.channels().next().unwrap();
        assert_eq!(ch.entries_done, 2);
        assert_eq!(ch.objects[0], TURING_DMA_COPY_A);
        assert_eq!(ch.objects[5], GP100_UVM_SW);

        // A second doorbell with nothing new does nothing; an unknown chid is reported.
        assert_eq!(reg.doorbell(&mut mem, 9).len(), 1);
        assert!(reg.doorbell(&mut mem, 77)[1].contains("no such channel"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_gr_exception_postmortem_names_the_2d_surfaces_and_their_kinds() {
        let (mut fb, sys, path, _root) = world("grpm");
        // The destination page VA 0x1000_2000 has kind GENERIC_16BX2 (0x06).
        fb.write_u64(0x14000 + 8 * 2, ((0x102000u64 >> 12) << 8) | 1 | (0x06 << 56));
        let f = crate::fixture::rtx2070();
        let mut d = crate::ctrl::Dispatcher::new(f.chip.data(), &f.identity(4 << 30), None);
        let reg = &mut d.channels;
        reg.record_alloc(1, 0x10, 0x20, FERMI_VASPACE_A, &[]);
        let mut pdes = vec![0u8; 40 + 24 * 6];
        pdes[40..48].copy_from_slice(&0x10000u64.to_le_bytes());
        pdes[56..60].copy_from_slice(&1u32.to_le_bytes());
        reg.record_server_reserved_pdes(1, 0x20, &pdes);
        let mut tsg = vec![0u8; 20];
        tsg[8..12].copy_from_slice(&0x20u32.to_le_bytes());
        reg.record_alloc(1, 0x10, 0x30, KEPLER_CHANNEL_GROUP_A, &tsg);
        reg.record_alloc(1, 0x30, 0x40, TURING_CHANNEL_GPFIFO_A, &channel_params(9, 0x1000_0000, 0x20_0000, 0))
            .unwrap();
        // Pushbuffer at VA 0x1000_1000: 2D on subch 3, a pitch destination at VA 0x1000_2000
        // (1920x1080, format 0xe6), a block-linear source at VA 0x1000_3000, one blit.
        let mut pb = inc(3, 0, &[0x902D]);
        pb.extend(inc(3, 0x200, &[0xE6, 1, 0, 1, 0, 0x1E00, 1920, 1080, 0, 0x1000_2000]));
        pb.extend(inc(3, 0x230, &[0xE6, 0, 0x10, 1, 0, 0, 1920, 1080, 0, 0x1000_3000]));
        pb.extend(inc(3, 0x8DC, &[0]));
        let bytes: Vec<u8> = pb.iter().flat_map(|d| d.to_le_bytes()).collect();
        fb.write(0x101000, &bytes);
        let e0 = 0x1000_1000u32;
        let e1 = (pb.len() as u32) << 10;
        fb.write(0x100000, &[e0.to_le_bytes(), e1.to_le_bytes()].concat());
        fb.write(0x20_0000 + USERD_GP_PUT, &1u32.to_le_bytes());
        let mem = GpuMem { fb: &mut fb, sys: &sys };
        let notes = d.gr_exception_postmortem(&mem, 9);
        let blit = notes.iter().find(|n| n.contains("2D blit")).unwrap_or_else(|| panic!("{notes:#?}"));
        assert!(blit.contains("dst format 0xe6 PITCH"), "{blit}");
        assert!(blit.contains("va 0x10002000 -> Fb(1056768)") || blit.contains("va 0x10002000 -> Fb(0x102000)"), "{blit}");
        assert!(blit.contains("kind 0x06"), "{blit}");
        assert!(blit.contains("src format 0xe6 BLOCKLINEAR block 0x10"), "{blit}");
        assert!(blit.contains("0x780x0x438 va 0x10003000") || blit.contains("1920x1080 va 0x10003000"), "{blit}");
        assert!(!blit.contains("assumed"), "{blit}");
        let _ = std::fs::remove_file(&path);
    }

    /// The RC post-mortem of any GR channel (ctrl.rs `gr_rc_push_note`, the Xid 109 of
    /// gr-preemption-2026-09-29.md): the entry at GPGet-1, its last methods, and whether it
    /// dispatched compute work or called an MME macro (a draw).
    #[test]
    fn a_gr_rc_names_the_push_the_host_fetched_last() {
        let (mut fb, sys, path, _root) = world("grrc");
        let f = crate::fixture::rtx2070();
        let compute = f.chip.data().channel.compute;
        let mut d = crate::ctrl::Dispatcher::new(f.chip.data(), &f.identity(4 << 30), None);
        let reg = &mut d.channels;
        reg.record_alloc(1, 0x10, 0x20, FERMI_VASPACE_A, &[]);
        let mut pdes = vec![0u8; 40 + 24 * 6];
        pdes[40..48].copy_from_slice(&0x10000u64.to_le_bytes());
        pdes[56..60].copy_from_slice(&1u32.to_le_bytes());
        reg.record_server_reserved_pdes(1, 0x20, &pdes);
        let mut tsg = vec![0u8; 20];
        tsg[8..12].copy_from_slice(&0x20u32.to_le_bytes());
        reg.record_alloc(1, 0x10, 0x30, KEPLER_CHANNEL_GROUP_A, &tsg);
        reg.record_alloc(1, 0x30, 0x40, TURING_CHANNEL_GPFIFO_A, &channel_params(9, 0x1000_0000, 0x20_0000, 0))
            .unwrap();
        // Entry 0: 3D on subch 0 and an MME call; entry 1: compute on subch 1, a dispatch.
        let entry = |fb: &mut FakeFb, idx: u64, va: u32, pb: &[u32]| {
            let bytes: Vec<u8> = pb.iter().flat_map(|d| d.to_le_bytes()).collect();
            fb.write(0x100000 + u64::from(va - 0x1000_0000), &bytes);
            let e1 = (pb.len() as u32) << 10;
            fb.write(0x100000 + 8 * idx, &[va.to_le_bytes(), e1.to_le_bytes()].concat());
        };
        let mut pb0 = inc(0, 0, &[0xC597]);
        // A valid constant-buffer bind to VA 0 is the signature the C122 DX12 MMU-fault
        // history must make explicit (GPCCLIENT_GCC, FAULT_PTE at VA 0).
        pb0.extend(inc(0, 0x2380, &[0x100, 0, 0]));
        pb0.extend(inc(0, 0x2410, &[1]));
        pb0.extend(inc(0, 0x3800, &[0x12]));
        // Software-subchannel payload is not a C597 MME call.  A later UNBIND_ALL clears
        // the active direct state but must not erase the earlier valid-VA-zero evidence.
        pb0.extend(inc(7, 0x3800, &[0xDEAD_BEEF]));
        pb0.extend(inc(0, 0x10F4, &[1 << 8]));
        entry(&mut fb, 0, 0x1000_1000, &pb0);
        let mut pb1 = inc(1, 0, &[compute]);
        pb1.extend(inc(1, 0x2B4, &[0x40_0000]));
        pb1.extend(inc(1, 0x2BC, &[0x3F]));
        entry(&mut fb, 1, 0x1000_2000, &pb1);
        fb.write(0x20_0000 + USERD_GP_GET, &2u32.to_le_bytes());
        fb.write(0x20_0000 + USERD_GP_PUT, &2u32.to_le_bytes());
        let mem = GpuMem { fb: &mut fb, sys: &sys };
        let n = d.gr_rc_push_note(&mem, 9, 109).unwrap();
        assert!(n.starts_with("gr rc push: chid 9 (exceptType 109): USERD GPGet 2 GPPut 2 (0 not fetched); entry 1 (GPGet-1) pb 0x10002000, 6 dword(s), 3 method(s): compute dispatch;"), "{n}");
        assert!(n.contains(&format!("1[{compute:#x}]:0x2b4=0x400000 1[{compute:#x}]:0x2bc=0x3f")), "{n}");
        assert!(n.contains(&format!("subchannel classes seen 0=0xc597 1={compute:#x}")), "{n}");
        // The draw entry.
        fb.write(0x20_0000 + USERD_GP_GET, &1u32.to_le_bytes());
        let mem = GpuMem { fb: &mut fb, sys: &sys };
        let n = d.gr_rc_push_note(&mem, 9, 109).unwrap();
        assert!(n.contains("entry 0 (GPGet-1) pb 0x10001000") && n.contains("MME macro call"), "{n}");
        assert!(n.contains("(1 not fetched)"), "{n}");
        let history = d.gr_rc_history_notes(&mem, 9, 31).join("\n");
        assert!(history.contains("last MME call 0 = 0x12"), "{history}");
        assert!(!history.contains("deadbeef"), "{history}");
        assert!(
            history.contains("CB group 0 slot 0 BIND selector va 0x0 size 0x100")
                && history.contains("**VALID VA 0**"),
            "{history}"
        );
        assert!(history.contains("UNBIND_ALL constant buffers"), "{history}");
        assert!(history.contains("final direct CB state: none"), "{history}");
        // Garbage in USERD is named, not decoded.
        fb.write(0x20_0000 + USERD_GP_GET, &0xFFFF_FFFFu32.to_le_bytes());
        let mem = GpuMem { fb: &mut fb, sys: &sys };
        assert!(d.gr_rc_push_note(&mem, 9, 109).unwrap().contains("outside the ring"));
        let _ = std::fs::remove_file(&path);
    }

    /// A memset (constant remap) is written in chunks with no buffer of its size, and its
    /// pattern continues across the destination's pieces (the guest scrubber's fills,
    /// 2026-09-28): a 3-byte element over pieces of odd sizes, in FB and guest RAM.
    #[test]
    fn a_memset_fill_keeps_its_pattern_across_pieces() {
        let (mut fb, sys, path, _root) = world("cefill");
        let elem = [0xA1u8, 0xB2, 0xC3];
        let pieces = [(Target::Fb(0x10_0000), 7usize), (Target::Fb(0x20_0005), 5), (Target::Sys(0x4000_0100), 11)];
        {
            let mut mem = GpuMem { fb: &mut fb, sys: &sys };
            ce_fill(&mut mem, &pieces, &elem).unwrap();
        }
        let mut all = Vec::new();
        for (t, n) in pieces {
            let mut b = vec![0u8; n];
            match t {
                Target::Fb(pa) => assert!(fb.read(pa, &mut b)),
                Target::Sys(pa) => assert!(sys.read(pa, &mut b)),
                _ => unreachable!(),
            }
            all.extend(b);
        }
        let want: Vec<u8> = elem.iter().copied().cycle().take(all.len()).collect();
        assert_eq!(all, want);
        // A fill longer than one chunk.
        let n = 3 * CE_FILL_CHUNK + 17;
        {
            let mut mem = GpuMem { fb: &mut fb, sys: &sys };
            ce_fill(&mut mem, &[(Target::Fb(0x40_0000), n)], &[0x5Au8, 0x5B]).unwrap();
        }
        let mut b = vec![0u8; n];
        assert!(fb.read(0x40_0000, &mut b));
        assert!(b.chunks(2).all(|c| c[0] == 0x5A && (c.len() == 1 || c[1] == 0x5B)));
        let _ = std::fs::remove_file(&path);
    }

    /// A client that keeps its token at another notifier index (SET_WORK_SUBMIT_TOKEN_NOTIF_
    /// INDEX, handled by the guest RM alone): the entry is found by the RM's signature and
    /// gets the pool token, both when the default entry holds nothing and when the pool
    /// token was written to the default entry before.
    #[test]
    fn a_token_at_another_notifier_index_gets_the_pool_token() {
        use crate::tokens::{TokenPool, NOTIFIER_TOKEN_OFFSET, TOKEN_BASE, TOKEN_ENTRY_STATUS};
        let (mut fb, sys, path, _root) = world("tokens-index");
        let f = crate::fixture::rtx2070();
        let mut d = crate::ctrl::Dispatcher::new(f.chip.data(), &f.identity(4 << 30), None);
        d.channels.tokens = Some(TokenPool::new(4));
        let reg = &mut d.channels;
        reg.record_alloc(1, 0x10, 0x20, FERMI_VASPACE_A, &[]);
        let mut pdes = vec![0u8; 40 + 24 * 6];
        pdes[40..48].copy_from_slice(&0x10000u64.to_le_bytes());
        pdes[56..60].copy_from_slice(&1u32.to_le_bytes());
        reg.record_server_reserved_pdes(1, 0x20, &pdes);
        let mut tsg = vec![0u8; 20];
        tsg[8..12].copy_from_slice(&0x20u32.to_le_bytes());
        reg.record_alloc(1, 0x10, 0x30, KEPLER_CHANNEL_GROUP_A, &tsg);
        let with_notifier = |chid: u32, userd: u64, notifier: u64| {
            let mut p = channel_params(chid, 0x1000_0000, userd, 0);
            let o = <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_errorNotifierMem;
            p[o + v::MEM_DESC_BASE..o + v::MEM_DESC_BASE + 8]
                .copy_from_slice(&notifier.to_le_bytes());
            p[o + v::MEM_DESC_ADDRESS_SPACE..o + v::MEM_DESC_ADDRESS_SPACE + 4]
                .copy_from_slice(&ADDR_SYSMEM.to_le_bytes());
            p
        };
        let (n9, n10) = (0x4008_0000u64, 0x4008_1000u64);
        reg.record_alloc(1, 0x30, 0x40, TURING_CHANNEL_GPFIFO_A, &with_notifier(9, 0x20_0000, n9))
            .unwrap();
        reg.record_alloc(1, 0x30, 0x41, TURING_CHANNEL_GPFIFO_A, &with_notifier(10, 0x20_1000, n10))
            .unwrap();
        let entry = |notifier: u64, index: u64, token: u32| {
            let mut e = [0u8; 16];
            e[8..12].copy_from_slice(&token.to_le_bytes());
            e[14..16].copy_from_slice(&TOKEN_ENTRY_STATUS.to_le_bytes());
            assert!(sys.write(notifier + 16 * index, &e));
        };
        // Channel 9: entry 1 holds 0, the token is at index 5. Index 6 holds its value
        // without the RM's signature (info16 set), index 8 another channel's token and
        // index 64 its token past the scanned entries: none of them is touched.
        let (t9, t10) = ((1u32 << 16) | 9, (1u32 << 16) | 10);
        entry(n9, 5, t9);
        entry(n9, 6, t9);
        assert!(sys.write(n9 + 16 * 6 + 12, &1u16.to_le_bytes()));
        entry(n9, 8, t10);
        entry(n9, 64, t9);
        fb.write(0x100000, &[0u8; 16]);
        let mut mem = GpuMem {
            fb: &mut fb,
            sys: &sys,
        };
        let notes = d.doorbell(&mut mem, t9);
        assert!(notes.iter().any(|n| n.contains("chid 9 gets pool token 0xca700000")), "{notes:#?}");
        assert_eq!(sys.read_u32(n9 + 16 * 5 + 8), Some(TOKEN_BASE));
        assert_eq!(sys.read_u32(n9 + NOTIFIER_TOKEN_OFFSET), Some(0), "entry 1 left alone");
        assert_eq!(sys.read_u32(n9 + 16 * 6 + 8), Some(t9), "no signature, not the RM's entry");
        assert_eq!(sys.read_u32(n9 + 16 * 8 + 8), Some(t10), "another channel's token");
        assert_eq!(sys.read_u32(n9 + 16 * 64 + 8), Some(t9), "past the scanned entries");
        // Channel 10: the token at entries 1 and 7 (a client that moved its index after the
        // first GET): both get the pool token.
        entry(n10, 1, t10);
        entry(n10, 7, t10);
        let notes = d.doorbell(&mut mem, t10);
        assert!(notes.iter().any(|n| n.contains("chid 10 gets pool token 0xca700001")), "{notes:#?}");
        assert_eq!(sys.read_u32(n10 + NOTIFIER_TOKEN_OFFSET), Some(TOKEN_BASE + 1));
        assert_eq!(sys.read_u32(n10 + 16 * 7 + 8), Some(TOKEN_BASE + 1));
        let s = &d.channels.tokens.as_ref().unwrap().stats;
        assert_eq!((s.handed_out, s.elsewhere, s.mismatch), (2, 2, 0));
        let _ = std::fs::remove_file(&path);
    }

    /// The doorbell token pool through the dispatcher (llm/design/vfio/doorbell-token-pool.md):
    /// the first ring traps with the guest token and hands out a pool token through the
    /// work-submit-token notifier entry; later rings by pool token (eventfd or trapped)
    /// reach the same channel; stale, mismatched and freed cases fail closed.
    #[test]
    fn token_pool_hands_out_and_rings_by_token() {
        use crate::tokens::{TokenPool, NOTIFIER_TOKEN_OFFSET, TOKEN_BASE};
        let (mut fb, sys, path, _root) = world("tokens");
        let f = crate::fixture::rtx2070();
        let mut d = crate::ctrl::Dispatcher::new(f.chip.data(), &f.identity(4 << 30), None);
        d.channels.tokens = Some(TokenPool::new(4));
        let reg = &mut d.channels;
        reg.record_alloc(1, 0x10, 0x20, FERMI_VASPACE_A, &[]);
        let mut pdes = vec![0u8; 40 + 24 * 6];
        pdes[40..48].copy_from_slice(&0x10000u64.to_le_bytes());
        pdes[56..60].copy_from_slice(&1u32.to_le_bytes());
        reg.record_server_reserved_pdes(1, 0x20, &pdes);
        let mut tsg = vec![0u8; 20];
        tsg[8..12].copy_from_slice(&0x20u32.to_le_bytes());
        reg.record_alloc(1, 0x10, 0x30, KEPLER_CHANNEL_GROUP_A, &tsg);
        // Channel 9 with its error notifier in guest RAM; channel 10 with one whose
        // work-submit-token entry holds something else.
        let with_notifier = |chid: u32, userd: u64, notifier: u64| {
            let mut p = channel_params(chid, 0x1000_0000, userd, 0);
            let o = <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_errorNotifierMem;
            p[o + v::MEM_DESC_BASE..o + v::MEM_DESC_BASE + 8]
                .copy_from_slice(&notifier.to_le_bytes());
            p[o + v::MEM_DESC_ADDRESS_SPACE..o + v::MEM_DESC_ADDRESS_SPACE + 4]
                .copy_from_slice(&ADDR_SYSMEM.to_le_bytes());
            p
        };
        let (n9, n10) = (0x4008_0000u64, 0x4008_1000u64);
        let c9 = with_notifier(9, 0x20_0000, n9);
        let c10 = with_notifier(10, 0x20_1000, n10);
        reg.record_alloc(1, 0x30, 0x40, TURING_CHANNEL_GPFIFO_A, &c9)
            .unwrap();
        reg.record_alloc(1, 0x30, 0x41, TURING_CHANNEL_GPFIFO_A, &c10)
            .unwrap();
        // The guest RM wrote each channel's token into entry 1 (kchannelNotifyWorkSubmitToken).
        let (t9, t10) = ((1u32 << 16) | 9, (1u32 << 16) | 10);
        assert!(sys.write(n9 + NOTIFIER_TOKEN_OFFSET, &t9.to_le_bytes()));
        assert!(sys.write(n10 + NOTIFIER_TOKEN_OFFSET, &0x1234u32.to_le_bytes()));
        // Two NOP control entries for channel 9, published one at a time.
        fb.write(0x100000, &[0u8; 16]);
        fb.write(0x20_0000 + USERD_GP_PUT, &1u32.to_le_bytes());
        let mut mem = GpuMem {
            fb: &mut fb,
            sys: &sys,
        };

        // First ring: trapped, the guest's own token; the entry now holds pool slot 0.
        let notes = d.doorbell(&mut mem, t9);
        let handed = |n: &String| n.contains("chid 9 gets pool token 0xca700000");
        assert!(notes.iter().any(handed), "{notes:#?}");
        assert_eq!(sys.read_u32(n9 + NOTIFIER_TOKEN_OFFSET), Some(TOKEN_BASE));
        assert_eq!(mem.read_u32(Target::Fb(0x20_0000 + USERD_GP_GET)), Some(1));

        // Next ring through the eventfd: the token names chid 9, which runs entry 1.
        mem.fb.write(0x20_0000 + USERD_GP_PUT, &2u32.to_le_bytes());
        let notes = d.doorbell_pool(&mut mem, TOKEN_BASE, false);
        assert!(notes[0].contains("(eventfd) -> chid 9"), "{notes:#?}");
        assert_eq!(mem.read_u32(Target::Fb(0x20_0000 + USERD_GP_GET)), Some(2));
        // The same token as a trapped write (its ioeventfd not registered) goes the same way.
        let notes = d.doorbell(&mut mem, TOKEN_BASE);
        assert!(notes[0].contains("(trapped) -> chid 9"), "{notes:#?}");
        // The guest ringing its own token again (a ring that does not read the notifier):
        // counted, the entry is not written again.
        d.doorbell(&mut mem, t9);
        assert_eq!(sys.read_u32(n9 + NOTIFIER_TOKEN_OFFSET), Some(TOKEN_BASE));
        // Someone (the host RM for a mirror) wrote the entry again: the next ring with
        // that token gets the same pool token written back.
        assert!(sys.write(n9 + NOTIFIER_TOKEN_OFFSET, &t9.to_le_bytes()));
        let notes = d.doorbell(&mut mem, t9);
        let back = |n: &String| n.contains("chid 9 gets back its pool token 0xca700000");
        assert!(notes.iter().any(back), "{notes:#?}");
        assert_eq!(sys.read_u32(n9 + NOTIFIER_TOKEN_OFFSET), Some(TOKEN_BASE));
        // An unassigned pool token is stale and rings nothing.
        let notes = d.doorbell(&mut mem, TOKEN_BASE + 1);
        assert!(notes[0].contains("stale"), "{notes:#?}");

        // Channel 10's entry does not hold the token it rang: no pool token for it.
        let notes = d.doorbell(&mut mem, t10);
        let kept = |n: &String| n.contains("keeps its own token");
        assert!(notes.iter().any(kept), "{notes:#?}");
        assert_eq!(sys.read_u32(n10 + NOTIFIER_TOKEN_OFFSET), Some(0x1234));

        // Freeing channel 9 frees its token; a ring of it is then stale.
        d.free(1, 0x40);
        let notes = d.doorbell_pool(&mut mem, TOKEN_BASE, false);
        assert!(notes[0].contains("stale"), "{notes:#?}");
        let p = d.channels.tokens.as_ref().unwrap();
        assert_eq!(p.assigned(), 0);
        let s = &p.stats;
        assert_eq!((s.handed_out, s.trapped_pool_rings, s.stale), (1, 2, 2));
        assert_eq!(
            (s.own_token_after_handout, s.rewritten, s.mismatch),
            (1, 1, 1)
        );
        let _ = std::fs::remove_file(&path);
    }

    /// A registry with a VAS, a TSG and GR-style channels at the given ChIDs, each with its
    /// error notifier in guest RAM at 0x4008_0000 + 0x1000 * i and its own USERD.
    fn token_world(d: &mut crate::ctrl::Dispatcher, chids: &[u32]) -> Vec<u64> {
        let reg = &mut d.channels;
        reg.record_alloc(1, 0x10, 0x20, FERMI_VASPACE_A, &[]);
        let mut pdes = vec![0u8; 40 + 24 * 6];
        pdes[40..48].copy_from_slice(&0x10000u64.to_le_bytes());
        pdes[56..60].copy_from_slice(&1u32.to_le_bytes());
        reg.record_server_reserved_pdes(1, 0x20, &pdes);
        let mut tsg = vec![0u8; 20];
        tsg[8..12].copy_from_slice(&0x20u32.to_le_bytes());
        reg.record_alloc(1, 0x10, 0x30, KEPLER_CHANNEL_GROUP_A, &tsg);
        let mut notifiers = Vec::new();
        for (i, &chid) in chids.iter().enumerate() {
            let n = 0x4008_0000u64 + 0x1000 * i as u64;
            let mut p = channel_params(chid, 0x1000_0000, 0x20_0000 + 0x1000 * i as u64, 0);
            let o = <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_errorNotifierMem;
            p[o + v::MEM_DESC_BASE..o + v::MEM_DESC_BASE + 8].copy_from_slice(&n.to_le_bytes());
            p[o + v::MEM_DESC_ADDRESS_SPACE..o + v::MEM_DESC_ADDRESS_SPACE + 4]
                .copy_from_slice(&ADDR_SYSMEM.to_le_bytes());
            reg.record_alloc(1, 0x30, 0x40 + i as u32, TURING_CHANNEL_GPFIFO_A, &p)
                .unwrap();
            notifiers.push(n);
        }
        notifiers
    }

    /// The 2026-09-26 collision (vm4-615-cuda-vulkan/NOTES.md): mirrored chid 12 holds host
    /// token 0x36 (host chid 54); the guest's new GR channel has ChID 54, so its first ring
    /// is the raw value 0x36. That ring must go to guest chid 54 (the one that builds or runs
    /// it), and chid 12 is rung too; values that name no guest channel still resolve by
    /// host token, and a guest channel's own value without a host owner stays with it.
    #[test]
    fn a_guest_token_equal_to_a_host_token_rings_the_guest_channel() {
        let f = crate::fixture::rtx2070();
        let mut d = crate::ctrl::Dispatcher::new(f.chip.data(), &f.identity(4 << 30), None);
        token_world(&mut d, &[12, 54]);
        use crate::ctrl::{route_token, Route};
        // The collision: the old order returned (12, via host token) and never rang 54.
        assert_eq!(
            route_token(&d.channels, 0x36, Some(12)),
            Route {
                chid: 54,
                via_host_token: false,
                also: Some(12)
            }
        );
        // A host token naming no guest channel (host chid 0x3f, runlist 8): the owner.
        assert_eq!(
            route_token(&d.channels, 0x8003f, Some(12)),
            Route {
                chid: 12,
                via_host_token: true,
                also: None
            }
        );
        // The guest channel's own token, no host owner (the no-mirror path): unchanged.
        assert_eq!(
            route_token(&d.channels, 54, None),
            Route {
                chid: 54,
                via_host_token: false,
                also: None
            }
        );
        // A mirror whose host token has its own ChID's low bits: that channel, once.
        assert_eq!(
            route_token(&d.channels, 12, Some(12)),
            Route {
                chid: 12,
                via_host_token: true,
                also: None
            }
        );
        // A value naming nothing: as before, the ChID (reported as no such channel).
        assert_eq!(
            route_token(&d.channels, 0x77, None),
            Route {
                chid: 0x77,
                via_host_token: false,
                also: None
            }
        );
    }

    /// Through the dispatcher without a pool and without a mirror (the old behaviour):
    /// the raw ring of ChID 54 runs guest chid 54's entry on the software executor, and no
    /// notifier entry is written.
    #[test]
    fn without_a_pool_the_guest_ring_is_unchanged() {
        let (mut fb, sys, path, _root) = world("nopool");
        let f = crate::fixture::rtx2070();
        let mut d = crate::ctrl::Dispatcher::new(f.chip.data(), &f.identity(4 << 30), None);
        let n = token_world(&mut d, &[12, 54]);
        use crate::tokens::NOTIFIER_TOKEN_OFFSET as AT;
        assert!(sys.write(n[1] + AT, &0x36u32.to_le_bytes()));
        // One NOP control entry for chid 54 (USERD at FB 0x201000).
        fb.write(0x100000, &[0u8; 8]);
        fb.write(0x20_1000 + USERD_GP_PUT, &1u32.to_le_bytes());
        let mut mem = GpuMem {
            fb: &mut fb,
            sys: &sys,
        };
        let notes = d.doorbell(&mut mem, 0x36);
        assert_eq!(
            mem.read_u32(Target::Fb(0x20_1000 + USERD_GP_GET)),
            Some(1),
            "{notes:#?}"
        );
        assert_eq!(sys.read_u32(n[1] + AT), Some(0x36));
        assert_eq!(d.routing.collisions_avoided, 0);
        let _ = std::fs::remove_file(&path);
    }

    /// Part 2: at the mirror's scheduling the host token in the channel's work-submit-token
    /// entry is replaced by its pool token before the guest can read it (`pin_pool_token`);
    /// an entry holding anything else is left alone, and without a pool nothing is written.
    #[test]
    fn a_scheduled_mirror_gets_its_pool_token_not_the_host_token() {
        use crate::tokens::{TokenPool, NOTIFIER_TOKEN_OFFSET as AT, TOKEN_BASE};
        let (mut fb, sys, path, _root) = world("pin");
        let f = crate::fixture::rtx2070();
        let mut d = crate::ctrl::Dispatcher::new(f.chip.data(), &f.identity(4 << 30), None);
        let n = token_world(&mut d, &[12, 13]);
        let mut mem = GpuMem {
            fb: &mut fb,
            sys: &sys,
        };
        // Without a pool: the host token stays (the old behaviour).
        assert!(sys.write(n[0] + AT, &0x36u32.to_le_bytes()));
        assert!(d.pin_pool_token(&mut mem, 12, 0x36).is_empty());
        assert_eq!(sys.read_u32(n[0] + AT), Some(0x36));
        // With a pool: the host RM wrote host token 0x36 into chid 12's entry.
        d.channels.tokens = Some(TokenPool::new(4));
        let notes = d.pin_pool_token(&mut mem, 12, 0x36);
        assert!(
            notes
                .iter()
                .any(|s| s.contains("chid 12 gets pool token 0xca700000")),
            "{notes:#?}"
        );
        assert_eq!(sys.read_u32(n[0] + AT), Some(TOKEN_BASE));
        assert_ne!(sys.read_u32(n[0] + AT), Some(0x36));
        assert_eq!(d.routing.pinned_at_schedule, 1);
        // Chid 13's entry holds something that is not its host token: not overwritten.
        assert!(sys.write(n[1] + AT, &0x1234u32.to_le_bytes()));
        assert!(d.pin_pool_token(&mut mem, 13, 0x37).is_empty());
        assert_eq!(sys.read_u32(n[1] + AT), Some(0x1234));
        assert_eq!(d.routing.pinned_at_schedule, 1);
        let _ = std::fs::remove_file(&path);
    }

    /// The software executor consults the device's one set of scheduling flags (rc.rs):
    /// a channel the guest switched off (its own flag, the usermode switch for a channel
    /// of a TSG, the device-wide toggle) runs nothing at its doorbell; the doorbell is held
    /// and runs once the channel is enabled again.
    #[test]
    fn a_disabled_software_channel_holds_its_doorbell() {
        let (mut fb, sys, path, _root) = world("held");
        let f = crate::fixture::rtx2070();
        let mut d = crate::ctrl::Dispatcher::new(f.chip.data(), &f.identity(4 << 30), None);
        let reg = &mut d.channels;
        reg.record_alloc(1, 0x10, 0x20, FERMI_VASPACE_A, &[]);
        let mut pdes = vec![0u8; 40 + 24 * 6];
        pdes[40..48].copy_from_slice(&0x10000u64.to_le_bytes());
        pdes[56..60].copy_from_slice(&1u32.to_le_bytes());
        reg.record_server_reserved_pdes(1, 0x20, &pdes);
        let mut tsg = vec![0u8; 20];
        tsg[8..12].copy_from_slice(&0x20u32.to_le_bytes());
        reg.record_alloc(1, 0x10, 0x30, KEPLER_CHANNEL_GROUP_A, &tsg);
        reg.record_alloc(
            1,
            0x30,
            0x40,
            TURING_CHANNEL_GPFIFO_A,
            &channel_params(9, 0x1000_0000, 0x20_0000, 0),
        )
        .unwrap();
        // Three NOP control entries, published one at a time.
        fb.write(0x100000, &[0u8; 24]);
        let mut mem = GpuMem {
            fb: &mut fb,
            sys: &sys,
        };
        let gp_get = |mem: &GpuMem| mem.read_u32(Target::Fb(0x20_0000 + USERD_GP_GET));
        let t9 = (1u32 << 16) | 9;
        for (n, how) in [(1u32, "usermode"), (2, "toggle"), (3, "own")] {
            mem.fb.write(0x20_0000 + USERD_GP_PUT, &n.to_le_bytes());
            match how {
                "usermode" => d.dstate.rc.usermode_disabled = true,
                "toggle" => d.dstate.rc.scheduling_disabled = true,
                _ => {
                    d.dstate.rc.disabled.insert((1, 0x40));
                }
            }
            let notes = d.doorbell(&mut mem, t9);
            assert!(notes[0].contains("held until enabled"), "{how}: {notes:#?}");
            assert_eq!(gp_get(&mem), Some(n - 1), "{how}: nothing ran");
            assert!(d.replay_held(&mut mem).is_empty(), "{how}: still off");
            d.dstate.rc.usermode_disabled = false;
            d.dstate.rc.scheduling_disabled = false;
            d.dstate.rc.disabled.clear();
            let notes = d.replay_held(&mut mem);
            assert!(
                notes[0].contains("held doorbell runs now"),
                "{how}: {notes:#?}"
            );
            assert_eq!(gp_get(&mem), Some(n), "{how}: the held entry ran");
            assert!(d.dstate.rc.held.is_empty());
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn pending_follows_gpput_on_both_paths() {
        let (mut fb, sys, path, _root) = world("pending");
        let mut reg = Registry::new(classes());
        reg.record_alloc(1, 0x10, 0x20, FERMI_VASPACE_A, &[]);
        let mut pdes = vec![0u8; 40 + 24 * 6];
        pdes[40..48].copy_from_slice(&0x10000u64.to_le_bytes());
        pdes[56..60].copy_from_slice(&1u32.to_le_bytes());
        reg.record_server_reserved_pdes(1, 0x20, &pdes);
        let mut tsg = vec![0u8; 20];
        tsg[8..12].copy_from_slice(&0x20u32.to_le_bytes());
        reg.record_alloc(1, 0x10, 0x30, KEPLER_CHANNEL_GROUP_A, &tsg);
        reg.record_alloc(
            1,
            0x30,
            0x40,
            TURING_CHANNEL_GPFIFO_A,
            &channel_params(9, 0x1000_0000, 0x20_0000, 0),
        )
        .unwrap();
        // GPFIFO entry 0: a NOP control entry, so the software executor consumes it.
        fb.write(0x100000, &0u64.to_le_bytes());
        let mut mem = GpuMem {
            fb: &mut fb,
            sys: &sys,
        };
        // Never rung, GPPut 0: not pending; an unknown chid is not pending either.
        assert!(!reg.pending(&mem, 9));
        assert!(!reg.pending(&mem, 77));
        // The guest publishes one entry: pending until the software executor ran it.
        mem.fb.write(0x20_0000 + USERD_GP_PUT, &1u32.to_le_bytes());
        assert!(reg.pending(&mem, 9));
        reg.note_rung(&mem, 9);
        assert!(
            reg.pending(&mem, 9),
            "a software channel is pending until GPGet catches up"
        );
        reg.doorbell(&mut mem, 9);
        assert!(!reg.pending(&mem, 9));
        // A mirrored channel: the host runs it, so GPGet stays; pending means GPPut moved
        // since the last doorbell.
        reg.channel_mut(9).unwrap().mirrored = true;
        assert!(!reg.pending(&mem, 9));
        mem.fb.write(0x20_0000 + USERD_GP_PUT, &2u32.to_le_bytes());
        assert!(reg.pending(&mem, 9));
        reg.note_rung(&mem, 9);
        assert!(!reg.pending(&mem, 9));
        // The fast ring path spares note_rung's read only with the token pool on (which
        // excludes the token-less reader, the one user of `pending`).
        crate::launch::set_fast_here(true);
        mem.fb.write(0x20_0000 + USERD_GP_PUT, &3u32.to_le_bytes());
        reg.note_rung(&mem, 9);
        assert!(!reg.pending(&mem, 9), "no pool: still recorded");
        reg.tokens = Some(crate::tokens::TokenPool::new(4));
        mem.fb.write(0x20_0000 + USERD_GP_PUT, &4u32.to_le_bytes());
        reg.note_rung(&mem, 9);
        assert!(reg.pending(&mem, 9), "pool on: the read is skipped");
        crate::launch::set_fast_here(false);
        reg.note_rung(&mem, 9);
        assert!(!reg.pending(&mem, 9), "switch off: recorded again");
        // With the usermode page as memory the scans need it in the fast path too; and a
        // channel rung early is rung once more although GPPut came around to the noted value.
        crate::launch::set_fast_here(true);
        reg.scanned = true;
        mem.fb.write(0x20_0000 + USERD_GP_PUT, &5u32.to_le_bytes());
        reg.note_rung(&mem, 9);
        assert!(!reg.pending(&mem, 9), "scanned: recorded with the pool on");
        reg.forget_rung(9);
        assert!(reg.pending(&mem, 9));
        crate::launch::set_fast_here(false);
        let _ = std::fs::remove_file(&path);
    }

    /// The usermode page's doorbell (um_page.rs): one scan after any number of doorbell
    /// writes rings every channel whose GPPut advanced, and only those; a channel whose
    /// GPPut is not written yet is not rung (the guest writes GPPut before the doorbell,
    /// the reactor scans after taking the doorbell word).
    #[test]
    fn one_page_doorbell_rings_every_advanced_channel() {
        let (mut fb, sys, path, _root) = world("umpage");
        let f = crate::fixture::rtx2070();
        let mut d = crate::ctrl::Dispatcher::new(f.chip.data(), &f.identity(4 << 30), None);
        let reg = &mut d.channels;
        reg.record_alloc(1, 0x10, 0x20, FERMI_VASPACE_A, &[]);
        let mut pdes = vec![0u8; 40 + 24 * 6];
        pdes[40..48].copy_from_slice(&0x10000u64.to_le_bytes());
        pdes[56..60].copy_from_slice(&1u32.to_le_bytes());
        reg.record_server_reserved_pdes(1, 0x20, &pdes);
        let mut tsg = vec![0u8; 20];
        tsg[8..12].copy_from_slice(&0x20u32.to_le_bytes());
        reg.record_alloc(1, 0x10, 0x30, KEPLER_CHANNEL_GROUP_A, &tsg);
        for (chid, h, userd) in [(9u32, 0x40u32, 0x20_0000u64), (10, 0x41, 0x20_1000), (11, 0x42, 0x20_2000)] {
            reg.record_alloc(
                1,
                0x30,
                h,
                TURING_CHANNEL_GPFIFO_A,
                &channel_params(chid, 0x1000_0000, userd, 0),
            )
            .unwrap();
        }
        fb.write(0x100000, &[0u8; 16]);
        let mut mem = GpuMem {
            fb: &mut fb,
            sys: &sys,
        };
        // Channels 9 and 10 publish one entry each and write the doorbell twice (only the
        // last value is left in the page); channel 11 publishes nothing.
        mem.fb.write(0x20_0000 + USERD_GP_PUT, &1u32.to_le_bytes());
        mem.fb.write(0x20_1000 + USERD_GP_PUT, &1u32.to_le_bytes());
        let notes = d.doorbell_pending(&mut mem);
        assert!(notes[0].ends_with("pending [9, 10]"), "{notes:#?}");
        assert_eq!(mem.read_u32(Target::Fb(0x20_0000 + USERD_GP_GET)), Some(1));
        assert_eq!(mem.read_u32(Target::Fb(0x20_1000 + USERD_GP_GET)), Some(1));
        // Nothing advanced since: a second scan (the watchdog's) rings nothing.
        let notes = d.doorbell_pending(&mut mem);
        assert!(notes[0].ends_with("pending []"), "{notes:#?}");
        // Beside a ring only the channels rung lately count, and none that stopped where
        // somebody continues it.
        let long = std::time::Duration::from_secs(3600);
        d.channels.scanned = true;
        let publish = |mem: &mut GpuMem, n: u32| {
            for userd in [0x20_0000u64, 0x20_1000] {
                mem.fb.write(userd + USERD_GP_PUT, &n.to_le_bytes());
            }
        };
        publish(&mut mem, 2);
        assert!(!d.channels.ran_within(long));
        d.doorbell(&mut mem, 9);
        assert!(d.channels.pending_within(&mem, long, &[]).is_empty());
        assert!(d.channels.ran_within(long));
        d.doorbell(&mut mem, 10);
        publish(&mut mem, 3);
        assert_eq!(d.channels.pending_within(&mem, long, &[]), [9, 10]);
        assert_eq!(d.channels.pending_within(&mem, long, &[9]), [10]);
        assert!(d.channels.pending_within(&mem, std::time::Duration::ZERO, &[]).is_empty());
        d.channels.channel_mut(9).unwrap().fault_wait = true;
        assert_eq!(d.channels.pending_within(&mem, long, &[]), [10]);
        let _ = std::fs::remove_file(&path);
    }

    /// 615: the kernel's TSG id from the TSG's internalFlags and the internal TSG of a
    /// bare channel; 610 has neither (its TSG params end before internalFlags).
    #[test]
    fn kernel_tsg_ids_are_carried() {
        let mut reg = Registry::new(classes());
        let off = <Abi as RmAbi>::TSG_PARAMS_OFF_internalFlags;
        let mut tsg = vec![0u8; <Abi as RmAbi>::TSG_PARAMS_SIZE as usize];
        let has = tsg.len() >= off + 4;
        if has {
            // TSG_ID 7, TSG_ID_VALID, GSP_OWNED (g_kernel_channel_group_nvoc.h:123-129).
            tsg[off..off + 4].copy_from_slice(&(7u32 | 1 << 16 | 1 << 17).to_le_bytes());
        }
        let note = reg
            .record_alloc(1, 0x10, 0x30, KEPLER_CHANNEL_GROUP_A, &tsg)
            .unwrap();
        assert_eq!(reg.tsg_id((1, 0x30)), has.then_some(7), "{note}");
        let mut ch = channel_params(3, 0x1000_0000, 0x20_0000, 0);
        let f = <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_internalFlags;
        ch[f..f + 4].copy_from_slice(&(12u32 << 8 | 1 << 24).to_le_bytes());
        let note = reg
            .record_alloc(1, 0x10, 0x40, TURING_CHANNEL_GPFIFO_A, &ch)
            .unwrap();
        assert!(note.contains("internal TSG 12"), "{note}");
        assert_eq!(reg.tsg_id((1, 0x40)), Some(12));
        reg.record_free(1, 0x30);
        assert_eq!(reg.tsg_id((1, 0x30)), None);
    }

    /// The privilege level the guest kernel passes in the channel's internalFlags (1:0):
    /// USER 0, ADMIN 1 (a root process), KERNEL 2 (the guest RM's own channels).
    #[test]
    fn the_channel_privilege_level_is_decoded() {
        let mut reg = Registry::new(classes());
        let f = <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_internalFlags;
        for (chid, level) in [(3u32, 0u32), (4, 1), (5, 2)] {
            let mut ch = channel_params(chid, 0x1000_0000, 0x20_0000 + u64::from(chid) * 0x1000, 0);
            // With the internal TSG id bits set too: the level is bits 1:0 only.
            ch[f..f + 4].copy_from_slice(&(level | 12 << 8 | 1 << 24).to_le_bytes());
            reg.record_alloc(1, 0x10, 0x40 + chid, TURING_CHANNEL_GPFIFO_A, &ch).unwrap();
            assert_eq!(reg.channel(chid).unwrap().alloc_privilege, level);
        }
    }

    #[test]
    fn a_reallocated_channel_gets_a_new_generation() {
        let mut reg = Registry::new(classes());
        let params = channel_params(3, 0x1000_0000, 0x20_0000, 0);
        reg.record_alloc(1, 0x10, 0x40, TURING_CHANNEL_GPFIFO_A, &params)
            .expect("first channel allocation");
        let first = reg.channel(3).expect("first channel").generation;

        reg.record_free(1, 0x40);
        reg.record_alloc(1, 0x10, 0x40, TURING_CHANNEL_GPFIFO_A, &params)
            .expect("identical channel reallocation");
        let second = reg.channel(3).expect("replacement channel").generation;

        assert_eq!(first, 1);
        assert_eq!(second, 2);
        assert_ne!(first, second);
        reg.record_alloc(1, 0x10, 0x40, TURING_CHANNEL_GPFIFO_A, &params)
            .expect("replacement without FREE");
        assert_eq!(reg.channel(3).unwrap().generation, 3);
    }

    #[test]
    fn engine_identity_is_client_scoped_and_tracks_channel_generation() {
        let mut reg = Registry::new(classes());
        let p3 = channel_params(3, 0x1000_0000, 0x20_0000, 0);
        let p4 = channel_params(4, 0x1000_1000, 0x20_1000, 0);
        reg.record_alloc(1, 0x10, 0x40, TURING_CHANNEL_GPFIFO_A, &p3);
        reg.record_alloc(2, 0x10, 0x41, TURING_CHANNEL_GPFIFO_A, &p4);
        reg.record_alloc(1, 0x40, 0x77, 0x5080, &[1, 2]);
        reg.record_alloc(2, 0x41, 0x77, 0xc597, &[3, 4]);

        let one = reg.engine_object(1, 0x77).unwrap();
        let two = reg.engine_object(2, 0x77).unwrap();
        assert_eq!((one.0, one.2, one.3), (3, 0x5080, &[1, 2][..]));
        assert_eq!((two.0, two.2, two.3), (4, 0xc597, &[3, 4][..]));
        assert_ne!(one.1, two.1);
        assert_eq!(reg.engine_owner(1, 0x77), Some((3, one.1)));
        let first_generation = one.1;
        assert_eq!(
            reg.channel(3)
                .unwrap()
                .engine_objects_with_handles()
                .collect::<Vec<_>>(),
            vec![(0x77, 0x5080, &[1, 2][..])]
        );

        reg.record_free(1, 0x40);
        reg.record_alloc(1, 0x10, 0x40, TURING_CHANNEL_GPFIFO_A, &p3);
        reg.record_alloc(1, 0x40, 0x77, 0x5080, &[5]);
        let replacement = reg.engine_object(1, 0x77).unwrap();
        assert_eq!(
            (replacement.0, replacement.2, replacement.3),
            (3, 0x5080, &[5][..])
        );
        assert_ne!(replacement.1, first_generation);
        assert_eq!(reg.engine_object(2, 0x77).unwrap().3, &[3, 4]);
    }

    #[test]
    fn engine_replacement_and_free_remove_exact_owned_identity() {
        let mut reg = Registry::new(classes());
        reg.record_alloc(
            1,
            0x10,
            0x40,
            TURING_CHANNEL_GPFIFO_A,
            &channel_params(3, 0x1000_0000, 0x20_0000, 0),
        );
        reg.record_alloc(
            1,
            0x10,
            0x41,
            TURING_CHANNEL_GPFIFO_A,
            &channel_params(4, 0x1000_1000, 0x20_1000, 0),
        );
        reg.record_alloc(1, 0x40, 0x77, 0x5080, &[1]);
        reg.record_alloc(1, 0x41, 0x77, 0xc597, &[2]);
        assert_eq!(reg.engine_object(1, 0x77).unwrap().0, 4);
        assert!(reg
            .channel(3)
            .unwrap()
            .engine_objects_with_handles()
            .next()
            .is_none());

        reg.record_free(1, 0x77);
        assert!(reg.engine_object(1, 0x77).is_none());
        assert!(reg.channel(4).is_some());
    }

    #[test]
    fn software_object_ids_are_exact_monotonic_and_unknown_history_fails_strict() {
        let mut reg = Registry::new(classes());
        let params = channel_params(3, 0x1000_0000, 0x20_0000, 0);
        reg.record_alloc(1, 0x10, 0x40, TURING_CHANNEL_GPFIFO_A, &params);
        reg.record_alloc(1, 0x40, 0x70, 0x5080, &[]);
        reg.record_alloc(1, 0x40, 0x71, GP100_UVM_SW, &[]);
        assert_eq!(
            reg.channel(3).unwrap().software_objects.get(&1),
            Some(&(0x70, 0x5080))
        );
        assert_eq!(
            reg.channel(3).unwrap().software_objects.get(&2),
            Some(&(0x71, GP100_UVM_SW))
        );
        reg.record_free(1, 0x70);
        reg.record_alloc(1, 0x40, 0x72, 0x5080, &[]);
        assert!(!reg.channel(3).unwrap().software_objects.contains_key(&1));
        assert_eq!(
            reg.channel(3).unwrap().software_objects.get(&3),
            Some(&(0x72, 0x5080))
        );

        reg.record_alloc(1, 0x40, 0x73, 0xdead, &[]);
        reg.record_free(1, 0x73);
        assert!(reg.enable_deferred_management(3).is_err());
        reg.record_free(1, 0x40);
        reg.record_alloc(1, 0x10, 0x40, TURING_CHANNEL_GPFIFO_A, &params);
        reg.record_alloc(1, 0x40, 0x70, 0x5080, &[]);
        assert_eq!(
            reg.channel(3).unwrap().software_objects.get(&1),
            Some(&(0x70, 0x5080))
        );
        assert!(reg.enable_deferred_management(3).is_ok());
    }

    #[test]
    fn freeing_tsg_or_client_removes_owned_engine_identities() {
        let mut reg = Registry::new(classes());
        let mut tsg = vec![0u8; 20];
        tsg[8..12].copy_from_slice(&0x20u32.to_le_bytes());
        reg.record_alloc(1, 0x10, 0x30, KEPLER_CHANNEL_GROUP_A, &tsg);
        reg.record_alloc(
            1,
            0x30,
            0x40,
            TURING_CHANNEL_GPFIFO_A,
            &channel_params(3, 0x1000_0000, 0x20_0000, 0),
        );
        reg.record_alloc(1, 0x40, 0x77, 0x5080, &[]);
        reg.record_free(1, 0x30);
        assert!(reg.channel(3).is_none());
        assert!(reg.engine_object(1, 0x77).is_none());

        reg.record_alloc(
            2,
            0x10,
            0x41,
            TURING_CHANNEL_GPFIFO_A,
            &channel_params(4, 0x1000_1000, 0x20_1000, 0),
        );
        reg.record_alloc(2, 0x41, 0x78, 0x5080, &[]);
        reg.record_free(2, 2);
        assert!(reg.channel(4).is_none());
        assert!(reg.engine_object(2, 0x78).is_none());
    }

    #[test]
    fn acquire_blocks_until_released() {
        let (mut fb, sys, path, root) = world("acquire");
        let mut reg = Registry::new(classes());
        reg.record_alloc(1, 0x10, 0x20, FERMI_VASPACE_A, &[]);
        reg.record_set_page_directory(1, &{
            let mut p = vec![0u8; 32];
            let Target::Fb(r) = root else { unreachable!() };
            p[0..8].copy_from_slice(&r.to_le_bytes());
            p[16..20].copy_from_slice(&0x20u32.to_le_bytes());
            p
        });
        reg.record_alloc(
            1,
            0x10,
            0x40,
            TURING_CHANNEL_GPFIFO_A,
            &channel_params(1, 0x1000_0000, 0x20_0000, 0x20),
        );
        reg.record_alloc(
            1,
            0x10,
            0x41,
            TURING_CHANNEL_GPFIFO_A,
            &channel_params(2, 0x1000_1000, 0x20_1000, 0x20),
        );
        // Channel 1 acquires GPA 0x4000_3000 (VA page 11) >= 1, then releases 9 at page 12.
        let mut a = inc(0, 0x5C, &[0x1000_B000, 0, 1, 0, 3]);
        a.extend(inc(0, 0x5C, &[0x1000_C000, 0, 9, 0, 1]));
        // Channel 2 releases 1 at page 11.
        let b = inc(0, 0x5C, &[0x1000_B000, 0, 1, 0, 1]);
        let put_pb = |gpa: u64, d: &[u32]| {
            let bytes: Vec<u8> = d.iter().flat_map(|x| x.to_le_bytes()).collect();
            assert!(sys.write(gpa, &bytes));
        };
        put_pb(0x4000_0000, &a);
        put_pb(0x4000_0800, &b);
        let entry = |va: u32, len: usize| {
            let mut v = va.to_le_bytes().to_vec();
            v.extend_from_slice(&((len as u32) << 10).to_le_bytes());
            v
        };
        fb.write(0x100000, &entry(0x1000_8000, a.len()));
        fb.write(0x101000, &entry(0x1000_8800, b.len()));
        fb.write(0x20_0000 + USERD_GP_PUT, &1u32.to_le_bytes());
        fb.write(0x20_1000 + USERD_GP_PUT, &1u32.to_le_bytes());
        let mut mem = GpuMem {
            fb: &mut fb,
            sys: &sys,
        };
        let n = reg.doorbell(&mut mem, 1).join("\n");
        assert!(n.contains("channel waits"), "{n}");
        assert_eq!(sys.read_u32(0x4000_4000), Some(0));
        let n = reg.doorbell(&mut mem, 2).join("\n");
        assert_eq!(sys.read_u32(0x4000_3000), Some(1), "{n}");
        assert_eq!(sys.read_u32(0x4000_4000), Some(9), "{n}");
        assert_eq!(mem.read_u32(Target::Fb(0x20_0000 + USERD_GP_GET)), Some(1));
        let _ = std::fs::remove_file(&path);
    }

    /// CUDA's GR channel: VAS through the context share, root set by UVM on its
    /// duplicate of the VAS; a compute subchannel runs the stub.
    #[test]
    fn cuda_gr_channel_with_compute_stub() {
        let (mut fb, sys, path, root) = world("compute");
        let Target::Fb(r) = root else { unreachable!() };
        let mut reg = Registry::new(classes());
        // CUDA's VAS 0x20 in client 1; UVM duplicates it as 0x99 in client 2 and sets
        // the page directory there.
        reg.record_alloc(1, 0x10, 0x20, FERMI_VASPACE_A, &[]);
        assert!(reg.record_dup((2, 0x99), (1, 0x20)).is_some());
        assert!(reg.record_dup((2, 0x98), (1, 0x77)).is_none());
        let note = reg.record_set_page_directory(2, &{
            let mut p = vec![0u8; 32];
            p[0..8].copy_from_slice(&r.to_le_bytes());
            p[16..20].copy_from_slice(&0x99u32.to_le_bytes());
            p
        });
        assert!(note.contains("alias of 0x1/0x20"), "{note}");
        assert_eq!(reg.vas_root((1, 0x20)), Some(root));
        // GR TSG without VAS, a context share naming 0x20, a channel naming the share.
        reg.record_alloc(1, 0x10, 0x30, KEPLER_CHANNEL_GROUP_A, &[0u8; 20]);
        let mut share = vec![0u8; 12];
        share[0..4].copy_from_slice(&0x20u32.to_le_bytes());
        // ASYNC_PREFER_LOWER, assigned 5.
        share[4..8].copy_from_slice(&3u32.to_le_bytes());
        share[8..12].copy_from_slice(&0x8000_0005u32.to_le_bytes());
        reg.record_alloc(1, 0x30, 0x31, FERMI_CONTEXT_SHARE_A, &share);
        let mut cp = channel_params(3, 0x1000_0000, 0x20_0000, 0);
        let o = <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_hContextShare;
        cp[o..o + 4].copy_from_slice(&0x31u32.to_le_bytes());
        reg.record_alloc(1, 0x30, 0x40, TURING_CHANNEL_GPFIFO_A, &cp);
        assert_eq!(reg.channels().next().unwrap().vas, Some((1, 0x20)));
        assert_eq!(reg.channels().next().unwrap().subctx, Some(Subcontext { id: 5, sync: false }));
        assert_eq!(subctx_of(0, 0), Some(Subcontext { id: 0, sync: true }));
        assert_eq!(subctx_of(1, u32::MAX), None, "not assigned");

        // Compute on subchannel 1: I2M of 8 bytes into VA page 9 with its semaphore,
        // a one-word report semaphore with ADD reduction, and a launch.
        let mut pb = inc(1, 0x0, &[0xC5C0]);
        pb.extend(inc(1, 0x180, &[8, 1, 0, 0x1000_9000, 8]));
        pb.extend(inc(1, 0x1DC, &[0, 0x1000_9100, 0x42]));
        pb.extend(inc(1, 0x1B0, &[1 | (2 << 4) | (1 << 12)]));
        // LOAD_INLINE_DATA as a non-incrementing method.
        pb.push((3 << 29) | (2 << 16) | (1 << 13) | (0x1B4 >> 2));
        pb.extend([0xDEAD_BEEF, 0x0123_4567]);
        pb.extend(inc(1, 0x1B00, &[0, 0x1000_9200, 5, (1 << 28) | (1 << 3)]));
        pb.extend(inc(1, 0x244, &[0]));
        pb.extend(inc(1, 0x2B4, &[0x1234]));
        pb.extend(inc(1, 0x2BC, &[1]));
        // An inline QMD launch whose release semaphore (dwords 23-25) must stay unwritten.
        let mut qmd = [0u32; 64];
        (qmd[12], qmd[13], qmd[14]) = (16, 1, 1);
        (qmd[23], qmd[24], qmd[25]) = (0x1000_9300, 0x8000_0000, 6);
        pb.extend(inc(1, 0x318, &[0, 0x0010_0092]));
        pb.extend(inc(1, 0x320, &qmd));
        let bytes: Vec<u8> = pb.iter().flat_map(|d| d.to_le_bytes()).collect();
        assert!(sys.write(0x4000_0000, &bytes));
        assert!(sys.write(0x4000_1200, &3u32.to_le_bytes()));
        let mut gp = 0x1000_8000u32.to_le_bytes().to_vec();
        gp.extend_from_slice(&((pb.len() as u32) << 10).to_le_bytes());
        fb.write(0x100000, &gp);
        fb.write(0x20_0000 + USERD_GP_PUT, &1u32.to_le_bytes());
        let mut mem = GpuMem {
            fb: &mut fb,
            sys: &sys,
        };
        let all = reg.doorbell(&mut mem, 3).join("\n");
        assert_eq!(
            sys.read_u64(0x4000_1000),
            Some(0x0123_4567_DEAD_BEEF),
            "{all}"
        );
        assert_eq!(sys.read_u32(0x4000_1100), Some(0x42), "{all}");
        assert_eq!(sys.read_u32(0x4000_1200), Some(8), "{all}");
        assert!(all.contains("KERNEL LAUNCH NOT EXECUTED"), "{all}");
        assert!(all.contains("compute method 0x244 = 0x0 skipped"), "{all}");
        assert!(
            all.contains("grid 16x1x1; release0 va 0x10009300 payload 0x6"),
            "{all}"
        );
        assert_eq!(sys.read_u32(0x4000_1300), Some(0));
        assert_eq!(reg.channels().next().unwrap().launches_refused, 2);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn reductions() {
        assert_eq!(reduce(6, true, 3, 10), 4);
        assert_eq!(reduce(6, true, 10, 10), 0);
        assert_eq!(reduce(5, true, 3, 10), 13);
        assert_eq!(reduce(7, true, 0, 10), 10);
    }

    /// Run P17: the Windows KMD sends COPY_SERVER_RESERVED_PDES a second time with one
    /// PD1-level table and the empty range 1..0. That call describes a subtree, not a root.
    #[test]
    fn a_lower_level_server_pde_call_keeps_the_vas_root() {
        let mut reg = Registry::new(classes());
        reg.record_alloc(1, 0x80, 0x20, FERMI_VASPACE_A, &[0u8; 56]);
        let pdes = |pa: u64, size: u64, shift: u8, lo: u64, hi: u64| {
            let mut p = vec![0u8; v::PDES_LEVELS + v::PDES_LEVEL_SIZE * v::PDES_MAX_LEVELS];
            let put = |p: &mut Vec<u8>, o: usize, b: &[u8]| p[o..o + b.len()].copy_from_slice(b);
            let l = v::PDES_LEVELS;
            put(&mut p, v::PDES_NUM_LEVELS, &1u32.to_le_bytes());
            put(&mut p, v::PDES_VIRT_ADDR_LO, &lo.to_le_bytes());
            put(&mut p, v::PDES_VIRT_ADDR_HI, &hi.to_le_bytes());
            put(&mut p, l + v::PDES_LEVEL_PHYS_ADDRESS, &pa.to_le_bytes());
            put(&mut p, l + v::PDES_LEVEL_SIZE_FIELD, &size.to_le_bytes());
            put(&mut p, l + v::PDES_LEVEL_APERTURE, &1u32.to_le_bytes());
            p[l + v::PDES_LEVEL_PAGE_SHIFT] = shift;
            p
        };
        let root = pdes(0x3b48_5000, 0x20, 47, 0x1_0000_0000, 0x1_1fff_ffff);
        reg.record_server_reserved_pdes(1, 0x20, &root);
        assert_eq!(reg.vas_root((1, 0x20)), Some(Target::Fb(0x3b48_5000)));
        let note = reg.record_server_reserved_pdes(1, 0x20, &pdes(0x0d3f_0000, 0x1000, 29, 1, 0));
        assert!(note.contains("not a root"), "{note}");
        assert_eq!(reg.vas_root((1, 0x20)), Some(Target::Fb(0x3b48_5000)));
        // A real root replacement (shift 47) is still taken.
        let next = pdes(0x3b49_9000, 0x20, 47, 0x1_0000_0000, 0x1_1fff_ffff);
        reg.record_server_reserved_pdes(1, 0x20, &next);
        assert_eq!(reg.vas_root((1, 0x20)), Some(Target::Fb(0x3b49_9000)));
    }

    /// Fix 2 of run P17 (pdbwatch.rs): a paging channel's `MEM_OP` names the root another
    /// VAS really uses. That VAS's root moved, and the guest still invalidates the former
    /// one: its channels are walked from the wrong root until the guest names the new one.
    #[test]
    fn a_memop_naming_a_former_root_flags_that_vas() {
        let (mut fb, sys, path, root) = world("pdbwatch");
        let mut reg = Registry::new(classes());
        let set_pd = |reg: &mut Registry, vas: u32, pa: u64| {
            let mut p = vec![0u8; 32];
            p[0..8].copy_from_slice(&pa.to_le_bytes());
            p[16..20].copy_from_slice(&vas.to_le_bytes());
            reg.record_set_page_directory(1, &p)
        };
        let Target::Fb(r) = root else { unreachable!() };
        // The paging channel (chid 1) in VAS 0x20, a GR channel (chid 2) in VAS 0x21.
        reg.record_alloc(1, 0x10, 0x20, FERMI_VASPACE_A, &[]);
        set_pd(&mut reg, 0x20, r);
        reg.record_alloc(1, 0x10, 0x21, FERMI_VASPACE_A, &[]);
        let (old, new) = (Target::Fb(0x3b48_5000), Target::Fb(0x0d3f_0000));
        set_pd(&mut reg, 0x21, 0x3b48_5000);
        let paging = channel_params(1, 0x1000_0000, 0x20_0000, 0x20);
        reg.record_alloc(1, 0x10, 0x40, TURING_CHANNEL_GPFIFO_A, &paging);
        let gr = channel_params(2, 0x1000_1000, 0x20_1000, 0x21);
        reg.record_alloc(1, 0x10, 0x41, TURING_CHANNEL_GPFIFO_A, &gr);
        set_pd(&mut reg, 0x21, 0x0d3f_0000);
        assert_eq!(reg.root_mismatch(2), None);
        // MEM_OP A..D: TLB invalidate (OPERATION 9) of PDB ONE 0x3b485000 in vidmem, as the
        // Windows paging channel pushed it in P17 (C 0x3b4852a0).
        let pb = inc(0, 0x28, &[0, 0, 0x3b48_52a0, 9 << 27]);
        let bytes: Vec<u8> = pb.iter().flat_map(|d| d.to_le_bytes()).collect();
        assert!(sys.write(0x4000_0000, &bytes));
        let mut gp = 0x1000_8000u32.to_le_bytes().to_vec();
        gp.extend_from_slice(&((pb.len() as u32) << 10).to_le_bytes());
        fb.write(0x100000, &gp);
        fb.write(0x20_0000 + USERD_GP_PUT, &1u32.to_le_bytes());
        let mut mem = GpuMem {
            fb: &mut fb,
            sys: &sys,
        };
        let all = reg.doorbell(&mut mem, 1).join("\n");
        assert!(all.contains("pdb Fb(994594816)"), "{all}");
        assert_eq!(reg.tlb_invalidates, vec![Some(old)]);
        assert_eq!(reg.root_mismatch(1), None);
        let (vas, m) = reg
            .root_mismatch(2)
            .expect("chid 2 walks a root the guest left");
        assert_eq!((vas, m.named, m.walked, m.count), ((1, 0x21), old, new, 1));
        assert!(reg.pdb_watch_mut().first_report(vas, &m));
        // The guest names the walked root (a register invalidate): released.
        reg.note_guest_invalidate(Some(new));
        assert_eq!(reg.root_mismatch(2), None);
        // The former root named again: flagged again; the VAS's FREE forgets it.
        reg.note_guest_invalidate(Some(old));
        assert!(reg.root_mismatch(2).is_some());
        reg.record_free(1, 0x21);
        assert_eq!(reg.root_mismatch(2), None);
        assert_eq!(reg.pdb_watch().invalidates, 3);
        let _ = std::fs::remove_file(&path);
    }

    /// libnvidia-encode's NVENC channel: a bare channel under the device, no VAS of its
    /// own. Its VAS is the device's default VAS, which the kernel announced to GSP through
    /// a transient GPU_DEVICE-index handle (gpu_vaspace.c:3877-3921) that it then freed.
    #[test]
    fn a_bare_video_channel_runs_in_the_device_default_vas() {
        let mut reg = Registry::new(classes());
        let mut vp = vec![0u8; 56];
        vp[..4].copy_from_slice(&VAS_INDEX_GPU_DEVICE.to_le_bytes());
        reg.record_alloc(1, 0x80, 0xcaf0_0000, FERMI_VASPACE_A, &vp);
        let mut pdes = vec![0u8; 40 + 24 * 6];
        pdes[40..48].copy_from_slice(&0x1_2729_d000u64.to_le_bytes());
        pdes[56..60].copy_from_slice(&1u32.to_le_bytes());
        let note = reg.record_server_reserved_pdes(1, 0xcaf0_0000, &pdes);
        assert!(note.contains("default VAS of device 0x80"), "{note}");
        reg.record_free(1, 0xcaf0_0000);
        // NVENC0 (engineType 0x1b), parent the device, hVASpace 0.
        let mut cp = channel_params(22, 0x1_2007_0000, 0x20_0000, 0);
        let o = <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_engineType;
        cp[o..o + 4].copy_from_slice(&0x1Bu32.to_le_bytes());
        reg.record_alloc(1, 0x80, 0x14, TURING_CHANNEL_GPFIFO_A, &cp)
            .unwrap();
        let ch = reg.channel(22).unwrap().clone();
        assert_eq!(ch.vas, None);
        assert_eq!(reg.vas_key_of(&ch), Some((1, 0x80)));
        assert_eq!(
            reg.vas_root(reg.vas_key_of(&ch).unwrap()),
            Some(Target::Fb(0x1_2729_d000))
        );
        assert_eq!(reg.chid_of(1, 0x14), Some(22));
        // A VAS allocated with index NEW (0) is no device default.
        reg.record_alloc(2, 0x80, 0x21, FERMI_VASPACE_A, &[0u8; 56]);
        let n = reg.record_server_reserved_pdes(2, 0x21, &pdes);
        assert!(!n.contains("default VAS"), "{n}");
        assert_eq!(reg.vas_root((2, 0x80)), None);
    }

    /// The Windows KMD opens one client per channel whose device shares the main client's VA
    /// space (hClientShare): a channel there that names no VAS runs in the share client's
    /// device default VAS.
    #[test]
    fn a_channel_of_a_sharing_client_runs_in_the_share_clients_default_vas() {
        let mut reg = Registry::new(classes());
        let mut vp = vec![0u8; 56];
        vp[..4].copy_from_slice(&VAS_INDEX_GPU_DEVICE.to_le_bytes());
        reg.record_alloc(1, 0x80, 0xcaf0_0000, FERMI_VASPACE_A, &vp);
        let mut pdes = vec![0u8; 40 + 24 * 6];
        pdes[40..48].copy_from_slice(&0x1_2729_d000u64.to_le_bytes());
        pdes[56..60].copy_from_slice(&1u32.to_le_bytes());
        reg.record_server_reserved_pdes(1, 0xcaf0_0000, &pdes);
        reg.record_free(1, 0xcaf0_0000);
        // Client 2's device shares client 1.
        let mut dp = vec![0u8; 56];
        dp[4..8].copy_from_slice(&1u32.to_le_bytes());
        let n = reg
            .record_alloc(2, 2, 0x90, NV01_DEVICE_0_CLASS, &dp)
            .unwrap();
        assert!(n.contains("shares the VA space of client 0x1"), "{n}");
        let mut cp = channel_params(5, 0x1_2007_0000, 0x20_0000, 0);
        let o = <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_engineType;
        cp[o..o + 4].copy_from_slice(&0xBu32.to_le_bytes());
        reg.record_alloc(2, 0x90, 0x14, TURING_CHANNEL_GPFIFO_A, &cp)
            .unwrap();
        let ch = reg.channel(5).unwrap().clone();
        assert_eq!(reg.root_of(&ch), Some(Target::Fb(0x1_2729_d000)));
        assert_eq!(reg.vas_key_of(&ch), Some((1, 0x80)));
        // A device without a share records nothing.
        assert!(reg
            .record_alloc(3, 3, 0x91, NV01_DEVICE_0_CLASS, &[0u8; 56])
            .is_none());
    }

    /// Windows allocates its default VAS with index NEW, selects it explicitly, then opens
    /// per-channel clients whose devices share the main client. The association must select
    /// that VAS even when another rooted VAS makes the old sole-root heuristic ambiguous.
    #[test]
    fn explicit_default_vas_is_live_for_sharing_clients_and_ignores_empty_pdes() {
        let mut reg = Registry::new(classes());
        reg.record_alloc(1, 1, 0x80, NV01_DEVICE_0_CLASS, &[0u8; 56]);

        let mut vas = vec![0u8; 56];
        vas[4..8].copy_from_slice(&5u32.to_le_bytes());
        reg.record_alloc(1, 0x80, 0x21, FERMI_VASPACE_A, &vas);
        reg.record_alloc(1, 0x80, 0x22, FERMI_VASPACE_A, &vas);
        let pdes = |root: u64| {
            let mut p = vec![0u8; v::PDES_LEVELS + v::PDES_LEVEL_SIZE * v::PDES_MAX_LEVELS];
            p[v::PDES_VIRT_ADDR_LO..][..8].copy_from_slice(&0x1_0000_0000u64.to_le_bytes());
            p[v::PDES_VIRT_ADDR_HI..][..8].copy_from_slice(&0x1_3fff_ffffu64.to_le_bytes());
            p[v::PDES_NUM_LEVELS..][..4].copy_from_slice(&1u32.to_le_bytes());
            let l = v::PDES_LEVELS;
            p[l + v::PDES_LEVEL_PHYS_ADDRESS..][..8].copy_from_slice(&root.to_le_bytes());
            p[l + v::PDES_LEVEL_SIZE_FIELD..][..8].copy_from_slice(&0x20u64.to_le_bytes());
            p[l + v::PDES_LEVEL_APERTURE..][..4].copy_from_slice(&1u32.to_le_bytes());
            p
        };
        reg.record_server_reserved_pdes(1, 0x21, &pdes(0x39da_2000));
        reg.record_server_reserved_pdes(1, 0x22, &pdes(0x7abc_0000));
        reg.record_set_default_vaspace(1, 0x80, 0x21).unwrap();

        let mut device = vec![0u8; 56];
        device[4..8].copy_from_slice(&1u32.to_le_bytes());
        reg.record_alloc(2, 2, 0x80, NV01_DEVICE_0_CLASS, &device);
        reg.record_alloc(
            2,
            0x80,
            0x14,
            TURING_CHANNEL_GPFIFO_A,
            &channel_params(14, 0x1_2007_0000, 0x20_0000, 0),
        );
        let ch = reg.channel(14).unwrap().clone();
        assert_eq!(reg.vas_key_of(&ch), Some((1, 0x21)));
        assert_eq!(reg.root_of(&ch), Some(Target::Fb(0x39da_2000)));

        // The mapping is live: replacing the selected VAS's root changes the shared client.
        let newest = pdes(0x4bcd_3000);
        reg.record_server_reserved_pdes(1, 0x21, &newest);
        assert_eq!(reg.root_of(&ch), Some(Target::Fb(0x4bcd_3000)));

        // RM reports no server-owned PDE interval as VA 1..0 with PA 0. This is a sentinel,
        // not a replacement root, and must retain the real PDE block for mirror replay.
        let mut empty = vec![0u8; v::PDES_LEVELS + v::PDES_LEVEL_SIZE * v::PDES_MAX_LEVELS];
        empty[v::PDES_VIRT_ADDR_LO..][..8].copy_from_slice(&1u64.to_le_bytes());
        empty[v::PDES_NUM_LEVELS..][..4].copy_from_slice(&1u32.to_le_bytes());
        let note = reg.record_server_reserved_pdes(1, 0x21, &empty);
        assert!(note.contains("empty server-reserved range"), "{note}");
        assert_eq!(reg.root_of(&ch), Some(Target::Fb(0x4bcd_3000)));
        assert_eq!(reg.vas_replay((1, 0x21)).1, Some(newest.as_slice()));

        // deviceSetDefaultVASpace takes a reference: freeing the public VAS handle keeps it.
        reg.record_free(1, 0x21);
        assert_eq!(reg.vas_key_of(&ch), Some((1, 0x80)));
        assert_eq!(reg.root_of(&ch), Some(Target::Fb(0x4bcd_3000)));
    }

    #[test]
    fn freeing_a_shared_device_clears_its_client_share_before_handle_reuse() {
        let mut reg = Registry::new(classes());
        let mut shared = vec![0u8; 56];
        shared[4..8].copy_from_slice(&1u32.to_le_bytes());
        reg.record_alloc(2, 2, 0x80, NV01_DEVICE_0_CLASS, &shared);
        assert_eq!(reg.client_share.get(&2), Some(&1));

        reg.record_free(2, 0x80);
        assert_eq!(reg.client_share.get(&2), None);
        reg.record_alloc(2, 2, 0x80, NV01_DEVICE_0_CLASS, &[0u8; 56]);
        assert_eq!(reg.client_share.get(&2), None);
        assert_eq!(reg.shared_default_key(2), None);
    }

    /// A falcon engine promotes its context by VA alone (entryCount 0, the top-level
    /// virtAddress and size, falcon/kernel_falcon.c:217-271): recorded, so the shadow
    /// keeps the range out of set A.
    #[test]
    fn a_falcon_context_promote_is_recorded_by_its_va() {
        let mut reg = Registry::new(classes());
        let mut p = vec![0u8; v::PROMOTE_PARAMS_SIZE];
        p[v::PROMOTE_ENGINE_TYPE..][..4].copy_from_slice(&0x1Bu32.to_le_bytes());
        p[v::PROMOTE_H_CHAN_CLIENT..][..4].copy_from_slice(&1u32.to_le_bytes());
        p[v::PROMOTE_H_OBJECT..][..4].copy_from_slice(&0x14u32.to_le_bytes());
        p[v::PROMOTE_VIRT_ADDRESS..][..8].copy_from_slice(&0x1_2002_d000u64.to_le_bytes());
        p[v::PROMOTE_SIZE..][..8].copy_from_slice(&0x1000u64.to_le_bytes());
        let note = reg.record_promote_ctx(&p);
        assert!(
            note.contains("falcon context va 0x12002d000 size 0x1000"),
            "{note}"
        );
        let e = &reg.promoted((1, 0x14)).unwrap()[&PROMOTE_ID_FALCON_CTX];
        assert_eq!((e.virt, e.size), (Some(0x1_2002_d000), 0x1000));
        // A GR promote with entries leaves the top-level VA alone.
        let mut g = vec![0u8; v::PROMOTE_PARAMS_SIZE];
        g[v::PROMOTE_H_CHAN_CLIENT..][..4].copy_from_slice(&1u32.to_le_bytes());
        g[v::PROMOTE_H_OBJECT..][..4].copy_from_slice(&0x15u32.to_le_bytes());
        g[v::PROMOTE_VIRT_ADDRESS..][..8].copy_from_slice(&0x5000u64.to_le_bytes());
        g[v::PROMOTE_ENTRY_COUNT..][..4].copy_from_slice(&1u32.to_le_bytes());
        g[v::PROMOTE_ENTRIES + 8..][..8].copy_from_slice(&0x7000u64.to_le_bytes());
        reg.record_promote_ctx(&g);
        let m = reg.promoted((1, 0x15)).unwrap();
        assert!(!m.contains_key(&PROMOTE_ID_FALCON_CTX));
        assert_eq!(m[&0].virt, Some(0x7000));
    }

    /// Heaven on Windows (C87/C88): the KMD's paging channel remaps with DST_Z and DST_W
    /// NO_WRITE; the constants land in X and Y of every 16-byte element, Z and W keep the
    /// destination's bytes, across chunks and slices.
    #[test]
    fn a_remap_with_no_write_components_keeps_the_destination_bytes() {
        let (mut fb, sys, path, root) = world("ce-remap-nowrite");
        let elements = 10_000u32;
        let len = elements as usize * 16;
        assert!(fb.write(0x300_0000, &vec![0xEE; len + 16]));
        let mut gm = GpuMem {
            fb: &mut fb,
            sys: &sys,
        };
        // COMPONENT_SIZE FOUR, NUM_DST_COMPONENTS FOUR; X CONST_A, Y CONST_B, Z/W NO_WRITE.
        let mut ce = CeState {
            offset_out: (0, 0x300_0000),
            line_length_in: elements,
            remap_const_a: 0x1122_3344,
            remap_const_b: 0x5566_7788,
            remap_components: 0x0303_6654,
            ..Default::default()
        };
        let zero = std::time::Duration::ZERO;
        let mut slices = 0;
        let note = loop {
            match Registry::launch_dma(&mut ce, &mut gm, root, 0x2582, &|| 1, None, zero).unwrap() {
                CeOutcome::Sliced(_) | CeOutcome::OnDevice(_) => slices += 1,
                CeOutcome::Done(note) => break note,
            }
        };
        assert!(slices >= 2, "{slices} slices");
        assert!(note.contains(&format!("ce remap {len} bytes")), "{note}");
        assert!(note.contains("components 0x3036654"), "{note}");
        let mut got = vec![0u8; len + 16];
        assert!(gm.fb.read(0x300_0000, &mut got));
        for (i, e) in got[..len].chunks(16).enumerate() {
            assert_eq!(&e[..4], &[0x44, 0x33, 0x22, 0x11], "X of element {i}");
            assert_eq!(&e[4..8], &[0x88, 0x77, 0x66, 0x55], "Y of element {i}");
            assert_eq!(&e[8..], &[0xEE; 8], "Z/W of element {i} written");
        }
        assert_eq!(&got[len..], &[0xEE; 16], "written past the transfer");
        std::fs::remove_file(path).ok();
    }

    /// A remap copy: source components swizzled (BGRA from RGBA), a constant W, and a
    /// multi-line pitch transfer whose row gaps stay untouched.
    #[test]
    fn a_remap_copy_swizzles_source_components_line_by_line() {
        let (mut fb, sys, path, root) = world("ce-remap-swizzle");
        let (w, h, pitch_in, pitch_out) = (5u32, 3u32, 32u32, 24u32);
        let mut src = vec![0u8; (pitch_in * h) as usize];
        for (i, b) in src.iter_mut().enumerate() {
            *b = i as u8;
        }
        assert!(fb.write(0x100_0000, &src));
        assert!(fb.write(0x200_0000, &vec![0xAB; (pitch_out * h) as usize]));
        let mut gm = GpuMem {
            fb: &mut fb,
            sys: &sys,
        };
        // COMPONENT_SIZE ONE, four source and four destination components:
        // X SRC_Z, Y SRC_Y, Z SRC_X, W CONST_A.
        let mut ce = CeState {
            offset_in: (0, 0x100_0000),
            offset_out: (0, 0x200_0000),
            pitch_in,
            pitch_out,
            line_length_in: w,
            line_count: h,
            remap_const_a: 0xFF,
            remap_components: 0x0330_4012,
            ..Default::default()
        };
        // Physical source and destination, pitch both, remap, multi-line.
        let v = PHYS_COPY | (1 << 10) | (1 << 9);
        let second = std::time::Duration::from_secs(1);
        let note = match Registry::launch_dma(&mut ce, &mut gm, root, v, &|| 1, None, second).unwrap() {
            CeOutcome::Done(note) => note,
            CeOutcome::Sliced(s) | CeOutcome::OnDevice(s) => panic!("sliced: {s}"),
        };
        assert!(note.contains("ce remap 60 bytes"), "{note}");
        let mut got = vec![0u8; (pitch_out * h) as usize];
        assert!(gm.fb.read(0x200_0000, &mut got));
        for y in 0..h as usize {
            let row = &got[y * pitch_out as usize..][..pitch_out as usize];
            for x in 0..w as usize {
                let s = y * pitch_in as usize + 4 * x;
                let want = [s as u8 + 2, s as u8 + 1, s as u8, 0xFF];
                assert_eq!(&row[4 * x..4 * x + 4], &want, "pixel {x},{y}");
            }
            assert_eq!(&row[4 * w as usize..], &[0xAB; 4], "row gap {y} written");
        }
        std::fs::remove_file(path).ok();
    }

    /// The fields of SET_REMAP_COMPONENTS (clc5b5.h:159-206), component sizes and counts
    /// that differ between source and destination, and the selects that are refused.
    #[test]
    fn remap_shapes_follow_the_class() {
        // COMPONENT_SIZE TWO, one source component, two destination components:
        // X SRC_X, Y CONST_B (a 16-bit value widened with a constant half).
        let s = RemapShape::of(0x0101_0050).unwrap();
        assert_eq!((s.comp, s.nsrc, s.ndst), (2, 1, 2));
        assert!(!s.constant() && s.reads_source());
        assert_eq!((s.src_elem(), s.dst_elem()), (2, 4));
        let (out, mask) = s.apply(&[0x01, 0x02, 0x03, 0x04], 2, 0, 0xBBAA);
        assert_eq!(out, [0x01, 0x02, 0xAA, 0xBB, 0x03, 0x04, 0xAA, 0xBB]);
        assert!(mask.iter().all(|&m| m));
        // Constants only: the memset path; components past NUM_DST_COMPONENTS are ignored.
        let m = RemapShape::of(0x0002_7704).unwrap();
        assert!(m.constant() && !m.reads_source());
        // NO_WRITE only: nothing written.
        let n = RemapShape::of(0x0300_6666).unwrap();
        let (_, mask) = n.apply(&[], 3, 0, 0);
        assert!(mask.iter().all(|&m| !m));
        // A source component beyond NUM_SRC_COMPONENTS, and the reserved select 7.
        assert!(RemapShape::of(0x0000_0001).is_err());
        assert!(RemapShape::of(0x0000_0007).is_err());
    }
}
