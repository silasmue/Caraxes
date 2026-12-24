// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Windows of the optional host module leandro_kvm (`LEA_KVM=1`, host-module/leandro_kvm).
//!
//! The guest's stores to a window go from KVM into a ring this process maps, without an exit
//! to the VMM and without the socket. The VMM binds the window to its VM: it gets the open
//! /dev/leandro_kvm as an ioregionfd sub-region of the region (vfio-user.rst,
//! `VFIO_USER_DEVICE_GET_REGION_IO_FDS`). A VMM that does not know it, or a host without the
//! module, leaves every access trapped as before.
//!
//! **Order.** The ring holds the stores in the order KVM took them. An access that still comes
//! through the VMM (the ring was full, another width) was made after everything in the ring, so
//! whoever serves one drains the ring first ([`Window::drain`]); the drain takes one lock, so a
//! store is applied before a later one is looked at, whoever applies it.

use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

pub const ENV: &str = "LEA_KVM";
const NODE: &str = "/dev/leandro_kvm";

// leandro_kvm.h, version 3.
const VERSION: u32 = 3;
/// Up to here a window has a policy per 32-bit register, above it one for all.
pub const REGS_MAX: u64 = 0x4000;
pub const RING: u32 = 4096;
const SETUP: libc::c_ulong = 0x4010_4CE2;
pub const UNBIND: libc::c_ulong = 0x4CE1;
/// A store goes into the ring. Whether the vCPU waits until it is applied is for the
/// sub-region's flag to say.
const POST: u8 = 4;
/// A load is answered from the registers.
const READ: u8 = 1;
/// A store changes the register.
const STORE: u8 = 2;
/// A load is answered from the registers, and it signals the eventfd.
const READ_NOTE: u8 = 1 | 16;
/// The longest wait of a vCPU for one store. The device's thread is there within microseconds
/// unless the host has no CPU for it.
const WAIT_US: u32 = 10_000;

const HEAD: usize = 64;
const TAIL: usize = 128;
const SLEEPING: usize = 192;
/// reads, writes, waits, timeouts, full, wakes
const COUNTERS: usize = 256;
const POLICY: usize = 4096;
const REGS: usize = POLICY + REGS_MAX as usize / 4;
const ENTRIES: usize = REGS + REGS_MAX as usize;
const LEN: usize = ENTRIES + 16 * RING as usize;

#[repr(C)]
struct Setup {
    wake_fd: i32,
    size: u32,
    wait_us: u32,
    reserved: u32,
}

/// `LEA_KVM`: off unless 1.
pub fn requested() -> Result<bool, String> {
    parse(std::env::var(ENV).ok().as_deref())
}

fn parse(v: Option<&str>) -> Result<bool, String> {
    match v.map(str::trim).unwrap_or("") {
        "" | "0" | "off" => Ok(false),
        "1" | "on" => Ok(true),
        v => Err(format!("{ENV}={v:?}: 0 or 1")),
    }
}

#[derive(Default, Debug)]
struct Stats {
    applied: AtomicU64,
    /// Applied by a thread that served something else and found them.
    by_others: AtomicU64,
    longest: AtomicU64,
}

/// One window of guest physical address space.
pub struct Window {
    name: &'static str,
    size: u64,
    /// The open node, shared with the VMM; `None` in a test.
    node: Option<Arc<OwnedFd>>,
    wake: File,
    map: *mut u8,
    /// The next entry to apply. The lock is held while one is applied.
    tail: Mutex<u32>,
    stats: Stats,
}

// SAFETY: the mapping lives as long as the window, and every access to it is atomic.
unsafe impl Send for Window {}
// SAFETY: as above.
unsafe impl Sync for Window {}

impl Window {
    /// Open and set up a window of `size` bytes whose stores all go into the ring.
    pub fn open(name: &'static str, size: u64) -> Result<Arc<Self>, String> {
        let w = Self::open_shut(name, size, None)?;
        w.set_policy(POST);
        Ok(w)
    }

    /// Open and set up a window of `size` bytes (at most [`REGS_MAX`]) whose loads KVM answers
    /// once there is something to answer ([`Self::show`]). Each one signals `wake`.
    pub fn open_loads(name: &'static str, size: u64, wake: File) -> Result<Arc<Self>, String> {
        let w = Self::open_shut(name, size, Some(wake))?;
        w.word(SLEEPING).store(1, Ordering::SeqCst);
        Ok(w)
    }

    /// Open and set up a window of `size` bytes (at most [`REGS_MAX`]) that leaves every access
    /// to the VMM until [`Self::answer`].
    pub fn open_closed(name: &'static str, size: u64) -> Result<Arc<Self>, String> {
        Self::open_shut(name, size, None)
    }

    fn open_shut(name: &'static str, size: u64, wake: Option<File>) -> Result<Arc<Self>, String> {
        let node = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(NODE)
            .map_err(|e| format!("{NODE}: {e}"))?;
        let err = |what: &str| format!("{NODE}: {what}: {}", std::io::Error::last_os_error());
        let mut w = Self::map(name, size, Some(Arc::new(node.into())))?;
        if let Some(e) = wake {
            w.wake = e;
        }
        let found = w.word(0).load(Ordering::Relaxed);
        if found != VERSION {
            return Err(format!("{NODE}: version {found}, this build knows {VERSION}"));
        }
        let s = Setup {
            wake_fd: w.wake.as_raw_fd(),
            size: u32::try_from(size).map_err(|e| e.to_string())?,
            wait_us: WAIT_US,
            reserved: 0,
        };
        // SAFETY: the kernel only reads the struct; the result is checked.
        if unsafe { libc::ioctl(w.fd(), SETUP, &raw const s) } != 0 {
            return Err(err("set up"));
        }
        Ok(Arc::new(w))
    }

    fn map(name: &'static str, size: u64, node: Option<Arc<OwnedFd>>) -> Result<Self, String> {
        // SAFETY: plain syscall, checked below.
        let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if wake < 0 {
            return Err(format!("eventfd: {}", std::io::Error::last_os_error()));
        }
        // SAFETY: a new descriptor nobody else owns.
        let wake = unsafe { File::from_raw_fd(wake) };
        let (fd, anon) = node.as_ref().map_or((-1, libc::MAP_ANONYMOUS), |n| (n.as_raw_fd(), 0));
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        // SAFETY: a new shared mapping of the window's area, checked below.
        let map = unsafe { libc::mmap(std::ptr::null_mut(), LEN, prot, libc::MAP_SHARED | anon, fd, 0) };
        if map == libc::MAP_FAILED {
            return Err(format!("{NODE}: map: {}", std::io::Error::last_os_error()));
        }
        Ok(Window {
            name,
            size,
            node,
            wake,
            map: map.cast(),
            tail: Mutex::new(0),
            stats: Stats::default(),
        })
    }

    fn fd(&self) -> i32 {
        self.node.as_ref().map_or(-1, |n| n.as_raw_fd())
    }

    /// What the VMM binds: the open node and the window's size.
    pub fn node(&self) -> Option<(Arc<OwnedFd>, u64)> {
        self.node.clone().map(|n| (n, self.size))
    }

    fn word(&self, at: usize) -> &AtomicU32 {
        assert!(at % 4 == 0 && at < LEN);
        // SAFETY: inside the mapping and aligned; the kernel and we access it atomically.
        unsafe { &*self.map.add(at).cast() }
    }

    fn long(&self, at: usize) -> &AtomicU64 {
        assert!(at % 8 == 0 && at < LEN);
        // SAFETY: as above.
        unsafe { &*self.map.add(at).cast() }
    }

    fn set_policy(&self, policy: u8) {
        let n = if self.size > REGS_MAX { 1 } else { self.size as usize / 4 };
        for i in 0..n {
            // SAFETY: inside the policy page.
            unsafe { &*self.map.add(POLICY + i).cast::<AtomicU8>() }.store(policy, Ordering::Release);
        }
    }

    /// From here on KVM answers loads, with `bytes` (the window's content).
    pub fn show(&self, bytes: &[u8]) {
        assert!(self.size <= REGS_MAX && bytes.len() as u64 == self.size);
        for (i, b) in bytes.chunks_exact(4).enumerate() {
            let v = u32::from_le_bytes(b.try_into().expect("four bytes"));
            self.word(REGS + 4 * i).store(v, Ordering::Release);
        }
        self.set_policy(READ_NOTE);
    }

    /// From here on KVM answers loads of the registers `loads` with their value and takes stores
    /// to `stores`; a register in both changes with its stores. All else stays with the VMM.
    pub fn answer(&self, loads: &[(u64, u32)], stores: &[u64]) {
        assert!(self.size <= REGS_MAX);
        for &(at, v) in loads {
            self.set(at, v);
        }
        let of = |at: u64| match (loads.iter().any(|l| l.0 == at), stores.contains(&at)) {
            (true, true) => READ | STORE | POST,
            (true, false) => READ,
            _ => POST,
        };
        for at in loads.iter().map(|l| l.0).chain(stores.iter().copied()) {
            // SAFETY: inside the policy page (`set` and the size bound it).
            unsafe { &*self.map.add(POLICY + self.register(at)).cast::<AtomicU8>() }.store(of(at), Ordering::Release);
        }
    }

    /// The index of the register at `at`.
    fn register(&self, at: u64) -> usize {
        assert!(at % 4 == 0 && at < self.size.min(REGS_MAX));
        at as usize / 4
    }

    /// What a load of the register at `at` returns from here on. What was stored before is
    /// visible to a guest that sees `v`.
    pub fn set(&self, at: u64, v: u32) {
        self.word(REGS + 4 * self.register(at)).store(v, Ordering::Release);
    }

    /// Loads, and the stores of [`Self::answer`], go to the VMM again.
    pub fn hide(&self) {
        self.set_policy(0);
    }

    /// How many loads KVM answered. What the guest stored before one of them is in memory
    /// for whoever sees it counted.
    pub fn loads(&self) -> u64 {
        self.long(COUNTERS).load(Ordering::Acquire)
    }

    /// Whether stores wait in the ring.
    pub fn pending(&self) -> bool {
        self.word(HEAD).load(Ordering::Acquire) != self.word(TAIL).load(Ordering::Acquire)
    }

    /// Apply at most `max` stores with `f(offset, bytes)`; how many there were. `own` says
    /// whether the window's own thread asks.
    pub fn drain(&self, max: usize, own: bool, mut f: impl FnMut(u64, &[u8])) -> usize {
        let mut tail = self.tail.lock().unwrap_or_else(PoisonError::into_inner);
        let mut n = 0;
        while n < max && *tail != self.word(HEAD).load(Ordering::Acquire) {
            let e = ENTRIES + 16 * (*tail % RING) as usize;
            let offset = u64::from(self.word(e).load(Ordering::Relaxed));
            let len = u64::from(self.word(e + 4).load(Ordering::Relaxed));
            let value = self.long(e + 8).load(Ordering::Relaxed).to_le_bytes();
            if (1..=8).contains(&len) && offset + len <= self.size {
                f(offset, &value[..len as usize]);
            }
            *tail = tail.wrapping_add(1);
            // A vCPU that waits for this store runs on from here.
            self.word(TAIL).store(*tail, Ordering::Release);
            n += 1;
        }
        self.stats.applied.fetch_add(n as u64, Ordering::Relaxed);
        self.stats.longest.fetch_max(n as u64, Ordering::Relaxed);
        if !own {
            self.stats.by_others.fetch_add(n as u64, Ordering::Relaxed);
        }
        n
    }

    /// The window's own thread: apply stores with `apply` (which returns how many it found),
    /// look for more for `spin` after the last, then sleep until the next.
    pub fn serve(&self, spin: Duration, stop: &AtomicBool, mut apply: impl FnMut() -> usize) {
        let mut last = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            if apply() > 0 {
                last = Instant::now();
                continue;
            }
            if last.elapsed() < spin {
                std::hint::spin_loop();
                continue;
            }
            // Against the module: it moves the head, then looks at the flag.
            self.word(SLEEPING).store(1, Ordering::SeqCst);
            std::sync::atomic::fence(Ordering::SeqCst);
            if !self.pending() {
                let mut p = libc::pollfd { fd: self.wake.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                // SAFETY: one pollfd of ours. A signal or the timeout only means another look.
                unsafe { libc::poll(&mut p, 1, 1000) };
            }
            self.word(SLEEPING).store(0, Ordering::SeqCst);
            let mut count = [0u8; 8];
            let _ = std::io::Read::read(&mut &self.wake, &mut count);
            last = Instant::now();
        }
    }

    /// End the sleep of [`Self::serve`].
    pub fn wake(&self) {
        let _ = std::io::Write::write_all(&mut &self.wake, &1u64.to_ne_bytes());
    }

    pub fn summary(&self) -> String {
        let c = |i: usize| self.long(COUNTERS + 8 * i).load(Ordering::Relaxed);
        let s = |a: &AtomicU64| a.load(Ordering::Relaxed);
        format!(
            "leandro_kvm {}: {} load(s) answered in KVM; {} store(s) taken in KVM, {} applied ({} by a thread that served another access, at most {} in one go), {} waited for ({} timed out), {} wake-up(s), {} found the ring full",
            self.name,
            c(0),
            c(1),
            s(&self.stats.applied),
            s(&self.stats.by_others),
            s(&self.stats.longest),
            c(2),
            c(3),
            c(5),
            c(4)
        )
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        if self.node.is_some() {
            // The VMM has the node open too: take the window off its VM, which it pins.
            // SAFETY: the request has no argument.
            unsafe { libc::ioctl(self.fd(), UNBIND) };
        }
        // SAFETY: the mapping is ours and nothing refers to it any more.
        unsafe { libc::munmap(self.map.cast(), LEN) };
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A window without the module: [`put`] plays KVM's part.
    pub(crate) fn window(size: u64) -> Window {
        Window::map("test", size, None).unwrap()
    }

    /// What the module does for a load of register `i`: its value if KVM answers it.
    pub(crate) fn load(w: &Window, i: usize) -> Option<u32> {
        // SAFETY: inside the policy page.
        let p = unsafe { &*w.map.add(POLICY + i).cast::<AtomicU8>() }.load(Ordering::Acquire);
        if p & 1 == 0 {
            return None;
        }
        let v = w.word(REGS + 4 * i).load(Ordering::Acquire);
        w.long(COUNTERS).fetch_add(1, Ordering::SeqCst);
        if p & 16 != 0 && w.word(SLEEPING).load(Ordering::SeqCst) != 0 {
            w.wake();
        }
        Some(v)
    }

    /// What the module does for a store it takes; false when the ring is full.
    pub(crate) fn put(w: &Window, offset: u32, data: &[u8]) -> bool {
        let head = w.word(HEAD).load(Ordering::Relaxed);
        if head.wrapping_sub(w.word(TAIL).load(Ordering::Acquire)) >= RING {
            return false;
        }
        let e = ENTRIES + 16 * (head % RING) as usize;
        let mut v = [0u8; 8];
        v[..data.len()].copy_from_slice(data);
        w.word(e).store(offset, Ordering::Relaxed);
        w.word(e + 4).store(data.len() as u32, Ordering::Relaxed);
        w.long(e + 8).store(u64::from_le_bytes(v), Ordering::Relaxed);
        w.word(HEAD).store(head.wrapping_add(1), Ordering::SeqCst);
        std::sync::atomic::fence(Ordering::SeqCst);
        if w.word(SLEEPING).load(Ordering::SeqCst) != 0 {
            std::io::Write::write_all(&mut &w.wake, &1u64.to_ne_bytes()).unwrap();
        }
        true
    }

    #[test]
    fn the_layout_is_the_modules() {
        let h = include_str!("../../../host-module/leandro_kvm/leandro_kvm.h");
        for line in [
            "#define LKVM_VERSION 3",
            "#define LKVM_REGS_MAX 0x4000",
            "#define LKVM_RING 4096",
            "#define LKVM_WAIT_MAX_US 10000",
            "	LKVM_READ = 1,",
            "	LKVM_STORE = 2,",
            "	LKVM_POST = 4,",
            "	LKVM_NOTE = 16,",
            "	__u64 reads, writes, waits, timeouts, full, wakes;",
            "#define LKVM_SETUP _IOW('L', 0xE2, struct lkvm_setup)",
            "#define LKVM_UNBIND _IO('L', 0xE1)",
        ] {
            assert!(h.contains(line), "{line}");
        }
        assert_eq!((std::mem::size_of::<Setup>(), ENTRIES, LEN), (16, 0x6000, 0x1_6000));
        assert_eq!(parse(None), Ok(false));
        assert_eq!(parse(Some("1")), Ok(true));
        assert!(parse(Some("yes")).is_err());
    }

    #[test]
    fn loads_are_answered_while_there_is_something_to_show() {
        let w = window(0x1000);
        w.word(SLEEPING).store(1, Ordering::SeqCst);
        assert_eq!(load(&w, 0), None, "nothing shown yet");
        let mut page = vec![0u8; 0x1000];
        page[..4].copy_from_slice(&7u32.to_le_bytes());
        page[0xFFC..].copy_from_slice(&9u32.to_le_bytes());
        w.show(&page);
        assert_eq!((load(&w, 0), load(&w, 0x3FF), load(&w, 1)), (Some(7), Some(9), Some(0)));
        assert_eq!(w.loads(), 3);
        let mut count = [0u8; 8];
        std::io::Read::read_exact(&mut &w.wake, &mut count).unwrap();
        assert_eq!(u64::from_ne_bytes(count), 3, "each load signals");
        w.hide();
        assert_eq!((load(&w, 0), w.loads()), (None, 3));
    }

    #[test]
    fn single_registers_are_answered() {
        let w = window(0x1000);
        let policy = |at: u64| unsafe { &*w.map.add(POLICY + at as usize / 4).cast::<AtomicU8>() }.load(Ordering::Acquire);
        w.answer(&[(0x94, 5), (0xC80, 7)], &[0xC00, 0x94]);
        assert_eq!((load(&w, 0x94 / 4), load(&w, 0xC80 / 4), load(&w, 0xC00 / 4)), (Some(5), Some(7), None));
        assert_eq!((policy(0x94), policy(0xC80), policy(0xC00), policy(0xC04)), (READ | STORE | POST, READ, POST, 0));
        w.set(0xC80, 8);
        assert_eq!(load(&w, 0xC80 / 4), Some(8));
        w.hide();
        assert_eq!((load(&w, 0xC80 / 4), policy(0xC00)), (None, 0));
    }

    #[test]
    fn stores_come_in_order_whoever_drains() {
        let w = window(0x1000);
        let mut seen = Vec::new();
        // Past the end of the ring, and past the wrap of the counters.
        *w.tail.lock().unwrap() = u32::MAX - 2;
        w.word(TAIL).store(u32::MAX - 2, Ordering::Relaxed);
        w.word(HEAD).store(u32::MAX - 2, Ordering::Relaxed);
        for i in 0..RING + 5 {
            assert_eq!(put(&w, (i * 4) % 0x1000, &i.to_le_bytes()), i < RING);
        }
        assert_eq!(w.drain(10, true, |o, d| seen.push((o, d.to_vec()))), 10);
        assert!(w.pending());
        assert_eq!(w.drain(usize::MAX, false, |o, d| seen.push((o, d.to_vec()))), RING as usize - 10);
        assert!(!w.pending());
        for (i, (o, d)) in seen.iter().enumerate() {
            assert_eq!((*o, d.as_slice()), ((i as u64 * 4) % 0x1000, &(i as u32).to_le_bytes()[..]));
        }
        // Widths; an entry that makes no sense is dropped.
        seen.clear();
        assert!(put(&w, 0xFF8, &[1, 2, 3, 4, 5, 6, 7, 8]) && put(&w, 5, &[9]) && put(&w, 0xFFC, &[0; 8]));
        assert_eq!(w.drain(usize::MAX, true, |o, d| seen.push((o, d.to_vec()))), 3);
        assert_eq!(seen, [(0xFF8, vec![1, 2, 3, 4, 5, 6, 7, 8]), (5, vec![9])]);
    }

    /// No store is lost between the thread's last look and its sleep.
    #[test]
    fn the_thread_sleeps_and_wakes() {
        let w = window(0x1000);
        let (stop, sum) = (AtomicBool::new(false), AtomicU64::new(0));
        std::thread::scope(|s| {
            s.spawn(|| {
                w.serve(Duration::from_micros(20), &stop, || {
                    w.drain(64, true, |_, d| {
                        sum.fetch_add(u64::from(d[0]), Ordering::Relaxed);
                    })
                })
            });
            let t0 = Instant::now();
            for i in 0..2000u32 {
                while !put(&w, 0, &[1]) {
                    std::hint::spin_loop();
                }
                if i % 100 == 0 {
                    std::thread::sleep(Duration::from_micros(200));
                }
                // As a vCPU that waits: far below the thread's own timeout of a second.
                while w.pending() {
                    assert!(t0.elapsed() < Duration::from_secs(20));
                    std::thread::yield_now();
                }
            }
            stop.store(true, Ordering::Relaxed);
            put(&w, 0, &[0]);
        });
        assert_eq!(sum.load(Ordering::Relaxed), 2000);
    }
}
