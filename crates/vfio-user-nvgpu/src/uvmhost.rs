// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The device's side of `/dev/leandro_uvm` (host-module/leandro_uvm): the page faults of the
//! guest's CUDA channels (`LEA_UVM=1`, off by default; needs `LEA_OWN_TABLES=1`).
//!
//! A VA space of the guest's nvidia-uvm stands on the host as one with replayable faults and page
//! tables of ours (owntables.rs [`crate::owntables::Tables::external`]). The host RM manages
//! nothing in it, so the module binds each channel's context buffers to VAs we choose. An access
//! to a page that is not there waits on the card, and the module reports it here. Then
//! (mirror.rs `uvm_faults`):
//!
//! 1. The guest's tables have the page: the shadow was behind. It is synced and the fault
//!    acknowledged; the guest never hears of it.
//! 2. They do not: the fault goes into the guest's replayable fault buffer (uvm.rs), and its
//!    nvidia-uvm maps the page. The replay it pushes then syncs the shadow and acknowledges every
//!    fault it was given.
//!
//! A replay of our own is not needed: the host's nvidia-uvm replays until the access succeeds.

use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use nvrm_abi::sys;

use crate::hostmem::HostMemory;
use crate::owntables::Tables;

/// `LEA_UVM=1`: managed memory for the guest's CUDA programs.
pub const ENV: &str = "LEA_UVM";
pub const DEVICE: &str = "/dev/leandro_uvm";
pub const HOST_UVM: &str = "/dev/nvidia-uvm";

/// The module stops a channel whose fault stays open this long. The guest's driver answers in well
/// under a millisecond, unless its CPUs are stopped or it writes the page out to disk.
const TIMEOUT_MS: u32 = 10_000;

const RESOURCES: usize = 14;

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
#[derive(Default, Clone, Copy, Debug)]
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
    resource: [Resource; RESOURCES],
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
    va: [u64; RESOURCES],
    rm_status: u32,
    reserved: u32,
}

#[repr(C)]
struct Repaired {
    id: u32,
    pad: u32,
    gpu_ns: u64,
}

#[repr(C)]
struct Stop {
    channel: u32,
    immediate: u32,
}

/// What became of a session.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stats {
    pub faults: u64,
    pub repeats: u64,
    pub dropped: u64,
    pub late: u64,
    pub missed: u64,
    pub open: u32,
    pub timeouts: u32,
}

/// A fault the module reports (`struct luvm_fault`), open until [`Session::ack`].
#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault {
    pub id: u32,
    /// The module's name of the channel ([`Bound::id`]).
    pub channel: u32,
    pub va: u64,
    pub gpu_ns: u64,
    pub host_ns: u64,
    /// `UvmFaultType`: PDE, PTE, atomic, write, read; more is fatal.
    pub kind: u8,
    /// `UvmFaultAccessType`: prefetch, read, write, weak atomic, atomic.
    pub access: u8,
    pub flags: u8,
    pub gpc: u8,
    pub client: u16,
    pub veid: u16,
    pub repeats: u32,
    pub accesses: u32,
}

pub const KIND_FATAL: u8 = 5;
pub const F_REPLAYABLE: u8 = 1;
pub const F_PHYSICAL: u8 = 2;
pub const F_HUB: u8 = 4;

const fn ioc(dir: u64, nr: u64, size: usize) -> u64 {
    dir << 30 | (size as u64) << 16 | (b'L' as u64) << 8 | nr
}
/// All of them, for the seccomp filter: `cmd & IOCTL_MASK == IOCTL_VALUE` (confine.rs).
pub const IOCTL_MASK: u32 = 0xFFF0;
pub const IOCTL_VALUE: u32 = ATTACH as u32 & IOCTL_MASK;

const ATTACH: u64 = ioc(3, 0xF0, size_of::<Attach>());
const RETAIN: u64 = ioc(3, 0xF1, size_of::<Retain>());
const PTES: u64 = ioc(3, 0xF2, size_of::<Ptes>());
const BIND: u64 = ioc(3, 0xF3, size_of::<Bind>());
const STOP: u64 = ioc(1, 0xF4, size_of::<Stop>());
const RELEASE: u64 = ioc(1, 0xF5, 4);
const ACK: u64 = ioc(1, 0xF6, 4);
const STATS: u64 = ioc(2, 0xF7, size_of::<Stats>());
const REPAIRED: u64 = ioc(1, 0xF8, size_of::<Repaired>());

pub const UVM_INITIALIZE: u64 = 0x3000_0001;
/// Without it nvidia-uvm would answer a fault at any address of this process from its memory.
const UVM_INIT_FLAGS_DISABLE_HMM: u64 = 1;
pub const UVM_REGISTER_GPU: u64 = 37;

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

/// `CLOCK_MONOTONIC`, as [`Fault::host_ns`].
pub fn now_ns() -> u64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: a valid timespec to fill.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

fn ioctl<T>(f: &File, cmd: u64, arg: &mut T) -> std::io::Result<()> {
    // SAFETY: `T` is the plain-data block of `cmd`, whose size is part of the LUVM numbers.
    if unsafe { libc::ioctl(f.as_raw_fd(), cmd as _, arg as *mut T) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// `what`, with the RM's status where the RM refused.
fn refused(what: &str, e: std::io::Error, rm_status: u32) -> String {
    match rm_status {
        0 => format!("{what}: {e}"),
        s => format!("{what}: status {s:#x}"),
    }
}

/// How soon the thread looks after faults a ring took from it (boot/faults.rs).
pub const TAKEN: std::time::Duration = std::time::Duration::from_micros(200);

/// What all sessions of the device share: the host's nvidia-uvm with this GPU, which is what turns
/// the fault buffer on, and the eventfd of new faults.
pub struct Machine {
    uuid: [u8; 16],
    uvm: File,
    event: OwnedFd,
    /// Something other than a fault asked for the thread ([`Self::wake`]).
    asked: AtomicBool,
    /// Never upgraded: a session is closed where its owner lets go of it.
    sessions: Mutex<Vec<(i32, Weak<Session>)>>,
}

impl Machine {
    /// Before the process gives up its rights to open files (confine.rs).
    pub fn open(hm: &HostMemory) -> Result<Arc<Self>, String> {
        drop(open_module()?);
        let mut gid = sys::NV2080_CTRL_GPU_GET_GID_INFO_PARAMS { flags: 2, ..Default::default() };
        // SAFETY: a plain-data parameter struct viewed as bytes.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut((&mut gid as *mut sys::NV2080_CTRL_GPU_GET_GID_INFO_PARAMS).cast::<u8>(), size_of_val(&gid))
        };
        let st = hm.control(hm.subdevice(), sys::NV2080_CTRL_CMD_GPU_GET_GID_INFO, bytes);
        if st != sys::NV_OK || gid.length != 16 {
            return Err(format!("GPU_GET_GID_INFO: status {st:#x}, {} bytes", gid.length));
        }
        let mut uuid = [0; 16];
        uuid.copy_from_slice(&gid.data[..16]);
        let uvm = OpenOptions::new().read(true).write(true).open(HOST_UVM).map_err(|e| format!("{HOST_UVM}: {e}"))?;
        let mut i = UvmInitialize { flags: UVM_INIT_FLAGS_DISABLE_HMM, rm_status: 0 };
        ioctl(&uvm, UVM_INITIALIZE, &mut i).map_err(|e| format!("UVM_INITIALIZE: {e}"))?;
        if i.rm_status != 0 {
            return Err(format!("UVM_INITIALIZE: status {:#x}", i.rm_status));
        }
        let mut r = UvmRegisterGpu {
            gpu_uuid: uuid,
            numa_enabled: 0,
            numa_node_id: -1,
            rm_ctrl_fd: -1,
            h_client: 0,
            h_smc_part_ref: 0,
            rm_status: 0,
        };
        ioctl(&uvm, UVM_REGISTER_GPU, &mut r).map_err(|e| format!("UVM_REGISTER_GPU: {e}"))?;
        if r.rm_status != 0 {
            return Err(format!("UVM_REGISTER_GPU: status {:#x}", r.rm_status));
        }
        // SAFETY: a plain syscall; the result is checked before it is owned.
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(format!("eventfd: {}", std::io::Error::last_os_error()));
        }
        // SAFETY: `fd` is new and owned by nobody else.
        Ok(Arc::new(Machine { uuid, uvm, event: unsafe { OwnedFd::from_raw_fd(fd) }, asked: AtomicBool::new(false), sessions: Mutex::default() }))
    }

    /// Attach the VA space `vas` of `hm`'s client; its page directory is set already.
    pub fn attach(self: &Arc<Self>, hm: &HostMemory, vas: u32) -> Result<Arc<Session>, String> {
        let f = open_module()?;
        let mut a = Attach {
            gpu_uuid: self.uuid,
            h_client: hm.root(),
            h_vaspace: vas,
            uvm_fd: self.uvm.as_raw_fd(),
            event_fd: self.event.as_raw_fd(),
            timeout_ms: TIMEOUT_MS,
            ..Default::default()
        };
        let r = hm.privilege().with_admin(|| ioctl(&f, ATTACH, &mut a)).map_err(|e| format!("LUVM_ATTACH: {e:#}"))?;
        r.map_err(|e| refused("LUVM_ATTACH", e, a.rm_status))?;
        let session = Arc::new(Session { f, _machine: self.clone() });
        let mut all = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        all.retain(|(_, s)| s.strong_count() > 0);
        all.push((session.f.as_raw_fd(), Arc::downgrade(&session)));
        Ok(session)
    }

    /// Whether there is something to do after [`Self::wait`]: a fault nobody has read yet, or
    /// what [`Self::wake`] was for.
    pub fn waiting(&self) -> bool {
        if self.asked.load(Ordering::Acquire) {
            return true;
        }
        let all = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let open = all.iter().filter(|(_, s)| s.strong_count() > 0);
        let mut p: Vec<_> = open.map(|(fd, _)| libc::pollfd { fd: *fd, events: libc::POLLIN, revents: 0 }).collect();
        // SAFETY: `p` holds exactly that many pollfds. One closed meanwhile only makes the caller
        // look for nothing.
        unsafe { libc::poll(p.as_mut_ptr(), p.len() as _, 0) > 0 }
    }

    /// Before a look at everything: what is asked for from here on is new.
    pub fn looking(&self) {
        self.asked.store(false, Ordering::Release);
    }

    /// Sleep until a session has a fault, at most `ms`. Whether there is one.
    pub fn wait(&self, longest: std::time::Duration) -> bool {
        let t = libc::timespec { tv_sec: longest.as_secs() as _, tv_nsec: longest.subsec_nanos() as _ };
        let mut p = libc::pollfd { fd: self.event.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let mut count = 0u64;
        // SAFETY: one valid pollfd, and an 8-byte buffer for the eventfd's count.
        unsafe {
            if libc::ppoll(&mut p, 1, &t, std::ptr::null()) <= 0 {
                return false;
            }
            libc::read(p.fd, (&mut count as *mut u64).cast(), 8);
        }
        true
    }

    /// Have [`Self::wait`] return, although there may be no new fault.
    pub fn wake(&self) {
        self.asked.store(true, Ordering::Release);
        let one = 1u64;
        // SAFETY: an 8-byte buffer, as an eventfd takes it.
        unsafe { libc::write(self.event.as_raw_fd(), (&one as *const u64).cast(), 8) };
    }
}

fn open_module() -> Result<File, String> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(DEVICE)
        .map_err(|e| format!("{DEVICE}: {e} (is host-module/leandro_uvm loaded?)"))
}

/// One VA space with its channels and faults. Closing it stops what is left of them, so it goes
/// before the page tables do.
pub struct Session {
    f: File,
    _machine: Arc<Machine>,
}

impl Session {
    /// The faults that are new since the last call.
    pub fn faults(&self) -> Result<Vec<Fault>, String> {
        let mut out = Vec::new();
        loop {
            let mut buf = [Fault::default(); 64];
            // SAFETY: `buf` is plain data of exactly this size.
            let n = unsafe { libc::read(self.f.as_raw_fd(), buf.as_mut_ptr().cast(), size_of_val(&buf)) };
            if n < 0 {
                let e = std::io::Error::last_os_error();
                return match e.kind() {
                    std::io::ErrorKind::WouldBlock => Ok(out),
                    std::io::ErrorKind::Interrupted => continue,
                    _ => Err(format!("read of the faults: {e}")),
                };
            }
            let n = n as usize / size_of::<Fault>();
            out.extend_from_slice(&buf[..n]);
            if n < buf.len() {
                return Ok(out);
            }
        }
    }

    /// Fault `id` was repaired before `gpu_ns` of the GPU's clock: what older accesses there still
    /// report is not a new fault, an access after it is.
    pub fn repaired(&self, id: u32, gpu_ns: u64) -> Result<(), String> {
        ioctl(&self.f, REPAIRED, &mut Repaired { id, pad: 0, gpu_ns }).map_err(|e| format!("LUVM_REPAIRED: {e}"))
    }

    /// Fault `id` is not to be repaired: another access there is a new fault.
    pub fn ack(&self, id: u32) -> Result<(), String> {
        ioctl(&self.f, ACK, &mut { id }).map_err(|e| format!("LUVM_ACK: {e}"))
    }

    /// Preempt channel `id` and disable it for good.
    pub fn stop(&self, id: u32) -> Result<(), String> {
        ioctl(&self.f, STOP, &mut Stop { channel: id, immediate: 1 }).map_err(|e| format!("LUVM_STOP: {e}"))
    }

    /// Let go of a channel, before the RM frees it.
    pub fn release(&self, id: u32) -> Result<(), String> {
        ioctl(&self.f, RELEASE, &mut { id }).map_err(|e| format!("LUVM_RELEASE: {e}"))
    }

    pub fn stats(&self) -> Stats {
        let mut s = Stats::default();
        let _ = ioctl(&self.f, STATS, &mut s);
        s
    }
}

/// A context buffer in our tables, shared by the channels of a TSG.
struct Context {
    /// The host's TSG id and the RM's id of the buffer.
    key: (u32, u32),
    va: u64,
    users: u32,
}

/// The session of a shadow VA space and what it maps for its channels; the shadow worker's.
pub struct Space {
    pub session: Arc<Session>,
    contexts: Vec<Context>,
    /// Each channel's buffers.
    channels: std::collections::BTreeMap<u32, Vec<(u32, u32)>>,
}

/// A bound channel: it can be scheduled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bound {
    /// The module's name for it.
    pub id: u32,
    /// What `CLEAR_FAULTED` takes.
    pub clear_faulted_token: u32,
}

impl Space {
    pub fn new(session: Arc<Session>) -> Self {
        Space { session, contexts: Vec::new(), channels: Default::default() }
    }

    /// Map the context buffers of host channel `h_channel` and tell the RM where they are. The
    /// channel has its engine object and is not scheduled yet.
    pub fn bind(&mut self, hm: &mut HostMemory, tables: &mut Tables, h_channel: u32) -> Result<(Bound, String), String> {
        let mut r = Retain { h_channel, ..Default::default() };
        ioctl(&self.session.f, RETAIN, &mut r).map_err(|e| refused("LUVM_RETAIN", e, r.rm_status))?;
        let id = r.channel;
        self.channels.insert(id, Vec::new());
        let bound = self.bind_retained(hm, tables, &r);
        if bound.is_err() {
            let _ = self.session.release(id);
            self.unmap(hm, tables, id);
        }
        bound
    }

    fn bind_retained(&mut self, hm: &mut HostMemory, tables: &mut Tables, r: &Retain) -> Result<(Bound, String), String> {
        let mut b = Bind { channel: r.channel, count: r.resources, ..Default::default() };
        let resources = r.resource.get(..r.resources as usize).ok_or("LUVM_RETAIN: too many context buffers")?;
        let mut mapped = 0;
        for (i, res) in resources.iter().enumerate() {
            let key = (r.tsg, res.rm_id);
            b.va[i] = match self.contexts.iter_mut().find(|c| c.key == key) {
                Some(c) => {
                    c.users += 1;
                    c.va
                }
                None => {
                    let va = tables
                        .place_context(res.size, res.align)
                        .ok_or_else(|| format!("no room for a context buffer of {:#x} bytes", res.size))?;
                    // Kept from here on, so that an error below frees it.
                    self.contexts.push(Context { key, va, users: 1 });
                    mapped += res.size;
                    va
                }
            };
            self.channels.entry(r.channel).or_default().push(key);
            if self.contexts.iter().any(|c| c.key == key && c.users == 1) {
                self.map(hm, tables, r.channel, i as u32, res, b.va[i])?;
            }
        }
        tables.commit(hm)?;
        ioctl(&self.session.f, BIND, &mut b).map_err(|e| refused("LUVM_BIND", e, b.rm_status))?;
        Ok((
            Bound { id: r.channel, clear_faulted_token: r.clear_faulted_token },
            format!(
                "host channel {}:{} (engine {}, TSG {}, VEID {}) has {} context buffer(s), {} KiB of them mapped now",
                r.runlist, r.chid, r.engine, r.tsg, r.subctx as i32, r.resources, mapped >> 10
            ),
        ))
    }

    /// Write the RM's PTEs of context buffer `i` of channel `id` at `va`.
    fn map(&self, hm: &mut HostMemory, tables: &mut Tables, id: u32, i: u32, res: &Resource, va: u64) -> Result<(), String> {
        let page = u64::from(res.page_size);
        let mut n = 0u64;
        loop {
            let mut buf = vec![0u64; 8192];
            let mut a = Ptes {
                channel: id,
                resource: i,
                offset: n * page,
                ptes: buf.as_mut_ptr() as u64,
                bytes: size_of_val(&buf[..]) as u32,
                ..Default::default()
            };
            ioctl(&self.session.f, PTES, &mut a).map_err(|e| refused("LUVM_PTES", e, a.rm_status))?;
            let words = a.count as usize * a.pte_size as usize / 8;
            let ptes = buf.get(..words).filter(|p| !p.is_empty()).ok_or("LUVM_PTES makes no progress")?;
            n += tables.map_context(hm, va, page, n, ptes).map_err(|st| format!("context buffer {i}: status {st:#x}"))?;
            if a.remaining == 0 {
                break;
            }
        }
        if n * page != res.size {
            return Err(format!("context buffer {i}: {n} PTEs for {:#x} bytes", res.size));
        }
        Ok(())
    }

    /// Unmap what only channel `id` used. The RM has freed the channel.
    pub fn unmap(&mut self, hm: &mut HostMemory, tables: &mut Tables, id: u32) {
        for key in self.channels.remove(&id).unwrap_or_default() {
            let Some(i) = self.contexts.iter().position(|c| c.key == key) else { continue };
            self.contexts[i].users -= 1;
            if self.contexts[i].users == 0 {
                let _ = tables.free_context(hm, self.contexts.swap_remove(i).va);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_blocks_have_the_modules_sizes() {
        // leandro_uvm.h, whose own assertions compare them with nvidia-uvm's.
        assert_eq!(size_of::<Attach>(), 48);
        assert_eq!(size_of::<Resource>(), 32);
        assert_eq!(size_of::<Retain>(), 56 + 14 * 32);
        assert_eq!(size_of::<Ptes>(), 48);
        assert_eq!(size_of::<Bind>(), 16 + 14 * 8);
        assert_eq!(size_of::<Stats>(), 48);
        assert_eq!(size_of::<Fault>(), 48);
    }
}
