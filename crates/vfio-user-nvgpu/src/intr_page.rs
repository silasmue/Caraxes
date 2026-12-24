// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The interrupt page (on with host execution, docs/caraxes/intr-page.md).
//!
//! BAR0 page 0 (`NV_PMC`: boot constants and the latched `NV_PMC_INTR_EN_SET/CLEAR`) and
//! the page of the VF CPU interrupt tree are offered to the client as sparse mmap areas of
//! region 0, backed by a memfd. The guest then reads and writes them as memory, without a
//! trap. The device keeps the tree's page current and learns the guest's stores by
//! polling: the doorbell reactor (poll.rs) calls [`PageHook`] on every loop iteration,
//! which compares the watched words with what the device wrote there last and applies
//! the difference with the semantics of the trapped path (`intr.rs` `IntrTree`).
//!
//! A memory word cannot report a store of the value it already holds, so every register
//! the guest writes shows a value the guest never stores: `TAG` (bit 31, no interrupt
//! vector, checked at start) in the leaves and in `TOP_EN_SET`, 0 in the clear registers,
//! `TRIGGER_IDLE` in the trigger. `LEAF_EN_SET` shows the exact mask (the guest reads and
//! caches it, intr_tu102.c:250-270); a store of that same mask is a no-op anyway.
//!
//! Exact mode: when the VMM maps the tree page read-only (Cloud Hypervisor's
//! `x_readonly_mmap_areas`) or not at all, the guest's stores to it trap. The first such
//! store switches the page to the registers' own values (turing/tu102/dev_vm.h:31-67: a
//! leaf shows its pending bits, `LEAF_EN_SET`/`LEAF_EN_CLEAR` both read the enable mask,
//! `TOP_EN_SET`/`TOP_EN_CLEAR` both the top enables, the write-only `LEAF_TRIGGER` 0, the
//! enables start at their reset value 0) and applies every store as it arrives
//! ([`IntrPage::write`]); no tag, no scan for stores. Reads stay memory. The Windows KMD
//! needs this: with the tag in every leaf it reset the GSP three times (windows-findings.md
//! P37 arm 2).

use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::intr::{
    IntrShared, LEAF, LEAF_EN_CLEAR, LEAF_EN_SET, LEAF_TRIGGER, LEAVES, TOP, TOP_EN_CLEAR,
    TOP_EN_SET,
};

/// The page granularity of the sparse areas (the host's; checked at start).
pub const PAGE: u64 = 4096;
/// Shown in every leaf and in `TOP_EN_SET`; the guest never stores it.
pub const TAG: u32 = 1 << 31;
/// Shown in `LEAF_TRIGGER`: vector field 0xfff, no vector.
pub const TRIGGER_IDLE: u32 = 0xFFFF_FFFF;
/// The top-level subtrees that exist: two leaves each.
const SUBTREES: u32 = (1 << (LEAVES / 2)) - 1;
/// How often (reactor iterations) the spin loop runs the slow checks.
const TICK_ITERATIONS: u32 = 1024;
/// Page-0 offsets of the boot constants (bar0.rs).
const BOOT_OFFSETS: [u64; 3] = [
    crate::bar0::NV_PMC_BOOT_0,
    crate::bar0::NV_PMC_BOOT_1,
    crate::bar0::NV_PMC_BOOT_42,
];

/// The page's settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// Hybrid: the longest blocking wait (ms).
    pub sleep_ms: i32,
    /// The watchdog period; `None` turns it off.
    pub retrigger: Option<Duration>,
    /// The tagged display answers the guest's MSI re-arm ([`TAGGED_REARM_ENV`]).
    pub tagged_rearm: bool,
    /// The display page drops its marker once the guest's window acks trap
    /// (display/fe_page.rs `SINGLE_ACK_ENV`).
    pub display_single_ack: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            sleep_ms: 1,
            retrigger: Some(Duration::from_millis(10)),
            tagged_rearm: false,
            display_single_ack: false,
        }
    }
}

/// The page is on with host execution (every production launcher's `CARAXES_INTR_PAGE=1`
/// until 2026-09-30) and off without: pure emulation keeps the trapped interrupt tree.
pub fn requested(host_exec: bool) -> Option<Config> {
    host_exec.then(Config::default)
}

/// The direct completion (docs/caraxes/launch-path.md): a raise from the host's event
/// thread folds the vector into the page and writes the MSI on that thread, instead of
/// waking the reactor to do it (one hop and, for a blocked reactor, one scheduler wake-up
/// less). Needs the page, and is on with it unless `0`.
pub const DIRECT_ENV: &str = "CARAXES_INTR_DIRECT";

/// `CARAXES_INTR_DIRECT`: whether raises complete directly, by default with the page
/// (`page_on`); an explicit `1` without the page is refused rather than ignored.
pub fn direct_requested(v: Option<&str>, page_on: bool) -> Result<bool, String> {
    match v.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(page_on),
        v => switch_requested(DIRECT_ENV, v, page_on),
    }
}

/// The MSI re-arm with the tagged display (docs/vfio/intr-page.md §4): the device sends the
/// MSI of a vector the guest left pending at the guest's re-arm, as the card and the exact
/// display do, instead of up to one watchdog period later. Needs the page.
pub const TAGGED_REARM_ENV: &str = "CARAXES_INTR_TAGGED_REARM";

/// `CARAXES_INTR_TAGGED_REARM`, as [`direct_requested`].
pub fn tagged_rearm_requested(v: Option<&str>, page_on: bool) -> Result<bool, String> {
    switch_requested(TAGGED_REARM_ENV, v, page_on)
}

fn switch_requested(name: &str, v: Option<&str>, page_on: bool) -> Result<bool, String> {
    match v.map(str::trim).filter(|v| !v.is_empty()).unwrap_or("0") {
        "0" | "off" => Ok(false),
        "1" | "on" if page_on => Ok(true),
        "1" | "on" => Err(format!("{name}=1 needs the interrupt page (--host-exec)")),
        v => Err(format!("{name}={v:?}: 0 or 1")),
    }
}

/// The watched words of the tree page: index -> offset within the tree.
const W_LEAF: usize = 0;
const W_EN_SET: usize = LEAVES;
const W_EN_CLEAR: usize = 2 * LEAVES;
const W_TOP: usize = 3 * LEAVES;
const W_TOP_EN_SET: usize = W_TOP + 1;
const W_TOP_EN_CLEAR: usize = W_TOP + 2;
const W_TRIGGER: usize = W_TOP + 3;
const WATCHED: usize = W_TRIGGER + 1;

fn watched_offset(i: usize) -> u64 {
    match i {
        i if i < W_EN_SET => LEAF + 4 * i as u64,
        i if i < W_EN_CLEAR => LEAF_EN_SET + 4 * (i - W_EN_SET) as u64,
        i if i < W_TOP => LEAF_EN_CLEAR + 4 * (i - W_EN_CLEAR) as u64,
        W_TOP => TOP,
        W_TOP_EN_SET => TOP_EN_SET,
        W_TOP_EN_CLEAR => TOP_EN_CLEAR,
        _ => LEAF_TRIGGER,
    }
}

/// The inverse of `watched_offset` for an aligned word in the tree page.
fn watched_index(off: u64) -> Option<usize> {
    if off & 3 != 0 {
        return None;
    }
    match off {
        o if (LEAF..LEAF + 4 * LEAVES as u64).contains(&o) => Some(W_LEAF + ((o - LEAF) / 4) as usize),
        o if (LEAF_EN_SET..LEAF_EN_SET + 4 * LEAVES as u64).contains(&o) => {
            Some(W_EN_SET + ((o - LEAF_EN_SET) / 4) as usize)
        }
        o if (LEAF_EN_CLEAR..LEAF_EN_CLEAR + 4 * LEAVES as u64).contains(&o) => {
            Some(W_EN_CLEAR + ((o - LEAF_EN_CLEAR) / 4) as usize)
        }
        TOP => Some(W_TOP),
        TOP_EN_SET => Some(W_TOP_EN_SET),
        TOP_EN_CLEAR => Some(W_TOP_EN_CLEAR),
        LEAF_TRIGGER => Some(W_TRIGGER),
        _ => None,
    }
}

/// A new memory file of `size` bytes (sparse) for pages of BAR0.
fn memory_file(name: &std::ffi::CStr, size: u64, flags: libc::c_uint) -> Result<OwnedFd, String> {
    // SAFETY: a plain syscall with a NUL-terminated name; checked.
    let raw = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | flags) };
    if raw < 0 {
        return Err(format!("memfd_create: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: a new descriptor that nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    // SAFETY: plain syscall on our fd.
    if unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) } < 0 {
        return Err(format!("ftruncate: {}", std::io::Error::last_os_error()));
    }
    Ok(fd)
}

/// With these nobody can map the file writable, write to it, change its size or take the
/// seals back (memfd_create(2), fcntl(2) "File Sealing"). `FUTURE_WRITE`, not `WRITE`: the
/// mappings made before it, the device's own, still write.
const RO_SEALS: libc::c_int =
    libc::F_SEAL_FUTURE_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;

/// The pages the guest may only read: their file and the device's mappings of them.
struct ReadOnlyPages {
    fd: OwnedFd,
    maps: Vec<(u64, Arc<Mapping>)>,
}

impl ReadOnlyPages {
    fn new_file(size: u64) -> Result<OwnedFd, String> {
        memory_file(c"caraxes-bar0-ro", size, libc::MFD_ALLOW_SEALING)
    }

    fn seal(fd: &OwnedFd) -> Result<(), String> {
        // SAFETY: plain syscall on our fd.
        let seals = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS) };
        // SAFETY: as above.
        if seals != RO_SEALS
            && unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, RO_SEALS) } < 0
        {
            return Err(format!(
                "seal the read-only BAR0 pages: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }
}

/// One mapped page of the memfd, as 1024 words the guest also writes (also the display
/// front-end page, display/fe_page.rs).
pub(crate) struct Mapping {
    ptr: NonNull<AtomicU32>,
}

// SAFETY: the mapping is shared memory accessed only through atomics; it lives as long as
// the `Mapping` (unmapped in Drop).
unsafe impl Send for Mapping {}
// SAFETY: as above.
unsafe impl Sync for Mapping {}

impl Mapping {
    pub(crate) fn new(fd: RawFd, offset: u64) -> std::io::Result<Self> {
        // SAFETY: a fresh shared mapping of an fd we own; checked before use.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                PAGE as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                offset as libc::off_t,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Mapping {
            ptr: NonNull::new(p.cast()).expect("mmap returned a non-null address"),
        })
    }

    /// Show the page at `offset` of `fd` instead, at the same address.
    fn replace(&self, fd: RawFd, offset: u64) -> std::io::Result<()> {
        // SAFETY: exactly the page of this mapping is replaced, by one with the same
        // access; an atomic access of `word` finds the old page or the new one.
        let p = unsafe {
            libc::mmap(
                self.ptr.as_ptr().cast(),
                PAGE as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_FIXED,
                fd,
                offset as libc::off_t,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// The word at byte offset `off` (dword-aligned, below `PAGE`).
    pub(crate) fn word(&self, off: u64) -> &AtomicU32 {
        assert!(off < PAGE && off % 4 == 0);
        // SAFETY: in bounds of the page mapped in `new`; AtomicU32 has u32's layout.
        unsafe { &*self.ptr.as_ptr().add((off / 4) as usize) }
    }

    /// The qword at byte offset `off` (qword-aligned, below `PAGE`): one store of it is
    /// one store for a reader of either half (the usermode page's clock, um_page.rs).
    pub(crate) fn qword(&self, off: u64) -> &std::sync::atomic::AtomicU64 {
        assert!(off < PAGE && off % 8 == 0);
        // SAFETY: in bounds and 8-aligned (the mapping is page-aligned); AtomicU64 has
        // u64's layout.
        unsafe { &*self.ptr.as_ptr().cast::<std::sync::atomic::AtomicU64>().add((off / 8) as usize) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: the mapping made in `new`.
        unsafe { libc::munmap(self.ptr.as_ptr().cast(), PAGE as usize) };
    }
}

/// The trapped path's model of the tree (`IntrTree`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Model {
    pub leaf: [u32; LEAVES],
    pub leaf_en: [u32; LEAVES],
    pub top_en: u32,
}

impl Model {
    /// Pending subtrees, as `IntrTree::top`.
    pub fn top(&self) -> u32 {
        let mut t = 0;
        for s in 0..LEAVES / 2 {
            if (self.leaf[2 * s] & self.leaf_en[2 * s])
                | (self.leaf[2 * s + 1] & self.leaf_en[2 * s + 1])
                != 0
            {
                t |= 1 << s;
            }
        }
        t
    }

    /// The word the page shows for watched word `i`; `exact`: the register's own value
    /// (the stores trap), else the tagged display a store can be told from.
    fn display(&self, i: usize, exact: bool) -> u32 {
        let tag = if exact { 0 } else { TAG };
        match i {
            i if i < W_EN_SET => self.leaf[i] | tag,
            i if i < W_EN_CLEAR => self.leaf_en[i - W_EN_SET],
            i if i < W_TOP && exact => self.leaf_en[i - W_EN_CLEAR],
            i if i < W_TOP => 0,
            W_TOP => self.top(),
            W_TOP_EN_SET => (self.top_en & SUBTREES) | tag,
            W_TOP_EN_CLEAR if exact => self.top_en & SUBTREES,
            W_TOP_EN_CLEAR => 0,
            _ if exact => 0,
            _ => TRIGGER_IDLE,
        }
    }
}

/// Inconsistencies, each logged once.
#[derive(Clone, Copy, Debug)]
#[repr(usize)]
enum Odd {
    TopStore,
    TagInLeaf,
    TagInEnable,
    BadTrigger,
    BootStore,
    TreeHole,
    ExactStore,
}

const ODD_NAMES: [&str; 7] = [
    "a store to the read-only TOP register (restored)",
    "a leaf store with the tag bit 31 (bit ignored)",
    "a LEAF_EN_SET store with the tag bit 31 (bit ignored)",
    "a LEAF_TRIGGER store outside the 256 vectors or at a tag bit (ignored)",
    "a store to a boot constant in page 0 (restored)",
    "a store to a word of the tree that is no register (restored to 0)",
    "a store to the tree page in exact mode that did not trap (the page is writable; restored)",
];

struct State {
    model: Model,
    /// The leaf enables of the kernel table (`enable_vectors`), kept across a reset.
    table_en: [u32; LEAVES],
    /// Vectors raised again while still pending (coalesced, as `IntrShared::raise` does
    /// while the guest has not looked): the ack that clears them pends them anew.
    again: [u32; LEAVES],
    /// When an enabled vector was last seen pending with no ack or MSI since (watchdog).
    stale_since: Option<Instant>,
    /// When the watchdog last wrote an MSI with no ack since ([`Stats::watchdog_served`]).
    watchdog_at: Option<Instant>,
    /// Tagged display: guest re-arms with an enabled vector pending and no ack or other MSI
    /// since the first of them, and how long the next MSI waits ([`IntrPage::rearm_tagged`]).
    unserviced: u32,
    retry: Option<Duration>,
    /// Tagged display: vectors the guest has cleared in `LEAF_EN_CLEAR` with no enabling
    /// store seen since. The page shows them enabled all the same ([`IntrPage::scan`]); only
    /// the re-arm and the watchdog's count ask ([`State::unmasked`]).
    leaf_masked: [u32; LEAVES],
    logged: u32,
    /// Trapped stores traced since the last reset or the switch to exact mode (the first
    /// [`STORES_TRACED`] of each, for a driver's (re-)initialisation).
    stores_traced: u32,
    /// The host engines' non-stall vectors ([`IntrPage::set_hint_vectors`]).
    hint: [u32; LEAVES],
    /// Guest MSI re-arm writes for pending host hints only, with no ack of one
    /// of them since ([`IntrPage::rearm`]).
    hint_rearms: u32,
    /// Host hints withdrawn from a handler that does not service them: their raises are
    /// dropped until the guest acknowledges or enables them, a reset, or [`HINT_MUTE`].
    muted: [u32; LEAVES],
    muted_since: Option<Instant>,
    withdrawals_logged: u32,
}

impl State {
    /// Whether a vector is pending that the guest has masked neither at its leaf nor at the
    /// top, as far as the tagged display can tell.
    fn unmasked(&self) -> bool {
        let m = &self.model;
        (0..LEAVES).any(|i| {
            m.leaf[i] & m.leaf_en[i] & !self.leaf_masked[i] != 0 && m.top_en & (1 << (i / 2)) != 0
        })
    }
}

/// Trapped stores traced after each reset (and after the switch to exact mode).
const STORES_TRACED: u32 = 256;

/// The tagged display's wait after a re-arm that found the vector unserviced a second time,
/// doubled at each further one up to the watchdog's period ([`IntrPage::rearm_tagged`]).
const REARM_RETRY: Duration = Duration::from_millis(1);

/// An ack this soon after a watchdog MSI counts as the interrupt the watchdog delivered late.
const WATCHDOG_SERVED: Duration = Duration::from_millis(1);

/// Re-arms of pending host hints without an ack after which the handler counts as not
/// servicing them ([`IntrPage::rearm`]). A handler that services a vector acknowledges it
/// at its first pass; C74 and C78 re-armed 16-19 million times without one.
const HINT_REARMS: u32 = 256;

/// How long withdrawn host hints stay muted without a sign from the guest.
const HINT_MUTE: Duration = Duration::from_secs(1);

/// Counters for the exit summary.
#[derive(Default)]
pub struct Stats {
    pub scans: AtomicU64,
    pub acks: AtomicU64,
    pub en_set: AtomicU64,
    pub en_clear: AtomicU64,
    pub top_en_set: AtomicU64,
    pub top_en_clear: AtomicU64,
    pub triggers: AtomicU64,
    pub raised: AtomicU64,
    pub coalesced: AtomicU64,
    pub again: AtomicU64,
    pub msi_raise: AtomicU64,
    pub msi_edge: AtomicU64,
    /// SET attempts with pending leaf bits but no top-enabled pending subtree.
    pub msi_edge_top_masked: AtomicU64,
    pub msi_watchdog: AtomicU64,
    /// Watchdog MSIs the guest acknowledged a vector for within [`WATCHDOG_SERVED`]: it had
    /// been waiting for them. The others found a guest that was busy or not servicing.
    pub watchdog_served: AtomicU64,
    /// Watchdog MSIs with the tagged display while the guest had masked every pending vector
    /// ([`State::unmasked`]): repeats the card would not send, nothing was late.
    pub watchdog_masked: AtomicU64,
    pub msi_refused: AtomicU64,
    pub cas_retries: AtomicU64,
    /// Guest MSI re-arm writes (`NV_XVE_CYA_2`) taken without the device mutex, and the
    /// MSIs they sent (at most one per coalesced eventfd wake).
    pub rearms: AtomicU64,
    pub msi_rearm: AtomicU64,
    /// Tagged display: MSIs sent [`State::retry`] after a re-arm that found the vector
    /// unserviced again.
    pub msi_retry: AtomicU64,
    /// Host hints withdrawn at a re-arm, and their raises dropped while muted.
    pub withdrawn: AtomicU64,
    pub muted_raises: AtomicU64,
    /// Trapped accesses of the two pages served without the device mutex.
    pub routed: AtomicU64,
    pub odd: [AtomicU64; 7],
    pub slow_ns_max: AtomicU64,
}

fn bump(a: &AtomicU64) {
    a.fetch_add(1, Ordering::Relaxed);
}

/// What one scan did (tests and the hook).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scan {
    /// The page or the raised vectors had news.
    pub work: bool,
    /// The MSI eventfd was written.
    pub msi: bool,
}

/// Zero is the existing backend-owned tree. PREPARE retires that owner; there
/// is deliberately no transition back to it within this backend process.
const REMOTE_GENERIC: u8 = 0;
const REMOTE_PREPARED: u8 = 1;
const REMOTE_ACTIVE: u8 = 2;
const REMOTE_CLOSED: u8 = 3;

struct RemoteExport {
    phase: u8,
    producer: Option<vfio_user::local_irq::QueueProducer>,
    epoch: u64,
    msi_enabled: bool,
}

/// The two pages, their model and the counters.
pub struct IntrPage {
    fd: OwnedFd,
    /// The pages the guest may only read ([`IntrPage::map_ro_page`]).
    ro: Mutex<Option<ReadOnlyPages>>,
    size: u64,
    tree_base: u64,
    pmc: Mapping,
    tree: Mapping,
    boot: [(u64, u32); 3],
    config: Config,
    shared: Arc<IntrShared>,
    state: Mutex<State>,
    /// The display values last written, for the lock-free comparison.
    expected: [AtomicU32; WATCHED],
    /// The guest's stores to the tree page trap: exact mode (module doc).
    exact: AtomicBool,
    /// The reactor polls another page the guest stores to without a trap ([`PageHook`]).
    others_polled: AtomicBool,
    remote_phase: AtomicU8,
    /// One serialization point for full pending-bitset drains and controls.
    remote: Mutex<RemoteExport>,
    pub stats: Stats,
}

impl IntrPage {
    /// A memfd of `bar0_size` bytes (sparse) with page 0 and the tree page (`tree_base`,
    /// page-aligned) mapped, the boot constants in place, the displays written.
    pub fn create(
        bar0_size: u64,
        tree_base: u64,
        identity: crate::chip::BootIdentity,
        shared: Arc<IntrShared>,
        config: Config,
    ) -> Result<Arc<Self>, String> {
        // SAFETY: sysconf has no preconditions.
        let host_page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if host_page != PAGE as libc::c_long {
            return Err(format!("host page size {host_page}, the areas need {PAGE}"));
        }
        if tree_base % PAGE != 0 || tree_base == 0 || tree_base + PAGE > bar0_size {
            return Err(format!(
                "interrupt tree at BAR0 {tree_base:#x}: not a page of its own within BAR0 ({bar0_size:#x})"
            ));
        }
        let fd = memory_file(c"caraxes-bar0-intr", bar0_size, 0)?;
        let pmc = Mapping::new(fd.as_raw_fd(), 0).map_err(|e| format!("mmap page 0: {e}"))?;
        let tree = Mapping::new(fd.as_raw_fd(), tree_base)
            .map_err(|e| format!("mmap page {tree_base:#x}: {e}"))?;
        let page = IntrPage {
            fd,
            ro: Mutex::new(None),
            size: bar0_size,
            tree_base,
            pmc,
            tree,
            boot: [
                (BOOT_OFFSETS[0], identity.boot_0),
                (BOOT_OFFSETS[1], identity.boot_1),
                (BOOT_OFFSETS[2], identity.boot_42),
            ],
            config,
            shared,
            state: Mutex::new(State {
                model: Model::default(),
                table_en: [0; LEAVES],
                again: [0; LEAVES],
                stale_since: None,
                watchdog_at: None,
                unserviced: 0,
                retry: None,
                leaf_masked: [0; LEAVES],
                logged: 0,
                stores_traced: 0,
                hint: [0; LEAVES],
                hint_rearms: 0,
                muted: [0; LEAVES],
                muted_since: None,
                withdrawals_logged: 0,
            }),
            expected: std::array::from_fn(|_| AtomicU32::new(0)),
            exact: AtomicBool::new(false),
            others_polled: AtomicBool::new(false),
            remote_phase: AtomicU8::new(REMOTE_GENERIC),
            remote: Mutex::new(RemoteExport { phase: REMOTE_GENERIC, producer: None, epoch: 0, msi_enabled: false }),
            stats: Stats::default(),
        };
        page.reset();
        Ok(Arc::new(page))
    }

    pub fn config(&self) -> Config {
        self.config
    }

    /// The descriptor for region 0 (`ServerRegion::mmap_fd`).
    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// The memfd's size (region 0's size).
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The sparse areas of region 0: (offset, size), file offset = region offset.
    pub fn areas(&self) -> [(u64, u64); 2] {
        [(0, PAGE), (self.tree_base, PAGE)]
    }

    /// Map one more page of the memfd (the display front-end page, display/fe_page.rs):
    /// `off` page-aligned, inside BAR0 and neither of the two pages.
    pub(crate) fn map_page(&self, off: u64) -> Result<Mapping, String> {
        self.check_free(off)?;
        Mapping::new(self.fd.as_raw_fd(), off).map_err(|e| format!("mmap page {off:#x}: {e}"))
    }

    fn check_free(&self, off: u64) -> Result<(), String> {
        if off % PAGE != 0 || off + PAGE > self.size || self.covers(off) {
            return Err(format!(
                "BAR0 {off:#x}: not a free page of its own within BAR0 ({:#x})",
                self.size
            ));
        }
        Ok(())
    }

    /// Map a page the guest may only read, as [`Self::map_page`] does but from a file of
    /// its own, where the page also lies at its BAR0 offset. That file leaves the device
    /// sealed ([`Self::seal_ro`]): a VMM that asks for a writable mapping gets an error,
    /// never a page its guest could change.
    pub(crate) fn map_ro_page(&self, off: u64) -> Result<Arc<Mapping>, String> {
        self.check_free(off)?;
        let mut ro = self.ro.lock().unwrap_or_else(PoisonError::into_inner);
        let pages = match ro.take() {
            Some(pages) => pages,
            None => ReadOnlyPages { fd: ReadOnlyPages::new_file(self.size)?, maps: Vec::new() },
        };
        let pages = ro.insert(pages);
        let map = Mapping::new(pages.fd.as_raw_fd(), off)
            .map_err(|e| format!("mmap read-only page {off:#x}: {e}"))?;
        let map = Arc::new(map);
        pages.maps.push((off, map.clone()));
        Ok(map)
    }

    /// The descriptor of the read-only pages for the VMM, sealed: no page can be added
    /// after this.
    pub fn seal_ro(&self) -> Result<RawFd, String> {
        let ro = self.ro.lock().unwrap_or_else(PoisonError::into_inner);
        let fd = &ro.as_ref().ok_or("no read-only BAR0 page")?.fd;
        ReadOnlyPages::seal(fd)?;
        Ok(fd.as_raw_fd())
    }

    /// A new file for the read-only pages, all zero, before the next client connects: the
    /// last one may keep its mapping, and must not see another guest's display in it. The
    /// device's mappings move to the new file, and the descriptor keeps the number the
    /// region table names. An error leaves some pages in the old file; the caller ends the
    /// session.
    pub(crate) fn renew_ro(&self) -> Result<(), String> {
        let ro = self.ro.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(pages) = ro.as_ref() else {
            return Ok(());
        };
        let new = ReadOnlyPages::new_file(self.size)?;
        for (off, map) in &pages.maps {
            map.replace(new.as_raw_fd(), *off)
                .map_err(|e| format!("remap read-only page {off:#x}: {e}"))?;
        }
        ReadOnlyPages::seal(&new)?;
        // SAFETY: plain syscall on two of our fds; `new` is closed after it.
        if unsafe { libc::dup3(new.as_raw_fd(), pages.fd.as_raw_fd(), libc::O_CLOEXEC) } < 0 {
            return Err(format!("dup3: {}", std::io::Error::last_os_error()));
        }
        Ok(())
    }

    /// The RM's MSI re-arm (`kbifRearmMSI_GM107`, kernel_bif_gm107.c:129-150: a write of
    /// `NV_PCFG` + `NV_XVE_CYA_2`, "HW only looks at the offset", at the end of every
    /// interrupt service): the card sends its MSI again while an enabled interrupt is still
    /// pending. Exact mode does that; the tagged display with [`TAGGED_REARM_ENV`]
    /// ([`Self::rearm_tagged`]), else it leaves the retrigger to its watchdog. Needs no
    /// device mutex (docs/caraxes/display-own-clock.md §2.4).
    ///
    /// Host hints ([`Self::set_hint_vectors`]): the card raises an engine's non-stall vector
    /// only for its own driver's work, while the host engines' non-stall events the device
    /// forwards come for every client of the host GPU (C78: 128,200 of 129,504 with no
    /// guest work waiting). A handler in its reset path neither acknowledges nor masks
    /// them but re-arms, and the re-arm's MSI then livelocks the vCPU (C74, C78: 16-19
    /// million MSIs, the Windows KMD's config save before its FLR never finished). When the
    /// MSI would be for pending host hints only and the guest re-armed [`HINT_REARMS`]
    /// times without acknowledging one, they are withdrawn and muted.
    pub fn rearm(&self) -> bool {
        self.rearm_count(1)
    }

    /// One coalesced exact-mode eventfd wake: count every guest write toward the host-hint
    /// storm guard, but make only one MSI decision. Zero is no work; both counters saturate
    /// without iterating over the write count. The trapped path uses `rearm`, with count 1.
    pub fn rearm_count(&self, writes: u64) -> bool {
        if self.remote_owned() {
            self.remote_violation();
            return false;
        }
        if writes == 0 {
            return false;
        }
        let _ = self.stats.rearms.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            Some(n.saturating_add(writes))
        });
        if !self.exact() {
            return self.config.tagged_rearm && self.rearm_tagged(Instant::now());
        }
        let mut st = self.lock();
        if st.model.top() & st.model.top_en == 0 {
            return false;
        }
        let live: [u32; LEAVES] = std::array::from_fn(|i| {
            if st.model.top_en & (1 << (i / 2)) != 0 {
                st.model.leaf[i] & st.model.leaf_en[i]
            } else {
                0
            }
        });
        if (0..LEAVES).all(|i| live[i] & !st.hint[i] == 0) {
            st.hint_rearms = st.hint_rearms
                .saturating_add(writes.min(u64::from(HINT_REARMS)) as u32)
                .min(HINT_REARMS);
            if st.hint_rearms >= HINT_REARMS {
                self.withdraw(&mut st, live);
                return false;
            }
        }
        drop(st);
        std::sync::atomic::fence(Ordering::SeqCst);
        let msi = self.shared.signal_msi();
        bump(if msi {
            &self.stats.msi_rearm
        } else {
            &self.stats.msi_refused
        });
        msi
    }

    /// Whether the page takes the guest's MSI re-arm in place of the device model. The
    /// model's own tree (`IntrTree`) has no enables while the page is attached, so it never
    /// has an MSI of its own to send at the re-arm.
    pub fn takes_rearm(&self) -> bool {
        self.exact() || self.config.tagged_rearm
    }

    /// The re-arm with the tagged display. The guest leaves an enabled vector pending when
    /// its handler could not take the RM lock (the release enables the interrupts before it
    /// frees the lock, locks.c `_rmGpuLocksRelease`, so the MSI of that store can come too
    /// early), or when it acknowledged two vectors of one leaf between two scans (the page
    /// keeps the last store). It services the vector at the next MSI, so the first re-arm
    /// that finds one sends it at once.
    ///
    /// The guest's masks are seen late here, so unlike the card's a re-arm's MSI can reach
    /// a handler that has them set and only re-arms again. Further re-arms without an ack
    /// or another MSI in between therefore wait for [`Self::tick`]: [`REARM_RETRY`] doubled
    /// each time up to the watchdog's period. That also bounds a handler that never
    /// services the vector (the exact display's `withdraw`) to the watchdog's rate.
    fn rearm_tagged(&self, now: Instant) -> bool {
        // The acks the guest stored before the re-arm, and what they pend again.
        if self.scan().msi {
            return true;
        }
        let mut st = self.lock();
        if !st.unmasked() {
            return false;
        }
        st.unserviced = st.unserviced.saturating_add(1);
        if st.unserviced > 1 {
            if st.retry.is_none() {
                let wait = REARM_RETRY * (1 << (st.unserviced - 2).min(8));
                st.retry = Some(self.config.retrigger.map_or(wait, |p| wait.min(p)));
                st.stale_since = Some(now);
            }
            return false;
        }
        st.stale_since = None;
        drop(st);
        std::sync::atomic::fence(Ordering::SeqCst);
        let msi = self.shared.signal_msi();
        bump(if msi {
            &self.stats.msi_rearm
        } else {
            &self.stats.msi_refused
        });
        msi
    }

    /// The guest acknowledged a vector (`acked`) or an MSI went out for a raise or a store:
    /// the watchdog and the re-arm's retries start over.
    fn progress(&self, st: &mut State, acked: bool) {
        st.stale_since = None;
        st.unserviced = 0;
        st.retry = None;
        if acked && st.watchdog_at.take().is_some_and(|t| t.elapsed() < WATCHDOG_SERVED) {
            bump(&self.stats.watchdog_served);
        }
    }

    /// The host engines' non-stall vectors (mirror.rs `hint_vectors`): notifications the
    /// device forwards from the host, which [`Self::rearm`] may withdraw.
    pub fn set_hint_vectors(&self, vectors: &[u32]) {
        let mut st = self.lock();
        if self.remote_owned() {
            self.remote_scan_locked();
        }
        let before = st.hint;
        st.hint = [0; LEAVES];
        for &v in vectors.iter().filter(|&&v| v < 256) {
            st.hint[(v / 32) as usize] |= 1 << (v % 32);
        }
        if self.remote_owned() {
            let remote = self.remote.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(producer) = &remote.producer {
                if st.hint == before {
                    return;
                }
                if remote.phase == REMOTE_PREPARED {
                    producer.terminal();
                    return;
                }
                match producer.reserve() {
                    Ok(reservation) => {
                        if reservation.publish(vfio_user::local_irq::RecordKind::Hints(st.hint)).is_err() {
                            producer.terminal();
                        }
                    }
                    Err(_) => producer.terminal(),
                }
            }
        }
    }

    /// Withdraw the pending host hints `live` (the state lock held) and mute their raises.
    fn withdraw(&self, st: &mut State, live: [u32; LEAVES]) {
        let before = (st.model.top(), st.model.top_en, st.model.leaf, st.model.leaf_en);
        for (i, &bits) in live.iter().enumerate() {
            st.model.leaf[i] &= !bits;
            st.again[i] &= !bits;
            st.muted[i] |= bits;
        }
        st.muted_since = Some(Instant::now());
        st.hint_rearms = 0;
        st.stale_since = None;
        self.publish(&st.model);
        bump(&self.stats.withdrawn);
        let n = self.stats.withdrawn.load(Ordering::Relaxed);
        if st.withdrawals_logged < 8 || n % 100 == 0 {
            st.withdrawals_logged += 1;
            let hex = |a: &[u32; LEAVES]| a.iter().map(|x| format!("{x:x}")).collect::<Vec<_>>().join(" ");
            let m = format!(
                "intr page: withdrawal {n}: the guest re-armed the MSI {HINT_REARMS} times without acknowledging the pending host non-stall hint(s) [{}]; withdrawn and muted for {} ms or until the guest acknowledges or enables them (top {:#x} top_en {:#x}, pending [{}], leaf enables [{}])",
                hex(&live),
                HINT_MUTE.as_millis(),
                before.0,
                before.1,
                hex(&before.2),
                hex(&before.3),
            );
            eprintln!("vfio-user-nvgpu: {m}");
            self.shared.note(m);
        }
    }

    /// Unmute `bits` of leaf `i` (the guest acknowledged or enabled them).
    fn unmute(st: &mut State, i: usize, bits: u32) {
        st.muted[i] &= !bits;
        if st.muted.iter().all(|&m| m == 0) {
            st.muted_since = None;
        }
    }

    /// A trapped access of the two pages served without the device mutex (the vfio-user
    /// server's route, device.rs `Routes`): counted here.
    pub fn note_routed(&self) {
        bump(&self.stats.routed);
    }

    /// Whether BAR0 offset `off` lies in one of the two pages.
    pub fn covers(&self, off: u64) -> bool {
        off < PAGE || (self.tree_base..self.tree_base + PAGE).contains(&off)
    }

    fn word_at(&self, off: u64) -> &AtomicU32 {
        let a = off & !3;
        if a < PAGE {
            self.pmc.word(a)
        } else {
            self.tree.word(a - self.tree_base)
        }
    }

    fn watched(&self, i: usize) -> &AtomicU32 {
        self.tree.word(watched_offset(i))
    }

    /// The start-up checks that need the device model: `owns(off)` says whether a model
    /// answers the BAR0 dword `off` (bar0.rs `model_owns`); `vectors` are the chip's table
    /// vectors (stall, non-stall) and the display's. Every dword of both pages must be
    /// the tree's, a boot constant or unowned (latched), and no vector may sit at a tag.
    pub fn check(
        &self,
        owns: &dyn Fn(u64) -> bool,
        tree_size: u64,
        vectors: &[u32],
    ) -> Result<(), String> {
        if tree_size > PAGE {
            return Err(format!(
                "interrupt tree of {tree_size:#x} bytes spans more than a page"
            ));
        }
        for base in [0, self.tree_base] {
            for off in (base..base + PAGE).step_by(4) {
                let tree = (self.tree_base..self.tree_base + tree_size).contains(&off);
                if tree || BOOT_OFFSETS.contains(&off) {
                    continue;
                }
                if owns(off) {
                    return Err(format!(
                        "BAR0 {off:#x} has a register model and lies in a page offered as memory"
                    ));
                }
            }
        }
        if let Some(v) = vectors.iter().find(|&&v| v < 256 && v % 32 == 31) {
            return Err(format!(
                "interrupt vector {v} sits at bit 31 of its leaf, which the page uses as its tag"
            ));
        }
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Device reset: the model back to its initial state, page 0 zero but for the boot
    /// constants, the tree page showing the initial displays.
    pub fn reset(&self) {
        let mut st = self.lock();
        if self.remote_phase.load(Ordering::Acquire) != REMOTE_GENERIC {
            // PMC remains backend-owned. The VMM's tree has a different memfd;
            // neither its state nor pending host causes are reset here.
            for off in (0..PAGE).step_by(4) {
                self.pmc.word(off).store(0, Ordering::Relaxed);
            }
            for (off, v) in self.boot {
                self.pmc.word(off).store(v, Ordering::Relaxed);
            }
            std::sync::atomic::fence(Ordering::SeqCst);
            return;
        }
        let exact = self.exact();
        // Raised and not yet folded: gone with the rest of the interrupt state.
        let dropped = self.shared.reset_pending();
        if dropped.iter().any(|&p| p != 0) {
            self.shared
                .note(format!("intr page: reset: raised vectors dropped, per leaf: {dropped:x?}"));
        }
        st.model = Model {
            // Exact mode: the enables' reset value (dev_vm.h:61, :65); else every vector of
            // the kernel table (the tagged display's lost-store rule, `scan`).
            leaf_en: if exact { [0; LEAVES] } else { st.table_en },
            ..Model::default()
        };
        st.hint_rearms = 0;
        st.muted = [0; LEAVES];
        st.muted_since = None;
        st.again = [0; LEAVES];
        st.stale_since = None;
        st.watchdog_at = None;
        st.unserviced = 0;
        st.retry = None;
        st.leaf_masked = [0; LEAVES];
        st.stores_traced = 0;
        if exact {
            self.shared
                .note("intr page: reset in exact mode: leaves, leaf and top enables 0 until the guest's stores".into());
        }
        for off in (0..PAGE).step_by(4) {
            self.pmc.word(off).store(0, Ordering::Relaxed);
            self.tree.word(off).store(0, Ordering::Relaxed);
        }
        for (off, v) in self.boot {
            self.pmc.word(off).store(v, Ordering::Relaxed);
        }
        self.publish(&st.model);
        std::sync::atomic::fence(Ordering::SeqCst);
    }

    /// Exact mode (module doc): the guest's stores to the tree page trap.
    pub fn exact(&self) -> bool {
        self.exact.load(Ordering::Acquire)
    }

    /// Whether the guest's answer to an interrupt can be a store that does not trap: into
    /// the tagged tree or another page the reactor polls. A direct completion then wakes the
    /// reactor after the MSI (intr.rs `raise_in_generation`).
    pub fn polled(&self) -> bool {
        !self.exact() || self.others_polled.load(Ordering::Relaxed)
    }

    pub fn tree_base(&self) -> u64 {
        self.tree_base
    }

    pub fn shares_intr(&self, shared: &Arc<IntrShared>) -> bool {
        Arc::ptr_eq(&self.shared, shared)
    }

    pub fn hint_masks(&self) -> [u32; LEAVES] {
        self.lock().hint
    }

    pub fn remote_owned(&self) -> bool {
        self.remote_phase.load(Ordering::Acquire) != REMOTE_GENERIC
    }

    pub fn remote_active(&self) -> bool {
        self.remote_phase.load(Ordering::Acquire) == REMOTE_ACTIVE
    }

    pub fn remote_violation(&self) {
        let remote = self.remote.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(producer) = &remote.producer {
            producer.terminal();
        }
    }

    /// Called only after old producer threads are quiesced and exact readers
    /// drained. Its state lock closes the race with an old direct/page scan.
    pub fn prepare_remote(&self, producer: vfio_user::local_irq::QueueProducer) -> Result<(), String> {
        if !self.shared.page_mode() {
            return Err("local IRQ needs the interrupt page reactor wake path".into());
        }
        let mut st = self.lock();
        let mut remote = self.remote.lock().unwrap_or_else(PoisonError::into_inner);
        if remote.phase != REMOTE_GENERIC {
            return Err("local IRQ tree owner was already prepared".into());
        }
        self.shared.begin_remote_owner();
        self.shared.advance_producer_generation();
        let dropped = self.shared.reset_pending();
        if dropped.iter().any(|&bits| bits != 0) {
            self.shared.note(format!("local IRQ PREPARE discarded pre-barrier pending bits {dropped:x?}"));
        }
        st.model = Model::default();
        st.again = [0; LEAVES];
        st.stale_since = None;
        st.muted = [0; LEAVES];
        st.muted_since = None;
        // A fresh negotiated owner uses exact register values from boot. The
        // ordinary page waits for its first trapped write to infer this mode.
        self.exact.store(true, Ordering::Release);
        for off in (0..PAGE).step_by(4) {
            self.tree.word(off).store(0, Ordering::Relaxed);
        }
        self.publish(&st.model);
        remote.epoch = producer.metadata().epoch;
        remote.msi_enabled = producer.metadata().msi_enabled;
        remote.producer = Some(producer);
        remote.phase = REMOTE_PREPARED;
        self.remote_phase.store(REMOTE_PREPARED, Ordering::Release);
        Ok(())
    }

    pub fn commit_remote(&self, token: u64, epoch: u64, ticket: u64) -> Result<(), String> {
        {
            let _st = self.lock();
            let mut remote = self.remote.lock().unwrap_or_else(PoisonError::into_inner);
            let producer = remote.producer.as_ref().ok_or("no prepared local IRQ queue")?;
            if remote.phase != REMOTE_PREPARED || producer.metadata().token != token
                || remote.epoch != epoch || ticket != 0 || producer.published_tail() != 0
            {
                return Err("local IRQ COMMIT does not match prepared owner".into());
            }
            remote.phase = REMOTE_ACTIVE;
            self.remote_phase.store(REMOTE_ACTIVE, Ordering::Release);
        }
        self.scan();
        self.check_remote_queue()
    }

    fn remote_scan_locked(&self) -> Scan {
        let remote = self.remote.lock().unwrap_or_else(PoisonError::into_inner);
        self.remote_scan_with(&remote)
    }

    fn remote_scan_with(&self, remote: &RemoteExport) -> Scan {
        if remote.phase != REMOTE_ACTIVE || !self.shared.page_raised.load(Ordering::Acquire) {
            return Scan::default();
        }
        let Some(producer) = remote.producer.as_ref() else {
            // The reply fence diagnoses this invariant failure and closes the
            // session; no pending leaf is taken without a queue reservation.
            return Scan::default();
        };
        // Reserve before taking the raised flag or any leaf. A full queue closes
        // the session while all pending causes remain identifiable.
        let Ok(reservation) = producer.reserve() else {
            return Scan::default();
        };
        if !self.shared.page_raised.swap(false, Ordering::AcqRel) {
            return Scan::default();
        }
        self.shared.page_msi.store(false, Ordering::Release);
        let pending = std::array::from_fn(|i| self.shared.take_pending(i) & !TAG);
        let work = pending.iter().any(|&bits| bits != 0);
        match reservation.publish(vfio_user::local_irq::RecordKind::Fold(pending)) {
            Ok(ticket) => crate::profile::backend_markers::cause_published(
                &pending, remote.epoch, ticket, || self.shared.producer_generation(),
            ),
            Err(_) => producer.terminal(),
        }
        Scan { work, msi: false }
    }

    pub fn remote_msi_enabled(&self, enabled: bool) -> Result<(), String> {
        let _st = self.lock();
        let mut remote = self.remote.lock().unwrap_or_else(PoisonError::into_inner);
        if !matches!(remote.phase, REMOTE_PREPARED | REMOTE_ACTIVE) {
            return Err("local IRQ MSI control outside prepared/active phase".into());
        }
        if remote.msi_enabled == enabled {
            return Ok(());
        }
        if remote.phase == REMOTE_PREPARED {
            if let Some(producer) = &remote.producer { producer.terminal(); }
            return Err("MSI enable changed before local IRQ COMMIT".into());
        }
        self.remote_scan_with(&remote);
        let producer = remote.producer.as_ref().ok_or("active local IRQ owner has no queue")?;
        let reservation = producer.reserve().map_err(|e| e.to_string())?;
        reservation.publish(vfio_user::local_irq::RecordKind::MsiEnabled(enabled))
            .map_err(|e| e.to_string())?;
        remote.msi_enabled = enabled;
        Ok(())
    }

    /// Old sources have already stopped. The generation change and pending
    /// discard precede the ordered ResetCommit, before fresh sources are built.
    pub fn remote_reset_commit(&self) -> Result<(), String> {
        let _st = self.lock();
        let mut remote = self.remote.lock().unwrap_or_else(PoisonError::into_inner);
        if remote.phase != REMOTE_ACTIVE {
            return Err("local IRQ reset outside active phase".into());
        }
        let producer = remote.producer.as_ref().ok_or("active local IRQ owner has no queue")?;
        let reservation = producer.reserve().map_err(|e| e.to_string())?;
        self.shared.advance_producer_generation();
        let dropped = self.shared.reset_pending();
        if dropped.iter().any(|&bits| bits != 0) {
            self.shared.note(format!("local IRQ reset discarded old-epoch pending bits {dropped:x?}"));
        }
        let new_epoch = remote.epoch.checked_add(1).ok_or("local IRQ epoch overflow")?;
        reservation.publish(vfio_user::local_irq::RecordKind::ResetCommit {
            new_epoch,
            reset_ticket: 0,
        }).map_err(|e| e.to_string())?;
        remote.epoch = new_epoch;
        Ok(())
    }

    pub fn check_remote_queue(&self) -> Result<(), String> {
        let remote = self.remote.lock().unwrap_or_else(PoisonError::into_inner);
        if remote.phase != REMOTE_GENERIC && remote.producer.is_none() {
            return Err("local IRQ owner has no queue".into());
        }
        if remote.producer.as_ref().is_some_and(|producer| producer.is_terminal()) {
            Err("local IRQ queue stopped".into())
        } else {
            Ok(())
        }
    }

    pub fn close_remote(&self) {
        let _st = self.lock();
        let mut remote = self.remote.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(producer) = &remote.producer {
            producer.terminal();
        }
        remote.phase = REMOTE_CLOSED;
        self.remote_phase.store(REMOTE_CLOSED, Ordering::Release);
    }

    /// Every watched word shows `model`'s display (the state lock held).
    fn publish(&self, model: &Model) {
        let exact = self.exact();
        for i in 0..WATCHED {
            let d = model.display(i, exact);
            self.watched(i).store(d, Ordering::Release);
            self.expected[i].store(d, Ordering::Relaxed);
        }
    }

    /// A trapped read of the pages (a client that did not map them): the memory.
    pub fn read32(&self, off: u64) -> u32 {
        if self.remote_owned() && (self.tree_base..self.tree_base + PAGE).contains(&off) {
            self.remote_violation();
            return 0;
        }
        self.word_at(off).load(Ordering::Acquire)
    }

    /// A trapped write. To the tree page: applied at once with the register's semantics
    /// (exact mode, switched on by the first); to page 0: stored as the guest would store
    /// it (latched values and boot constants, `tick` restores the latter).
    pub fn write(&self, off: u64, data: &[u8]) {
        if (self.tree_base..self.tree_base + PAGE).contains(&off) {
            if self.remote_owned() {
                self.remote_violation();
                return;
            }
            self.write_tree(off - self.tree_base, data);
            return;
        }
        for (i, &b) in data.iter().enumerate() {
            let o = off + i as u64;
            if !self.covers(o) {
                break; // Past the page's end (KVM splits an access there, other clients may not).
            }
            let shift = (o & 3) * 8;
            let w = self.word_at(o);
            let mut cur = w.load(Ordering::Acquire);
            loop {
                let new = (cur & !(0xFF << shift)) | (u32::from(b) << shift);
                match w.compare_exchange(cur, new, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => break,
                    Err(c) => cur = c,
                }
            }
        }
    }

    /// A trapped store of `data` at tree-page offset `rel` (exact mode). Byte lanes not
    /// written are 0 in the value, as a narrower store enables only its own lanes.
    fn write_tree(&self, rel: u64, data: &[u8]) {
        let a = rel & !3;
        let mut v = 0u32;
        for (i, &b) in data.iter().enumerate() {
            let o = rel + i as u64;
            if o & !3 == a {
                v |= u32::from(b) << ((o & 3) * 8);
            }
        }
        let mut st = self.lock();
        if !self.exact.swap(true, Ordering::AcqRel) {
            // The first trapped store: the guest's stores reach the device synchronously,
            // so the registers' own values and semantics hold from here; the enables start
            // at their reset value (dev_vm.h:61, :65).
            st.model.leaf_en = [0; LEAVES];
            st.stores_traced = 0;
            let m = "intr page: the guest's stores to the interrupt tree trap (read-only mapping): exact register values from now on".to_string();
            eprintln!("vfio-user-nvgpu: {m}");
            self.shared.note(m);
        }
        let i = watched_index(a);
        let (mut rearm, mut rearm_by_set, mut acked) = (false, false, false);
        match i {
            Some(i) if i < W_EN_SET => {
                self.shared.note_ack(i, v & st.model.leaf[i]);
                st.model.leaf[i] &= !v;
                acked = true;
                bump(&self.stats.acks);
                if v & st.hint[i] != 0 {
                    // The handler services host hints.
                    st.hint_rearms = 0;
                    Self::unmute(&mut st, i, v);
                }
                let again = st.again[i] & v;
                st.again[i] &= !again;
                st.model.leaf[i] |= again;
                if again != 0 {
                    rearm = true;
                    bump(&self.stats.again);
                }
            }
            Some(i) if i < W_EN_CLEAR => {
                st.model.leaf_en[i - W_EN_SET] |= v;
                Self::unmute(&mut st, i - W_EN_SET, v);
                rearm_by_set = true;
                bump(&self.stats.en_set);
            }
            Some(i) if i < W_TOP => {
                st.model.leaf_en[i - W_EN_CLEAR] &= !v;
                bump(&self.stats.en_clear);
            }
            Some(W_TOP) => self.odd(&mut st, Odd::TopStore),
            Some(W_TOP_EN_SET) => {
                st.model.top_en |= v & SUBTREES;
                rearm_by_set = true;
                bump(&self.stats.top_en_set);
            }
            Some(W_TOP_EN_CLEAR) => {
                st.model.top_en &= !v;
                bump(&self.stats.top_en_clear);
            }
            Some(_) => {
                let t = v & 0xFFF;
                if t < 256 {
                    let (l, b) = ((t / 32) as usize, 1u32 << (t % 32));
                    if st.model.leaf[l] & b == 0 {
                        rearm = true;
                    }
                    st.model.leaf[l] |= b;
                    bump(&self.stats.triggers);
                } else {
                    self.odd(&mut st, Odd::BadTrigger);
                }
            }
            None => self.odd(&mut st, Odd::TreeHole),
        }
        self.publish(&st.model);
        let top = if rearm_by_set && !rearm { st.model.top() } else { 0 };
        if top != 0 && top & st.model.top_en == 0 {
            bump(&self.stats.msi_edge_top_masked);
        }
        let edge = top & st.model.top_en != 0;
        if st.stores_traced < STORES_TRACED {
            st.stores_traced += 1;
            let m = &st.model;
            let en: Vec<String> = m.leaf_en.iter().map(|e| format!("{e:x}")).collect();
            self.shared.note(format!(
                "intr page: store {} at tree {rel:#x} = {v:#x}: top {:#x} top_en {:#x}, leaf enables [{}], pending [{}]",
                st.stores_traced,
                m.top(),
                m.top_en,
                en.join(" "),
                m.leaf.iter().map(|l| format!("{l:x}")).collect::<Vec<_>>().join(" ")
            ));
        }
        let mut msi = false;
        if edge || rearm {
            std::sync::atomic::fence(Ordering::SeqCst);
            msi = self.shared.signal_msi();
            bump(if !msi {
                &self.stats.msi_refused
            } else if edge {
                &self.stats.msi_edge
            } else {
                &self.stats.msi_raise
            });
        }
        if acked || msi {
            self.progress(&mut st, acked);
        }
    }

    /// The vectors of the chip's kernel table (stall and non-stall; vector 0 counts): the
    /// leaf enables the page reports from the start (§3 of docs/caraxes/intr-page.md).
    pub fn enable_vectors(&self, vectors: &[u32]) {
        {
            let mut st = self.lock();
            for &v in vectors.iter().filter(|&&v| v < 256 && v % 32 != 31) {
                st.table_en[(v / 32) as usize] |= 1 << (v % 32);
            }
        }
        self.reset();
    }

    /// The interrupt tree now, for a live state dump: per leaf pending and enabled, the
    /// top enable and the pending subtrees, the host hints and what is muted.
    pub fn state_line(&self) -> String {
        let st = self.lock();
        let m = &st.model;
        format!(
            "intr page: leaf pending {:x?} enabled {:x?}; top_en {:#x} top {:#x}; hints {:x?} ({} re-arm(s) without an ack), muted {:x?}",
            m.leaf,
            m.leaf_en,
            m.top_en,
            m.top(),
            st.hint,
            st.hint_rearms,
            st.muted
        )
    }

    /// The model as the reactor last applied it (tests, summary).
    pub fn model(&self) -> Model {
        self.lock().model.clone()
    }

    /// The fast check of one reactor iteration: anything to do?
    pub fn dirty(&self) -> bool {
        if self.remote_owned() {
            return self.shared.page_raised.load(Ordering::Acquire);
        }
        if self.shared.page_raised.load(Ordering::Acquire) {
            return true;
        }
        (0..WATCHED).any(|i| {
            self.watched(i).load(Ordering::Relaxed) != self.expected[i].load(Ordering::Relaxed)
        })
    }

    fn odd(&self, st: &mut State, what: Odd) {
        bump(&self.stats.odd[what as usize]);
        let bit = 1 << what as usize;
        if st.logged & bit == 0 {
            st.logged |= bit;
            let m = format!("intr page: {} (logged once)", ODD_NAMES[what as usize]);
            eprintln!("vfio-user-nvgpu: {m}");
            self.shared.note(m);
        }
    }

    /// Apply the guest's stores and the raised vectors, write the page, then the MSI.
    pub fn scan(&self) -> Scan {
        self.scan_racing(&mut || {})
    }

    /// `scan` with `between` run after the snapshot and before the write-back (tests: a
    /// guest store racing the reactor).
    fn scan_racing(&self, between: &mut dyn FnMut()) -> Scan {
        if !self.dirty() {
            return Scan::default();
        }
        let t0 = Instant::now();
        let mut st = self.lock();
        if self.remote_owned() {
            return self.remote_scan_locked();
        }
        bump(&self.stats.scans);
        let w: [u32; WATCHED] = std::array::from_fn(|i| self.watched(i).load(Ordering::Acquire));
        let exp: [u32; WATCHED] = std::array::from_fn(|i| self.expected[i].load(Ordering::Relaxed));
        let changed = |i: usize| w[i] != exp[i];
        // Exact mode: the guest's stores trapped and were applied at once (`write_tree`);
        // the page only folds raises and shows the registers' values.
        let exact = self.exact();
        let (mut rearm_by_set, mut acked, mut rearm) = (false, false, false);
        if !exact {
            // 1. Enable stores. The leaf enables are reported, not modelled (docs/caraxes/
            // intr-page.md §3): the page shows every vector of the kernel table and every bit
            // the guest ever set, because the guest's per-vector enable loops at state load
            // store faster than any scan and lose all but the last value (series B on vm0:
            // LEAF_EN_SET(0) read 0x1 instead of 0xff, the non-stall vectors never showed in
            // TOP, the compositor stalled). Clears are counted and dropped. Every set store is
            // the guest re-enabling (a lock release, intrSetDisplayInterruptEnable,
            // intrEnableTopNonstall): a re-arm, as the edge of the trapped tree is.
            for i in 0..LEAVES {
                if w[W_EN_CLEAR + i] != 0 {
                    st.leaf_masked[i] |= w[W_EN_CLEAR + i] & !TAG;
                    bump(&self.stats.en_clear);
                }
                if changed(W_EN_SET + i) {
                    let v = w[W_EN_SET + i];
                    if v & TAG != 0 {
                        self.odd(&mut st, Odd::TagInEnable);
                    }
                    st.model.leaf_en[i] |= v & !TAG;
                    st.leaf_masked[i] &= !v;
                    rearm_by_set = true;
                    bump(&self.stats.en_set);
                } else if changed(W_TOP_EN_SET) {
                    // A lock release enables its leaves as well, and a store of the value
                    // shown cannot be seen.
                    st.leaf_masked[i] = 0;
                }
            }
            if w[W_TOP_EN_CLEAR] != 0 {
                st.model.top_en &= !w[W_TOP_EN_CLEAR];
                bump(&self.stats.top_en_clear);
            }
            if changed(W_TOP_EN_SET) {
                // A lock release stores the stall subtrees and the non-stall one right after
                // each other (docs/vfio/intr-page.md §4) and the word keeps the last store,
                // so with the re-arm any store counts for every subtree. One too many costs
                // an MSI the guest finds nothing for; one too few masks a vector until the
                // watchdog.
                st.model.top_en |= if self.config.tagged_rearm {
                    SUBTREES
                } else {
                    w[W_TOP_EN_SET] & SUBTREES
                };
                rearm_by_set = true;
                bump(&self.stats.top_en_set);
            }
            // 3. Acks: the word lost the tag, the word is the mask.
            for i in 0..LEAVES {
                let v = w[W_LEAF + i];
                if changed(W_LEAF + i) {
                    if v & TAG != 0 {
                        self.odd(&mut st, Odd::TagInLeaf);
                    }
                    let mask = v & !TAG;
                    self.shared.note_ack(i, mask & st.model.leaf[i]);
                    st.model.leaf[i] &= !mask;
                    acked = true;
                    bump(&self.stats.acks);
                    // A raise that came while the bit was pending may be after the guest's
                    // read: pend it again, with its own MSI (below).
                    let again = st.again[i] & mask;
                    st.again[i] &= !again;
                    st.model.leaf[i] |= again;
                    if again != 0 {
                        rearm = true;
                        bump(&self.stats.again);
                    }
                }
            }
            // 4. Triggers: a newly pending vector, with its MSI as a raise.
            if changed(W_TRIGGER) {
                let v = w[W_TRIGGER] & 0xFFF;
                if v < 256 && v % 32 != 31 {
                    let (l, b) = ((v / 32) as usize, 1u32 << (v % 32));
                    if st.model.leaf[l] & b == 0 {
                        rearm = true;
                    }
                    st.model.leaf[l] |= b;
                    bump(&self.stats.triggers);
                } else {
                    self.odd(&mut st, Odd::BadTrigger);
                }
            }
            if changed(W_TOP) {
                self.odd(&mut st, Odd::TopStore);
            }
        }
        // 5. Vectors raised by other threads; their MSI is the raise's, not an edge.
        // A vector still pending in the page costs no second MSI (the guest has not
        // acked it; `IntrShared::raise` coalesces the same way while the guest has not
        // looked); it is remembered and pended again at its ack.
        let mut raise_msi = rearm;
        if st.muted_since.is_some_and(|t| t.elapsed() >= HINT_MUTE) {
            st.muted = [0; LEAVES];
            st.muted_since = None;
        }
        if self.shared.page_raised.swap(false, Ordering::AcqRel) {
            self.shared.page_msi.store(false, Ordering::Release);
            for i in 0..LEAVES {
                let mut p = self.shared.take_pending(i) & !TAG;
                // Withdrawn host hints (`rearm`): dropped while muted.
                if p & st.muted[i] != 0 {
                    self.shared.note_muted(i, p & st.muted[i]);
                    p &= !st.muted[i];
                    bump(&self.stats.muted_raises);
                }
                if p != 0 {
                    let newly = p & !st.model.leaf[i];
                    st.again[i] |= p & st.model.leaf[i];
                    st.model.leaf[i] |= p;
                    bump(&self.stats.raised);
                    if newly != 0 {
                        raise_msi = true;
                    } else {
                        // The guest re-armed without servicing the vector, so no MSI is on its
                        // way ([`Self::rearm_tagged`]): this raise brings one.
                        raise_msi |= st.retry.is_some() && st.unmasked();
                        bump(&self.stats.coalesced);
                    }
                }
            }
        }
        between();
        // Write the displays: compare-and-swap from what was read, so a store that
        // landed since is kept for the next scan.
        if exact && (0..WATCHED).any(changed) {
            // Exact mode shows the registers' own values: a store that did not trap means
            // the page is writable after all; it cannot be told from the value it held.
            self.odd(&mut st, Odd::ExactStore);
        }
        for (i, &was) in w.iter().enumerate() {
            let d = st.model.display(i, exact);
            if was != d
                && self
                    .watched(i)
                    .compare_exchange(was, d, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
            {
                bump(&self.stats.cas_retries);
            }
            self.expected[i].store(d, Ordering::Relaxed);
        }
        // The re-arm: a set store while an enabled vector is pending.
        let top = if rearm_by_set && !raise_msi { st.model.top() } else { 0 };
        if top != 0 && top & st.model.top_en == 0 {
            bump(&self.stats.msi_edge_top_masked);
        }
        let edge = top & st.model.top_en != 0;
        let mut msi = false;
        if edge || raise_msi {
            // The page stores above come first; the eventfd write follows them.
            std::sync::atomic::fence(Ordering::SeqCst);
            msi = self.shared.signal_msi();
            if msi && raise_msi {
                crate::launch::msi_for_raise();
            }
            if msi {
                bump(if edge {
                    &self.stats.msi_edge
                } else {
                    &self.stats.msi_raise
                });
            } else {
                bump(&self.stats.msi_refused);
            }
        }
        if acked || msi {
            self.progress(&mut st, acked);
        }
        let ns = t0.elapsed().as_nanos() as u64;
        if ns > self.stats.slow_ns_max.load(Ordering::Relaxed) {
            self.stats.slow_ns_max.store(ns, Ordering::Relaxed);
        }
        Scan { work: true, msi }
    }

    /// The slow checks: boot constants, the tree's holes, the watchdog. Called about
    /// every millisecond by the reactor. Returns whether it signalled an MSI.
    pub fn tick(&self, now: Instant) -> bool {
        let mut st = self.lock();
        for (off, v) in self.boot {
            let w = self.pmc.word(off);
            let cur = w.load(Ordering::Acquire);
            if cur != v {
                let _ = w.compare_exchange(cur, v, Ordering::AcqRel, Ordering::Relaxed);
                self.odd(&mut st, Odd::BootStore);
            }
        }
        if self.remote_owned() {
            return false;
        }
        // Words of the tree [0, 0x800) that are no register read 0 when trapped.
        for off in (0..0x800u64).step_by(4) {
            if watched_index(off).is_some() {
                continue;
            }
            let w = self.tree.word(off);
            let cur = w.load(Ordering::Acquire);
            if cur != 0 {
                let _ = w.compare_exchange(cur, 0, Ordering::AcqRel, Ordering::Relaxed);
                self.odd(&mut st, Odd::TreeHole);
            }
        }
        let Some(period) = self.config.retrigger else {
            return false;
        };
        let m = &st.model;
        let exact = self.exact();
        // Exact mode sees every store, so no enable can be lost: only a vector pending and
        // enabled at both levels counts, and the MSI is sent again without touching the
        // enables the guest set.
        let enabled = if exact {
            m.top() & m.top_en != 0
        } else {
            (0..LEAVES).any(|i| m.leaf[i] & m.leaf_en[i] != 0)
        };
        if !enabled {
            st.stale_since = None;
            return false;
        }
        // The retry of an unserviced re-arm comes sooner, unless the guest has masked the
        // vector since; its unmasking store sends the MSI then.
        let retry = st.retry.filter(|_| st.unmasked());
        match st.stale_since {
            None => {
                st.stale_since = Some(now);
                false
            }
            Some(t) if now.saturating_duration_since(t) >= retry.unwrap_or(period) => {
                let masked = !exact && !st.unmasked();
                // Late, not lost: every subtree enabled again (the tagged display's lost
                // enables; none are lost with the re-arm, see `scan`), the MSI again.
                if !exact && !self.config.tagged_rearm {
                    st.model.top_en |= SUBTREES;
                }
                let d = st.model.display(W_TOP_EN_SET, self.exact());
                let w = self.watched(W_TOP_EN_SET);
                let was = self.expected[W_TOP_EN_SET].load(Ordering::Relaxed);
                if w.compare_exchange(was, d, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    self.expected[W_TOP_EN_SET].store(d, Ordering::Relaxed);
                }
                st.stale_since = Some(now);
                st.retry = None;
                std::sync::atomic::fence(Ordering::SeqCst);
                let msi = self.shared.signal_msi();
                bump(if !msi {
                    &self.stats.msi_refused
                } else if retry.is_some() {
                    &self.stats.msi_retry
                } else {
                    st.watchdog_at = Some(now);
                    if masked {
                        bump(&self.stats.watchdog_masked);
                    }
                    &self.stats.msi_watchdog
                });
                msi
            }
            Some(_) => false,
        }
    }

    /// One line for the exit summary.
    pub fn summary(&self) -> String {
        let s = &self.stats;
        let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let odd: Vec<String> = ODD_NAMES
            .iter()
            .zip(&s.odd)
            .filter(|(_, n)| l(n) > 0)
            .map(|(what, n)| format!("{} x {what}", l(n)))
            .collect();
        format!(
            "intr page: {} scan(s) with work (slowest {:.1} us); guest stores applied: {} ack(s), {} LEAF_EN_SET, {} LEAF_EN_CLEAR, {} TOP_EN_SET, {} TOP_EN_CLEAR, {} trigger(s); {} raise fold(s) ({} coalesced while pending, {} pended again at the ack); MSIs: {} for raises, {} re-arms (a set store while a vector is pending), {} SET re-arms suppressed by top mask, {} by the watchdog ({} of them acknowledged within 1 ms, {} with every pending vector masked by the guest), {} at an MSI re-arm ({} re-arm(s)), {} not written (MSI off or no eventfd); host non-stall hints withdrawn from a handler that re-armed without servicing them: {} ({} raise(s) muted); {} trapped access(es) served without the device mutex; {} compare-and-swap(s) lost to a guest store; inconsistencies: {}\n",
            l(&s.scans),
            l(&s.slow_ns_max) as f64 / 1000.0,
            l(&s.acks),
            l(&s.en_set),
            l(&s.en_clear),
            l(&s.top_en_set),
            l(&s.top_en_clear),
            l(&s.triggers),
            l(&s.raised),
            l(&s.coalesced),
            l(&s.again),
            l(&s.msi_raise),
            l(&s.msi_edge),
            l(&s.msi_edge_top_masked),
            l(&s.msi_watchdog),
            l(&s.watchdog_served),
            l(&s.watchdog_masked),
            l(&s.msi_rearm),
            l(&s.rearms),
            l(&s.msi_refused),
            l(&s.withdrawn),
            l(&s.muted_raises),
            l(&s.routed),
            l(&s.cas_retries),
            if odd.is_empty() { "none".into() } else { odd.join(", ") }
        ) + &if self.shared.direct() {
            format!(
                "intr page direct: {} raise(s) folded and signalled on the raising thread ({DIRECT_ENV}=1)\n",
                l(&self.shared.direct_scans)
            )
        } else {
            String::new()
        } + &if self.config.tagged_rearm {
            format!(
                "intr page re-arm: {} MSI(s) sent 1 ms or more after a re-arm that found the vector unserviced again ({TAGGED_REARM_ENV}=1)\n",
                l(&s.msi_retry)
            )
        } else {
            String::new()
        }
    }
}

/// The reactor's side (poll.rs `Hook`): scan every iteration, the slow checks about every
/// millisecond, the wake eventfd that raises write.
pub struct PageHook {
    page: Arc<IntrPage>,
    /// The display page (`CARAXES_DISPLAY_PAGE=1`, display/fe_page.rs), scanned first.
    fe: Option<Arc<crate::display::fe_page::FePage>>,
    /// The MMU invalidate page (`CARAXES_INVALIDATE_PAGE=1`, inv_page.rs).
    inv: Option<(Arc<crate::inv_page::InvPage>, Arc<crate::inv_page::Driver>)>,
    /// The usermode page (`CARAXES_USERMODE_PAGE=1`, um_page.rs).
    um: Option<(Arc<crate::um_page::UmPage>, Arc<crate::um_page::Driver>)>,
    /// The display kick page (`CARAXES_DISPLAY_KICK_PAGE=1`, display/chan_page.rs).
    kicks: Option<(
        Arc<crate::display::chan_page::ChanPage>,
        Arc<crate::display::chan_page::Driver>,
    )>,
    /// The longest blocking wait while no store of the guest is expected, and whether the
    /// display lets it (`CARAXES_CLOCK_KICKS=1`, display/engine.rs `Ticker::paced`).
    relaxed: Option<(i32, Box<dyn Fn() -> bool + Send>)>,
    /// From a display raise to the reactor's wake-up for it (a blocked reactor only).
    pub raise_wake: Arc<Mutex<crate::display::engine::Hist>>,
    wake: File,
    /// The BAR2 flush whose reads KVM answers: each of them writes `wake` (lkvm.rs).
    flush: Option<Arc<crate::bar2area::DeferredFlush>>,
    iterations: u32,
    last_tick: Instant,
    /// The last doorbell taken from the usermode page.
    rung: Option<Instant>,
}

impl PageHook {
    /// The hook and the writing end of its wake eventfd, which [`IntrShared::attach_page`]
    /// takes.
    pub fn new(page: Arc<IntrPage>) -> std::io::Result<(Self, File)> {
        // SAFETY: a plain syscall; checked.
        let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a new descriptor that nothing else owns.
        let wake = unsafe { File::from_raw_fd(raw) };
        let writer = wake.try_clone()?;
        Ok((
            PageHook {
                page,
                fe: None,
                inv: None,
                um: None,
                kicks: None,
                relaxed: None,
                raise_wake: Arc::new(Mutex::new(Default::default())),
                wake,
                flush: None,
                iterations: 0,
                last_tick: Instant::now(),
                rung: None,
            },
            writer,
        ))
    }
}

impl PageHook {
    /// Scan the display page too, before the tree: a raise it makes after an ack is folded
    /// into the tree in the same iteration.
    pub fn with_display(mut self, fe: Arc<crate::display::fe_page::FePage>) -> Self {
        if !fe.exact_readonly() {
            self.page.others_polled.store(true, Ordering::Relaxed);
        }
        self.fe = Some(fe);
        self
    }

    /// Scan the MMU invalidate page and run `driver` for each trigger found.
    pub fn with_invalidate(
        mut self,
        page: Arc<crate::inv_page::InvPage>,
        driver: Arc<crate::inv_page::Driver>,
    ) -> Self {
        self.page.others_polled.store(true, Ordering::Relaxed);
        self.inv = Some((page, driver));
        self
    }

    /// A wake may be a flush read KVM answered: `flush` is told.
    pub fn with_flush(mut self, flush: Arc<crate::bar2area::DeferredFlush>) -> Self {
        self.flush = Some(flush);
        self
    }

    /// Run the display kicks written to the window channels' USERD pages (`driver`).
    pub fn with_kicks(
        mut self,
        page: Arc<crate::display::chan_page::ChanPage>,
        driver: Arc<crate::display::chan_page::Driver>,
    ) -> Self {
        self.page.others_polled.store(true, Ordering::Relaxed);
        self.kicks = Some((page, driver));
        self
    }

    /// Block up to `ms` while no store of the guest is expected and `paced` holds: the
    /// display clock takes the kicks then.
    pub fn with_relaxed_wait(mut self, ms: i32, paced: Box<dyn Fn() -> bool + Send>) -> Self {
        self.relaxed = Some((ms, paced));
        self
    }

    /// Whether the guest may be about to store what must be seen within a millisecond: the
    /// ack or re-enable of a pending vector, a trigger or doorbell in a page, an enable in a
    /// display page whose stores do not trap.
    fn expects_a_store(&self) -> bool {
        self.inv.is_some()
            || self.um.is_some()
            || self.page.lock().model.leaf.iter().any(|&l| l != 0)
            || self.fe.as_ref().is_some_and(|f| f.expects_a_store())
    }

    /// Own the usermode page: publish its clock every iteration, scan the channels for
    /// each doorbell written to it (`driver`).
    pub fn with_usermode(
        mut self,
        page: Arc<crate::um_page::UmPage>,
        driver: Arc<crate::um_page::Driver>,
    ) -> Self {
        self.page.others_polled.store(true, Ordering::Relaxed);
        self.um = Some((page, driver));
        self
    }

}

impl crate::poll::Hook for PageHook {
    fn poll(&mut self, woken: bool) -> bool {
        if woken && self.fe.is_some() {
            if let Some(t) = crate::display::engine::ticker().take_raise_for_wake() {
                let us = crate::display::engine::now_ns().saturating_sub(t) / 1000;
                self.raise_wake.lock().unwrap_or_else(PoisonError::into_inner).add(us);
            }
        }
        // An outstanding awaken marker keeps a hybrid reactor spinning, so the guest's
        // CORE_RESET is seen within one iteration (display/fe_page.rs).
        let mut work = self
            .fe
            .as_ref()
            .is_some_and(|f| f.scan() | f.busy(Instant::now()));
        work |= self.page.scan().work;
        // The invalidate settles an owed BAR2 flush itself (its trigger is a flush point).
        if let Some((p, d)) = &self.inv {
            work |= crate::inv_page::poll(p, d.as_ref(), woken);
        }
        if let Some((p, d)) = &self.um {
            if crate::um_page::poll(p, d.as_ref()) {
                self.rung = Some(Instant::now());
                work = true;
            }
        }
        if let Some((p, d)) = &self.kicks {
            // The driver locks the device before sampling any guest PUT. Relaxed, only for
            // one that waits, so that a spinning reactor leaves the device to the vCPUs.
            if self.relaxed.is_none() || p.waiting() {
                work |= d();
            }
        }
        self.iterations = self.iterations.wrapping_add(1);
        if woken || self.iterations % TICK_ITERATIONS == 0 {
            let now = Instant::now();
            if now.saturating_duration_since(self.last_tick) >= Duration::from_millis(1) {
                self.last_tick = now;
                work |= self.page.tick(now);
                if let Some((p, _)) = &self.kicks {
                    p.watchdog(now);
                }
                if let Some(f) = &self.fe {
                    work |= f.tick(now);
                }
            }
        }
        work
    }

    fn max_block_ms(&self) -> i32 {
        match &self.relaxed {
            Some((ms, paced)) if paced() && !self.expects_a_store() => *ms,
            _ => self.page.config.sleep_ms,
        }
    }

    fn short_blocks(&self) -> bool {
        self.um.is_some()
    }

    fn short_block(&self) -> Option<Duration> {
        let near = self.rung.is_some_and(|t| t.elapsed() < crate::um_page::STAY_NEAR);
        near.then_some(crate::um_page::NEAR)
    }

    fn watched(&self) -> Option<(&AtomicU32, u32)> {
        self.um.as_ref().map(|(p, _)| p.watched())
    }

    fn wake_fd(&self) -> Option<RawFd> {
        Some(self.wake.as_raw_fd())
    }

    fn drain_wake(&mut self) {
        let mut b = [0u8; 8];
        let _ = std::io::Read::read(&mut self.wake, &mut b);
        if let Some(f) = &self.flush {
            f.note_loads();
        }
    }
}

/// For tests: an eventfd pair (writer, reader).
#[cfg(test)]
fn eventfd() -> (File, File) {
    // SAFETY: a plain syscall; checked.
    let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    assert!(raw >= 0);
    // SAFETY: a new descriptor.
    let f = unsafe { File::from_raw_fd(raw) };
    (f.try_clone().unwrap(), f)
}

#[cfg(test)]
fn count(f: &mut File) -> u64 {
    let mut b = [0u8; 8];
    match std::io::Read::read(f, &mut b) {
        Ok(8) => u64::from_ne_bytes(b),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0x00B8_1000;

    fn identity() -> crate::chip::BootIdentity {
        crate::fixture::rtx2070().chip.data().identity
    }

    /// A page with MSI on and an eventfd; returns the page, the shared state and the
    /// eventfd's reading end.
    fn page(config: Config) -> (Arc<IntrPage>, Arc<IntrShared>, File, File) {
        let shared = IntrShared::new();
        let (msi_w, msi_r) = eventfd();
        shared.set_msi_fd(Some(msi_w));
        shared.set_msi_enabled(true);
        let p = IntrPage::create(16 << 20, BASE, identity(), shared.clone(), config).unwrap();
        let (hook, wake) = PageHook::new(p.clone()).unwrap();
        shared.attach_page(wake);
        (p, shared, msi_r, hook.wake)
    }

    /// The guest's 32-bit store into the tree page.
    fn store(p: &IntrPage, reg: u64, v: u32) {
        p.tree.word(reg).store(v, Ordering::Release);
    }

    fn load(p: &IntrPage, reg: u64) -> u32 {
        p.tree.word(reg).load(Ordering::Acquire)
    }

    #[test]
    fn local_irq_exports_one_whole_drain_and_orders_reset_generation() {
        use vfio_user::local_irq::{Metadata, Prepared, QueueConsumer, QueueProducer, RecordKind};
        let (page, shared, mut old_msi, _wake) = page(Config::default());
        let hints = page.hint_masks();
        let metadata = Metadata::fresh(0, BASE, 0x880704, hints, 1000, true).unwrap();
        let producer = QueueProducer::create(&metadata).unwrap();
        let prepared = Prepared {
            metadata: metadata.clone(),
            queue_fd: producer.queue_fd().unwrap(),
            event_fd: producer.event_fd().unwrap(),
        };
        let mut consumer = QueueConsumer::map(&prepared).unwrap();
        page.prepare_remote(producer.clone()).unwrap();
        let old_generation = shared.producer_generation();
        for vector in [4, 32, 224] {
            shared.raise(vector);
        }
        page.scan();
        assert_eq!(producer.published_tail(), 0, "PREPARE exports no cause");
        page.commit_remote(metadata.token, metadata.epoch, 0).unwrap();
        let records = consumer.drain_through(producer.published_tail()).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind, RecordKind::Fold([1 << 4, 1, 0, 0, 0, 0, 0, 1]));
        let mut b = [0; 8];
        assert!(std::io::Read::read(&mut old_msi, &mut b).is_err(), "backend MSI FD retired at PREPARE");

        shared.raise(5);
        page.remote_reset_commit().unwrap();
        assert!(!shared.raise_in_generation(old_generation, 6));
        shared.raise(7);
        page.scan();
        let records = consumer.drain_through(producer.published_tail()).unwrap();
        assert_eq!(records.len(), 2);
        assert!(matches!(records[0].kind, RecordKind::ResetCommit { new_epoch: 2, .. }));
        assert_eq!(records[1].epoch, 2);
        assert_eq!(records[1].seq, 1);
        assert_eq!(records[1].kind, RecordKind::Fold([1 << 7, 0, 0, 0, 0, 0, 0, 0]));
    }

    #[test]
    fn local_irq_full_queue_keeps_pending_cause_and_closes_session() {
        use vfio_user::local_irq::{Metadata, QueueProducer, CAPACITY};
        let (page, shared, _msi, _wake) = page(Config::default());
        let metadata = Metadata::fresh(0, BASE, 0x880704, page.hint_masks(), 1000, false).unwrap();
        let producer = QueueProducer::create(&metadata).unwrap();
        page.prepare_remote(producer.clone()).unwrap();
        page.commit_remote(metadata.token, metadata.epoch, 0).unwrap();
        for _ in 0..CAPACITY {
            shared.raise(4);
            page.scan();
        }
        assert_eq!(producer.published_tail(), CAPACITY);
        shared.raise(5);
        page.scan();
        assert!(producer.is_terminal());
        assert_eq!(shared.take_pending(0) & (1 << 5), 1 << 5,
            "reservation failure cannot consume the pending cause");
    }

    #[test]
    fn local_irq_headless_gsp_stall_trigger_uses_owned_pending_fold() {
        use vfio_user::local_irq::{Metadata, Prepared, QueueConsumer, QueueProducer, RecordKind};
        let (page, shared, _msi, _wake) = page(Config::default());
        let metadata = Metadata::fresh(0, BASE, 0x880704, page.hint_masks(), 10_000, false).unwrap();
        let producer = QueueProducer::create(&metadata).unwrap();
        let prepared = Prepared { metadata: metadata.clone(),
            queue_fd: producer.queue_fd().unwrap(), event_fd: producer.event_fd().unwrap() };
        let mut consumer = QueueConsumer::map(&prepared).unwrap();
        page.prepare_remote(producer.clone()).unwrap();
        page.commit_remote(metadata.token, metadata.epoch, 0).unwrap();
        let mut boot_tree = crate::intr::IntrTree::new(BASE, PAGE).with_shared(shared);
        boot_tree.trigger(3);
        assert!(!boot_tree.take_msi(), "retired secondary tree cannot own MSI delivery");
        page.scan();
        let records = consumer.drain_through(producer.published_tail()).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind, RecordKind::Fold([1 << 3, 0, 0, 0, 0, 0, 0, 0]));
    }

    #[test]
    fn watched_index_matches_every_word_and_hole_in_the_tree_page() {
        let mut found = 0usize;
        for off in 0..PAGE {
            let from_layout = (0..WATCHED).find(|&i| watched_offset(i) == off);
            let decoded = watched_index(off);
            assert_eq!(decoded, from_layout, "tree-page offset {off:#x}");
            if decoded.is_some() {
                assert_eq!(off & 3, 0);
                found += 1;
            }
        }
        assert_eq!(found, WATCHED);
    }

    /// On with host execution, with the 1 ms sleep bound and the 10 ms retrigger watchdog.
    #[test]
    fn the_page_follows_host_execution() {
        assert_eq!(requested(false), None);
        let c = requested(true).unwrap();
        assert_eq!(c.sleep_ms, 1);
        assert_eq!(c.retrigger, Some(Duration::from_millis(10)));
    }

    #[test]
    fn initial_displays_and_page_zero() {
        let (p, _, _, _) = page(Config::default());
        for i in 0..LEAVES as u64 {
            assert_eq!(load(&p, LEAF + 4 * i), TAG);
            assert_eq!(load(&p, LEAF_EN_SET + 4 * i), 0);
            assert_eq!(load(&p, LEAF_EN_CLEAR + 4 * i), 0);
        }
        assert_eq!(load(&p, TOP), 0);
        assert_eq!(load(&p, TOP_EN_SET), TAG);
        assert_eq!(load(&p, TOP_EN_CLEAR), 0);
        assert_eq!(load(&p, LEAF_TRIGGER), TRIGGER_IDLE);
        assert_eq!(p.read32(0), identity().boot_0);
        assert_eq!(p.read32(0xA00), identity().boot_42);
        assert_eq!(p.read32(0x160), 0);
        assert!(p.covers(0xFFC) && p.covers(BASE) && p.covers(BASE + 0xFFC));
        assert!(!p.covers(0x1000) && !p.covers(BASE - 4) && !p.covers(BASE + PAGE));
        assert_eq!(p.areas(), [(0, PAGE), (BASE, PAGE)]);
        assert!(!p.dirty());
        // Page 0 is memory: the RM lock's writes of 0 to 0x160/0x180 need nothing.
        p.write(0x160, &0u32.to_le_bytes());
        p.write(0x180, &0u32.to_le_bytes());
        assert!(!p.dirty());
        assert_eq!(p.scan(), Scan::default());
    }

    /// A raise from another thread: the page shows the bit before the MSI is written; a
    /// second raise before the fold is coalesced; the ack through the page clears it.
    #[test]
    fn raise_writes_the_page_then_the_msi_and_the_ack_clears_it() {
        let (p, shared, mut msi, mut wake) = page(Config::default());
        assert!(shared.raise(4));
        assert!(!shared.raise(4), "coalesced before the fold");
        assert_eq!(count(&mut wake), 1, "one wake for the first raise");
        assert_eq!(count(&mut msi), 0, "no MSI before the page is written");
        let s = p.scan();
        assert!(s.work && s.msi);
        assert_eq!(load(&p, LEAF), 0x10 | TAG);
        assert_eq!(count(&mut msi), 1);
        // The guest enables leaf 0 and the non-stall subtree (no edge MSI: the raise had
        // its MSI; the trapped tree makes this edge too).
        store(&p, LEAF_EN_SET, 0xFF);
        store(&p, TOP_EN_SET, 0x1);
        let s = p.scan();
        assert!(s.msi, "an edge of TOP & TOP_EN, as IntrTree::edge");
        assert_eq!(count(&mut msi), 1);
        assert_eq!(load(&p, TOP), 1);
        assert_eq!(load(&p, LEAF_EN_SET), 0xFF);
        assert_eq!(load(&p, TOP_EN_SET), 1 | TAG);
        // The ack: NVBIT(4), as intrClearLeafVector_TU102 writes it.
        store(&p, LEAF, 0x10);
        assert!(p.dirty());
        let s = p.scan();
        assert!(s.work && !s.msi);
        assert_eq!(load(&p, LEAF), TAG);
        assert_eq!(load(&p, TOP), 0);
        assert_eq!(p.model().leaf[0], 0);
        // The same vector again: a new MSI.
        assert!(shared.raise(4));
        assert!(p.scan().msi);
        assert_eq!(count(&mut msi), 1);
        assert_eq!(p.stats.acks.load(Ordering::Relaxed), 1);
        assert!(p.summary().contains("1 ack(s)"));
    }

    /// Exact mode (read-only mapping, Cloud Hypervisor's `x_readonly_mmap_areas`): the
    /// first trapped store to the tree switches the page to the registers' own values
    /// (dev_vm.h:31-67) and applies each store as it arrives: no tag, the clear registers
    /// read the enables, the enables start at 0, W1C acks, trigger, re-arm edges.
    #[test]
    fn trapped_stores_make_the_page_exact() {
        let (p, shared, mut msi, _wake) = page(Config::default());
        p.enable_vectors(&[4, 33]);
        assert!(!p.exact());
        assert_eq!(load(&p, LEAF), TAG);
        let w = |p: &IntrPage, reg: u64, v: u32| p.write(p.tree_base + reg, &v.to_le_bytes());
        // The first trapped store: the enables at their reset value, then this store.
        w(&p, LEAF_EN_SET, 0x10);
        assert!(p.exact());
        assert_eq!(p.model().leaf_en[0], 0x10);
        assert_eq!(p.model().leaf_en[1], 0, "the kernel table is not shown as enabled");
        assert_eq!(load(&p, LEAF), 0);
        assert_eq!(load(&p, LEAF_EN_SET), 0x10);
        assert_eq!(load(&p, LEAF_EN_CLEAR), 0x10, "EN_CLEAR reads the enables");
        assert_eq!(load(&p, LEAF_TRIGGER), 0);
        w(&p, TOP_EN_SET, 0x1);
        assert_eq!(load(&p, TOP_EN_SET), 1);
        assert_eq!(load(&p, TOP_EN_CLEAR), 1);
        assert_eq!(count(&mut msi), 0, "nothing pending: no edge");
        // A raise: the page shows the bit without a tag, and the MSI.
        assert!(shared.raise(4));
        assert!(p.scan().msi);
        assert_eq!(load(&p, LEAF), 0x10);
        assert_eq!(load(&p, TOP), 1);
        assert_eq!(count(&mut msi), 1);
        // A raise while pending, then the W1C ack: pended again with its MSI.
        assert!(shared.raise(4));
        assert!(!p.scan().msi);
        w(&p, LEAF, 0x10);
        assert_eq!(load(&p, LEAF), 0x10);
        assert_eq!(count(&mut msi), 1);
        w(&p, LEAF, 0x10);
        assert_eq!(load(&p, LEAF), 0);
        assert_eq!(load(&p, TOP), 0);
        // Masking the leaf, a trigger while masked, unmasking: the set store is an edge.
        w(&p, LEAF_EN_CLEAR, 0x10);
        assert_eq!(load(&p, LEAF_EN_SET), 0);
        w(&p, LEAF_TRIGGER, 4);
        assert_eq!(load(&p, LEAF), 0x10);
        assert_eq!(count(&mut msi), 1, "a trigger pends and signals");
        w(&p, LEAF_EN_SET, 0x10);
        assert_eq!(count(&mut msi), 1, "the unmask of a pending vector is an edge");
        w(&p, TOP_EN_CLEAR, 1);
        assert_eq!(load(&p, TOP_EN_SET), 0);
        // A byte store enables only its lane: bits 15:8 of LEAF_EN_SET(1).
        p.write(p.tree_base + LEAF_EN_SET + 4 + 1, &[0x02]);
        assert_eq!(p.model().leaf_en[1], 0x200);
        // A store that did not trap is an inconsistency, restored at the next scan.
        store(&p, LEAF, 0);
        assert!(p.scan().work);
        assert_eq!(load(&p, LEAF), 0x10);
        assert!(p.summary().contains("did not trap"));
        // A reset keeps exact mode, with the enables at 0, and drops a raise not yet folded
        // (the page's reactor had not scanned since).
        assert!(shared.raise(33));
        p.reset();
        assert!(p.exact());
        assert!(!p.scan().msi, "the raise went with the reset");
        assert_eq!(load(&p, LEAF + 4), 0);
        assert_eq!(load(&p, LEAF_EN_SET), 0);
    }

    #[test]
    fn exact_set_rearms_only_a_top_enabled_pending_subtree() {
        let (p, shared, mut msi, _) = page(Config::default());
        let write = |reg: u64, v: u32| p.write(BASE + reg, &v.to_le_bytes());
        write(LEAF_EN_SET, 1 << 4);
        assert!(p.exact());
        assert!(shared.raise(4));
        assert!(p.scan().msi);
        assert_eq!(count(&mut msi), 1, "consume the vector's original raise");
        assert_eq!((p.model().top(), p.model().top_en), (1, 0));

        write(LEAF_EN_SET, 1 << 4);
        assert_eq!(count(&mut msi), 0, "pending leaf in a disabled top subtree");
        assert_eq!(p.stats.msi_edge_top_masked.load(Ordering::Relaxed), 1);
        write(TOP_EN_SET, 1 << 1);
        assert_eq!(count(&mut msi), 0, "unrelated subtree enable");
        assert_eq!(p.stats.msi_edge_top_masked.load(Ordering::Relaxed), 2);
        write(TOP_EN_SET, 1);
        assert_eq!(count(&mut msi), 1, "enabling the pending subtree");
        assert_eq!(p.stats.msi_edge.load(Ordering::Relaxed), 1);
        assert_eq!(p.stats.msi_edge_top_masked.load(Ordering::Relaxed), 2);
        assert!(p.summary().contains("2 SET re-arms suppressed by top mask"));
        assert!(p.rearm(), "the explicit MSI re-arm still sends while pending");
        assert_eq!(count(&mut msi), 1);
    }

    #[test]
    fn tagged_set_rearms_only_a_top_enabled_pending_subtree() {
        let (p, shared, mut msi, _) = page(Config::default());
        p.enable_vectors(&[4]);
        assert!(shared.raise(4));
        assert!(p.scan().msi);
        assert_eq!(count(&mut msi), 1, "consume the vector's original raise");
        assert_eq!((p.model().top(), p.model().top_en), (1, 0));

        store(&p, LEAF_EN_SET, 1 << 5);
        p.scan();
        assert_eq!(count(&mut msi), 0, "pending leaf in a disabled top subtree");
        assert_eq!(p.stats.msi_edge_top_masked.load(Ordering::Relaxed), 1);
        store(&p, TOP_EN_SET, 1 << 1);
        p.scan();
        assert_eq!(count(&mut msi), 0, "unrelated subtree enable");
        assert_eq!(p.stats.msi_edge_top_masked.load(Ordering::Relaxed), 2);
        store(&p, TOP_EN_SET, 1);
        assert!(p.scan().msi);
        assert_eq!(count(&mut msi), 1, "enabling the pending subtree");
        assert_eq!(p.stats.msi_edge.load(Ordering::Relaxed), 1);
        assert_eq!(p.stats.msi_edge_top_masked.load(Ordering::Relaxed), 2);
        assert!(!p.rearm(), "tagged-mode explicit re-arm behavior is unchanged");
        assert_eq!(count(&mut msi), 0);
    }

    /// The file of the read-only pages: sealed, neither a writable mapping nor a write nor
    /// a new size, also not through a descriptor opened anew; the device still writes, and
    /// the guest's side sees it. The file of the writable pages stays as it was.
    #[test]
    fn read_only_pages_cannot_be_mapped_writable_once_offered() {
        let errno = || std::io::Error::last_os_error().raw_os_error();
        let map = |fd: RawFd, prot: libc::c_int, off: u64| {
            // SAFETY: a fresh shared mapping, checked by the caller.
            unsafe {
                libc::mmap(std::ptr::null_mut(), PAGE as usize, prot, libc::MAP_SHARED, fd, off as libc::off_t)
            }
        };
        const RW: libc::c_int = libc::PROT_READ | libc::PROT_WRITE;
        const OFF: u64 = 0x61_1000;

        let (p, _shared, _msi, _wake) = page(Config::default());
        assert!(p.seal_ro().unwrap_err().contains("no read-only"));
        assert!(p.map_ro_page(0).is_err(), "page 0 is the interrupt page's");
        assert!(p.map_ro_page(16 << 20).is_err(), "outside BAR0");
        let device = p.map_ro_page(OFF).unwrap();
        let fd = p.seal_ro().unwrap();
        assert_eq!(p.seal_ro().unwrap(), fd, "the seals are already there");
        assert_ne!(fd, p.raw_fd());

        assert_eq!(map(fd, RW, OFF), libc::MAP_FAILED);
        assert_eq!(errno(), Some(libc::EPERM));
        let again = File::options().read(true).write(true).open(format!("/proc/self/fd/{fd}")).unwrap();
        assert_eq!(map(again.as_raw_fd(), RW, OFF), libc::MAP_FAILED);
        use std::os::unix::fs::FileExt;
        assert!(again.write_at(&[1], OFF).is_err());
        assert!(again.set_len(0).is_err());
        assert!(p.map_ro_page(OFF + PAGE).err().unwrap().contains("0x612000"), "no page after the seal");

        let guest = map(fd, libc::PROT_READ, OFF);
        assert_ne!(guest, libc::MAP_FAILED);
        // SAFETY: the page mapped above.
        assert_eq!(unsafe { libc::mprotect(guest, PAGE as usize, RW) }, -1, "nor made writable later");
        device.word(0xec0).store(0x1234_5678, Ordering::Release);
        // SAFETY: in bounds of the page mapped above, which the device writes atomically.
        let seen = unsafe { &*guest.cast::<u8>().add(0xec0).cast::<AtomicU32>() }.load(Ordering::Acquire);
        assert_eq!(seen, 0x1234_5678);

        let tree = map(p.raw_fd(), RW, BASE);
        assert_ne!(tree, libc::MAP_FAILED, "the guest writes the interrupt tree");

        // The next client: the same descriptor and device mapping, another file, sealed
        // like the first. The old client's mapping keeps what it showed last.
        p.renew_ro().unwrap();
        assert_eq!(device.word(0xec0).load(Ordering::Acquire), 0);
        device.word(0xec0).store(0x5555_aaaa, Ordering::Release);
        let next = map(fd, libc::PROT_READ, OFF);
        assert_ne!(next, libc::MAP_FAILED);
        assert_eq!(map(fd, RW, OFF), libc::MAP_FAILED);
        assert_eq!(p.seal_ro().unwrap(), fd);
        for (m, value) in [(guest, 0x1234_5678), (next, 0x5555_aaaa)] {
            // SAFETY: as above.
            let seen = unsafe { &*m.cast::<u8>().add(0xec0).cast::<AtomicU32>() }.load(Ordering::Acquire);
            assert_eq!(seen, value);
        }
        for m in [guest, tree, next] {
            // SAFETY: the mappings made above, not used any more.
            unsafe { libc::munmap(m, PAGE as usize) };
        }
    }

    #[test]
    fn renewing_without_read_only_pages_does_nothing() {
        let (p, _shared, _msi, _wake) = page(Config::default());
        p.renew_ro().unwrap();
        assert!(p.seal_ro().is_err());
    }

    /// The MSI re-arm (`kbifRearmMSI_GM107`): exact mode sends the MSI again while an
    /// enabled vector is pending, not otherwise; the tagged display leaves it to the watchdog.
    #[test]
    fn rearm_resends_the_msi_of_a_pending_enabled_vector() {
        let (p, shared, mut msi, _wake) = page(Config::default());
        assert!(!p.rearm(), "tagged display: no re-arm MSI");
        let w = |p: &IntrPage, reg: u64, v: u32| p.write(p.tree_base + reg, &v.to_le_bytes());
        w(&p, LEAF_EN_SET, 0x10);
        w(&p, TOP_EN_SET, 1);
        assert!(!p.rearm(), "nothing pending");
        assert!(shared.raise(4));
        p.scan();
        assert_eq!(count(&mut msi), 1);
        assert!(p.rearm(), "still pending after the service: the MSI again");
        assert_eq!(count(&mut msi), 1);
        w(&p, LEAF, 0x10);
        assert!(!p.rearm(), "acked");
        assert!(p.summary().contains("1 at an MSI re-arm"), "{}", p.summary());
    }

    /// A host hint (a host engine's non-stall event) that the guest's handler re-arms
    /// without servicing is withdrawn after `HINT_REARMS` re-arms and muted until the guest
    /// enables it again (C74, C78: the Windows KMD's reset path, 16-19 million MSIs).
    #[test]
    fn rearm_withdraws_a_host_hint_the_handler_does_not_service() {
        let (p, shared, mut msi, _wake) = page(Config::default());
        let w = |p: &IntrPage, reg: u64, v: u32| p.write(p.tree_base + reg, &v.to_le_bytes());
        p.set_hint_vectors(&[4, 5]);
        w(&p, LEAF_EN_SET, 0x30);
        w(&p, TOP_EN_SET, 1);
        assert!(shared.raise(4));
        p.scan();
        assert_eq!(count(&mut msi), 1);
        for n in 1..HINT_REARMS {
            assert!(p.rearm(), "re-arm {n}: the MSI again");
        }
        assert!(!p.rearm(), "withdrawn");
        assert_eq!(load(&p, LEAF), 0, "no longer pending");
        assert_eq!(p.stats.withdrawn.load(Ordering::Relaxed), 1);
        count(&mut msi);
        // Muted: a raise of the vector is dropped, one of the other hint is not.
        assert!(shared.raise(4));
        assert!(!p.scan().msi);
        assert_eq!(load(&p, LEAF), 0);
        assert_eq!(p.stats.muted_raises.load(Ordering::Relaxed), 1);
        assert!(shared.raise(5));
        assert!(p.scan().msi);
        assert_eq!(load(&p, LEAF), 0x20);
        w(&p, LEAF, 0x20);
        // The guest enables the vector again: its raises count again.
        w(&p, LEAF_EN_SET, 0x10);
        assert!(shared.raise(4));
        assert!(p.scan().msi);
        assert_eq!(load(&p, LEAF), 0x10);
        assert!(p.summary().contains("withdrawn from a handler that re-armed without servicing them: 1 (1 raise(s) muted)"), "{}", p.summary());
    }

    /// A handler that services the host hints is never withdrawn from, and a pending vector
    /// of the device's own (the display's) is sent again at every re-arm as before.
    #[test]
    fn rearm_keeps_serviced_hints_and_device_vectors() {
        let (p, shared, _msi, _wake) = page(Config::default());
        let w = |p: &IntrPage, reg: u64, v: u32| p.write(p.tree_base + reg, &v.to_le_bytes());
        p.set_hint_vectors(&[4]);
        w(&p, LEAF_EN_SET, 0x10);
        w(&p, LEAF_EN_SET + 16, 0x1000_0000);
        w(&p, TOP_EN_SET, 0x5);
        for _ in 0..2 * HINT_REARMS {
            assert!(shared.raise(4));
            p.scan();
            assert!(p.rearm());
            w(&p, LEAF, 0x10);
        }
        assert!(shared.raise(156));
        p.scan();
        for _ in 0..2 * HINT_REARMS {
            assert!(p.rearm(), "the display's vector stays");
        }
        assert_eq!(load(&p, LEAF + 16), 0x1000_0000);
        assert_eq!(p.stats.withdrawn.load(Ordering::Relaxed), 0);
    }

    /// A batch reaches the same host-hint withdrawal threshold as individual trapped
    /// writes, without sending an MSI for every write in the batch.
    #[test]
    fn coalesced_rearm_counts_every_write_toward_hint_withdrawal() {
        for batches in [vec![u64::from(HINT_REARMS)], vec![125, 130, 1]] {
            let (p, shared, mut msi, _wake) = page(Config::default());
            p.set_hint_vectors(&[4]);
            p.write(BASE + LEAF_EN_SET, &0x10u32.to_le_bytes());
            p.write(BASE + TOP_EN_SET, &1u32.to_le_bytes());
            assert!(p.exact());
            assert!(shared.raise(4));
            assert!(p.scan().msi);
            assert_eq!(count(&mut msi), 1);
            let mut writes = 0;
            for batch in batches {
                writes += batch;
                let pending = writes < u64::from(HINT_REARMS);
                assert_eq!(p.rearm_count(batch), pending);
                assert_eq!(count(&mut msi), u64::from(pending), "one MSI decision per batch");
                assert_eq!(p.stats.rearms.load(Ordering::Relaxed), writes);
            }
            assert_eq!(load(&p, LEAF), 0);
            assert_eq!(p.stats.withdrawn.load(Ordering::Relaxed), 1);
            assert_eq!(p.lock().hint_rearms, 0, "withdrawal resets the guard");
        }
    }

    /// A real device vector alongside a host hint must prevent withdrawal, even for a
    /// huge coalesced count; accounting saturates rather than wrapping.
    #[test]
    fn coalesced_rearm_keeps_device_vectors_and_saturates_accounting() {
        let (p, shared, mut msi, _wake) = page(Config::default());
        p.set_hint_vectors(&[4]);
        p.write(BASE + LEAF_EN_SET, &0x10u32.to_le_bytes());
        p.write(BASE + LEAF_EN_SET + 16, &0x1000_0000u32.to_le_bytes());
        p.write(BASE + TOP_EN_SET, &0x5u32.to_le_bytes());
        assert!(shared.raise(4));
        assert!(shared.raise(156));
        p.scan();
        count(&mut msi);
        for batch in [u64::MAX - 1, 10, u64::MAX] {
            assert!(p.rearm_count(batch));
            assert_eq!(count(&mut msi), 1);
            assert_eq!(load(&p, LEAF), 0x10);
            assert_eq!(load(&p, LEAF + 16), 0x1000_0000);
            assert_eq!(p.stats.withdrawn.load(Ordering::Relaxed), 0);
            assert_eq!(p.lock().hint_rearms, 0);
        }
        assert_eq!(p.stats.rearms.load(Ordering::Relaxed), u64::MAX);
        assert_eq!(p.stats.msi_rearm.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn coalesced_rearm_zero_is_no_work_and_huge_hint_batch_is_bounded() {
        let (p, shared, mut msi, _wake) = page(Config::default());
        p.set_hint_vectors(&[4]);
        p.write(BASE + LEAF_EN_SET, &0x10u32.to_le_bytes());
        p.write(BASE + TOP_EN_SET, &1u32.to_le_bytes());
        assert!(shared.raise(4));
        p.scan();
        count(&mut msi);
        assert!(p.rearm_count(25));
        assert_eq!(count(&mut msi), 1);
        assert!(!p.rearm_count(0));
        assert_eq!(count(&mut msi), 0);
        assert_eq!(p.stats.rearms.load(Ordering::Relaxed), 25);
        assert_eq!(p.lock().hint_rearms, 25);
        assert_eq!(load(&p, LEAF), 0x10);
        assert!(!p.rearm_count(u64::MAX));
        assert_eq!(count(&mut msi), 0);
        assert_eq!(p.stats.rearms.load(Ordering::Relaxed), u64::MAX);
        assert_eq!(p.stats.withdrawn.load(Ordering::Relaxed), 1);
        assert_eq!(load(&p, LEAF), 0);
    }

    /// Exact mode's watchdog leaves the guest's enables alone: a vector pending under a
    /// masked subtree is no lost interrupt; one pending and enabled gets its MSI again.
    /// (A raise signals as the trapped path's `IntrShared::raise` does, enables or not.)
    #[test]
    fn exact_watchdog_keeps_the_guests_enables() {
        let (p, shared, mut msi, _wake) = page(Config::default());
        let w = |p: &IntrPage, reg: u64, v: u32| p.write(p.tree_base + reg, &v.to_le_bytes());
        w(&p, LEAF_EN_SET, 0x10);
        assert!(shared.raise(4));
        p.scan();
        assert_eq!(count(&mut msi), 1, "the raise's MSI, as the trapped path");
        let t = Instant::now();
        assert!(!p.tick(t));
        assert!(!p.tick(t + Duration::from_millis(50)));
        assert_eq!(load(&p, TOP_EN_SET), 0, "the mask stays");
        w(&p, TOP_EN_SET, 1);
        assert_eq!(count(&mut msi), 1, "the unmask is the edge");
        assert!(!p.tick(t + Duration::from_millis(60)));
        assert!(p.tick(t + Duration::from_millis(80)), "late, not lost: the MSI again");
        assert_eq!(count(&mut msi), 1);
    }

    /// A host event for a vector the page still shows pending costs no MSI (series B on
    /// vm0 without this: 14825 host events became as many MSIs in one Mutter window and
    /// the compositor stalled); the ack that clears it pends it again with one MSI, so an
    /// event after the guest's read is not lost.
    #[test]
    fn raises_while_pending_coalesce_until_the_ack() {
        let (p, shared, mut msi, _) = page(Config::default());
        assert!(shared.raise(4));
        assert!(p.scan().msi);
        assert_eq!(count(&mut msi), 1);
        for _ in 0..100 {
            assert!(shared.raise(4));
            assert!(!p.scan().msi);
        }
        assert_eq!(count(&mut msi), 0);
        assert_eq!(p.stats.coalesced.load(Ordering::Relaxed), 100);
        // The ack: pended again, one MSI.
        store(&p, LEAF, 0x10);
        assert!(p.scan().msi);
        assert_eq!(count(&mut msi), 1);
        assert_eq!(load(&p, LEAF), 0x10 | TAG);
        // The second ack with nothing new: cleared, no MSI.
        store(&p, LEAF, 0x10);
        assert!(!p.scan().msi);
        assert_eq!(load(&p, LEAF), TAG);
        assert_eq!(p.stats.again.load(Ordering::Relaxed), 1);
    }

    /// The direct completion: a raise writes the page and then the MSI on the raising
    /// thread, then wakes the reactor for the guest's ack, a store into the tagged page; a
    /// scan without a raise writes no MSI (nothing is reported before the host reported it);
    /// a raise while pending costs no second MSI; the switch follows the page, is refused
    /// without it and can be turned off; a dropped page falls back to the wake.
    #[test]
    fn direct_completion_orders_the_page_before_the_msi() {
        assert_eq!(direct_requested(None, false), Ok(false));
        assert_eq!(direct_requested(None, true), Ok(true), "on with the page");
        assert_eq!(direct_requested(Some(""), true), Ok(true));
        assert_eq!(direct_requested(Some("0"), true), Ok(false));
        assert_eq!(direct_requested(Some("off"), true), Ok(false));
        assert_eq!(direct_requested(Some("1"), true), Ok(true));
        assert!(direct_requested(Some("1"), false).unwrap_err().contains("needs"));
        assert!(direct_requested(Some("2"), true).is_err());

        let (p, shared, mut msi, mut wake) = page(Config::default());
        assert!(shared.attach_direct(&p));
        assert!(!shared.attach_direct(&p), "set once");
        assert!(!p.scan().msi, "no raise, no MSI");
        assert_eq!(count(&mut msi), 0);
        assert!(shared.raise(4));
        assert_eq!(load(&p, LEAF), 0x10 | TAG, "the page shows the vector");
        assert_eq!(count(&mut msi), 1, "and the MSI is written, on this thread");
        assert_eq!(count(&mut wake), 1, "the reactor wakes to see the guest's ack");
        assert!(shared.raise(4));
        assert_eq!(count(&mut msi), 0, "pending in the page: no second MSI");
        assert_eq!(shared.direct_scans.load(Ordering::Relaxed), 2);
        // The ack pends the second raise again, with its MSI, at the reactor's scan.
        store(&p, LEAF, 0x10);
        assert!(p.scan().msi);
        assert_eq!(count(&mut msi), 1);

        // Fail-closed: without the page the raise wakes the reactor as before.
        let (p2, shared2, mut msi2, mut wake2) = page(Config::default());
        assert!(shared2.attach_direct(&p2));
        drop(p2);
        assert!(shared2.raise(7));
        assert_eq!(count(&mut wake2), 1);
        assert_eq!(count(&mut msi2), 0);
    }

    #[test]
    fn exact_direct_completion_orders_the_page_before_the_msi() {
        let (p, shared, mut msi, mut wake) = page(Config::default());
        p.write(BASE + LEAF_EN_SET, &0x10u32.to_le_bytes());
        p.write(BASE + TOP_EN_SET, &1u32.to_le_bytes());
        assert!(p.exact());
        assert!(shared.attach_direct(&p));
        assert!(!p.scan().msi);
        assert_eq!(count(&mut msi), 0);
        assert!(shared.raise(4));
        assert_eq!(count(&mut msi), 1);
        assert_eq!(load(&p, LEAF), 0x10, "exact value visible before MSI");
        assert_eq!(count(&mut wake), 0, "the ack traps: the reactor sleeps on");
        assert!(shared.raise(4));
        assert_eq!(count(&mut msi), 0, "pending vector coalesces");
        // A trapped ack re-pends the coalesced raise and publishes before its MSI.
        p.write(BASE + LEAF, &0x10u32.to_le_bytes());
        assert_eq!(count(&mut msi), 1);
        assert_eq!(load(&p, LEAF), 0x10);
        p.write(BASE + LEAF, &0x10u32.to_le_bytes());
        assert_eq!(load(&p, LEAF), 0);
        assert!(!p.scan().msi);
        assert_eq!(count(&mut msi), 0);
    }

    /// The direct completion racing the reactor's scan: every raise ends with its vector in
    /// the page and exactly one MSI, whichever thread folded it, and the MSI never comes
    /// before the page shows the vector.
    #[test]
    fn direct_completion_racing_the_reactor_loses_nothing() {
        direct_completion_race(false);
    }

    #[test]
    fn exact_direct_completion_racing_the_reactor_loses_nothing() {
        direct_completion_race(true);
    }

    fn direct_completion_race(exact: bool) {
        use std::sync::atomic::AtomicBool;
        let (p, shared, mut msi, _wake) = page(Config::default());
        if exact {
            p.write(BASE + LEAF_EN_SET, &0x10u32.to_le_bytes());
            p.write(BASE + TOP_EN_SET, &1u32.to_le_bytes());
            assert!(p.exact());
        }
        assert!(shared.attach_direct(&p));
        let stop = Arc::new(AtomicBool::new(false));
        let reactor = {
            let (p, stop) = (p.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    p.scan();
                }
            })
        };
        for _ in 0..2000 {
            assert!(shared.raise(4));
            let t = Instant::now();
            let mut n = 0;
            while n == 0 {
                n = count(&mut msi);
                assert!(t.elapsed() < Duration::from_secs(5), "a raise lost its MSI");
            }
            assert_eq!(n, 1);
            assert_eq!(load(&p, LEAF) & 0x10, 0x10, "the MSI came after the page store");
            // Exact mode applies the trapped ack synchronously; tagged mode's reactor
            // folds the page store. Neither sends an MSI without another raise.
            if exact {
                p.write(BASE + LEAF, &0x10u32.to_le_bytes());
            } else {
                store(&p, LEAF, 0x10);
            }
            let t = Instant::now();
            while load(&p, LEAF) & 0x10 != 0 {
                assert!(t.elapsed() < Duration::from_secs(5), "the ack was not folded");
            }
        }
        stop.store(true, Ordering::Relaxed);
        reactor.join().unwrap();
        assert_eq!(count(&mut msi), 0, "no MSI without a raise");
    }

    /// How the guest gets its interrupts (module doc).
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Delivery {
        /// The tree is guest-writable memory; the reactor applies the acks.
        Tagged,
        /// The tree is mapped read-only; the acks trap.
        Exact,
        /// The VMM owns the tree; the device exports folds (`CARAXES_LOCAL_IRQ=1`).
        Local,
    }

    /// Four threads complete their raises directly while the reactor scans too: in every
    /// delivery mode the guest serves each raise once, none is lost and none comes twice.
    #[test]
    fn direct_completions_of_many_threads_are_served_once_each() {
        for mode in [Delivery::Tagged, Delivery::Exact, Delivery::Local] {
            direct_completions_served_once(mode);
        }
    }

    fn direct_completions_served_once(mode: Delivery) {
        use std::os::fd::AsRawFd;
        use vfio_user::local_irq::{Metadata, Prepared, QueueConsumer, QueueProducer, RecordKind};
        const ROUNDS: u64 = 500;
        // One vector per leaf: two acks of one tagged leaf before a scan are one store.
        const VECTORS: [u32; 4] = [4, 36, 76, 228];
        let wait = |what: &str, done: &dyn Fn() -> bool| {
            let t = Instant::now();
            while !done() {
                assert!(t.elapsed() < Duration::from_secs(10), "{mode:?}: {what}");
                std::thread::yield_now();
            }
        };
        let (p, shared, mut msi, wake) = page(Config::default());
        if mode == Delivery::Exact {
            p.write(BASE + TOP_EN_SET, &SUBTREES.to_le_bytes());
        }
        assert!(shared.attach_direct(&p));
        let mut consumer = (mode == Delivery::Local).then(|| {
            let m = Metadata::fresh(0, BASE, 0x880704, p.hint_masks(), 10_000, true).unwrap();
            let producer = QueueProducer::create(&m).unwrap();
            let prepared = Prepared {
                metadata: m.clone(),
                queue_fd: producer.queue_fd().unwrap(),
                event_fd: producer.event_fd().unwrap(),
            };
            let consumer = QueueConsumer::map(&prepared).unwrap();
            p.prepare_remote(producer).unwrap();
            p.commit_remote(m.token, m.epoch, 0).unwrap();
            consumer
        });
        assert_eq!(p.polled(), mode == Delivery::Tagged);
        let stop = AtomicBool::new(false);
        let served: [AtomicU64; 4] = Default::default();
        let msis = AtomicU64::new(0);
        std::thread::scope(|s| {
            // The reactor: asleep until a raise wakes it, 1 ms at most.
            s.spawn(|| {
                let mut wake = wake;
                while !stop.load(Ordering::Relaxed) {
                    let mut fd =
                        libc::pollfd { fd: wake.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                    // SAFETY: one valid pollfd.
                    unsafe { libc::poll(&mut fd, 1, 1) };
                    count(&mut wake);
                    p.scan();
                }
            });
            // The guest's interrupt handler, or the VMM that owns the tree.
            s.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    if let Some(c) = &mut consumer {
                        let tail = c.published_tail().unwrap();
                        for r in c.drain_through(tail).unwrap() {
                            let RecordKind::Fold(leaf) = r.kind else { continue };
                            for (v, n) in VECTORS.iter().zip(&served) {
                                n.fetch_add(
                                    u64::from(leaf[*v as usize / 32] >> (v % 32) & 1),
                                    Ordering::SeqCst,
                                );
                            }
                        }
                        continue;
                    }
                    let n = count(&mut msi);
                    if n == 0 {
                        std::thread::yield_now();
                        continue;
                    }
                    msis.fetch_add(n, Ordering::SeqCst);
                    for (v, n) in VECTORS.iter().zip(&served) {
                        let (reg, bit) = (LEAF + 4 * u64::from(v / 32), 1 << (v % 32));
                        if load(&p, reg) & bit == 0 {
                            continue;
                        }
                        if mode == Delivery::Exact {
                            p.write(BASE + reg, &bit.to_le_bytes());
                        } else {
                            store(&p, reg, bit);
                            wait("the ack was not folded", &|| load(&p, reg) & TAG != 0);
                        }
                        n.fetch_add(1, Ordering::SeqCst);
                    }
                }
            });
            let raisers: Vec<_> = VECTORS
                .iter()
                .zip(&served)
                .map(|(&v, n)| {
                    let (shared, wait) = (&shared, &wait);
                    s.spawn(move || {
                        for round in 1..=ROUNDS {
                            assert!(shared.raise(v));
                            wait("a raise was lost", &|| n.load(Ordering::SeqCst) >= round);
                        }
                    })
                })
                .collect();
            let ok = raisers.into_iter().map(|r| r.join().is_ok()).fold(true, |a, b| a & b);
            // A duplicate of a last raise would come now.
            std::thread::sleep(Duration::from_millis(5));
            stop.store(true, Ordering::Relaxed);
            assert!(ok, "{mode:?}: a raise was lost");
        });
        assert_eq!(served.map(AtomicU64::into_inner), [ROUNDS; 4], "{mode:?}: a duplicate");
        assert_eq!(p.stats.again.load(Ordering::Relaxed), 0, "{mode:?}");
        assert_eq!(p.stats.msi_watchdog.load(Ordering::Relaxed), 0, "{mode:?}");
        let n = msis.into_inner();
        assert!(n <= 4 * ROUNDS, "{mode:?}: {n} MSIs for {} raises", 4 * ROUNDS);
        assert_eq!(shared.direct_scans.load(Ordering::Relaxed), 4 * ROUNDS);
    }

    /// With the doorbell in memory nothing wakes the reactor: it stays near for a while after
    /// one, and after nothing else.
    #[test]
    fn a_reactor_with_the_doorbell_page_sleeps_briefly_after_a_doorbell() {
        use crate::poll::Hook;
        use crate::um_page::{Layout, UmPage, NEAR, STAY_NEAR};
        let (p, _shared, _msi, _wake) = page(Config::default());
        let hook = PageHook::new(p.clone()).unwrap().0;
        assert!(!hook.short_blocks());
        let layout = Layout::of(&crate::fixture::rtx2070().chip.data().registers).unwrap();
        let um = UmPage::create(&p, layout, Instant::now()).unwrap();
        let mut hook = hook.with_usermode(um, Arc::new(|_| 0));
        assert!(hook.short_blocks());
        assert_eq!(hook.short_block(), None);
        hook.rung = Some(Instant::now());
        assert_eq!(hook.short_block(), Some(NEAR));
        hook.rung = Instant::now().checked_sub(STAY_NEAR);
        assert_eq!(hook.short_block(), None);
    }

    /// The relaxed wait (`CARAXES_CLOCK_KICKS=1`): long only while the display clock paces
    /// the flips, no vector waits for the guest's ack and the display page's stores trap;
    /// without the switch it is the page's own millisecond.
    #[test]
    fn the_reactor_sleeps_longer_while_it_expects_no_store() {
        use crate::display::fe_page::FePage;
        use crate::poll::Hook;
        let (p, shared, _msi, _wake) = page(Config::default());
        let fe = FePage::create_with(&p, Box::new(|| {})).unwrap();
        let paced = Arc::new(AtomicBool::new(true));
        let hook = PageHook::new(p.clone()).unwrap().0;
        assert_eq!(hook.max_block_ms(), 1, "the switch is off");
        let on = paced.clone();
        let hook = hook.with_relaxed_wait(10, Box::new(move || on.load(Ordering::Relaxed)));
        assert_eq!(hook.max_block_ms(), 10);
        paced.store(false, Ordering::Relaxed);
        assert_eq!(hook.max_block_ms(), 1, "no active head, or immediate flips");
        paced.store(true, Ordering::Relaxed);
        // A pending vector: its ack is a store nobody signals.
        shared.raise(4);
        p.scan();
        assert_eq!(hook.max_block_ms(), 1);
        store(&p, LEAF, 0x10);
        p.scan();
        assert_eq!(hook.max_block_ms(), 10);
        // A writable display page: the guest's vblank enable is a store too.
        let hook = hook.with_display(fe.clone());
        assert_eq!(hook.max_block_ms(), 1);
        fe.stats.routed.fetch_add(1, Ordering::Relaxed);
        assert_eq!(hook.max_block_ms(), 10, "its stores trap");
        fe.update(|i| i.awaken_win = 1);
        assert_eq!(hook.max_block_ms(), 1, "a marker waits for its CORE_RESET");
    }

    /// The relaxed reactor calls the kick driver, which locks the device, only for a flip
    /// that waits; without the switch at every iteration, as before.
    #[test]
    fn a_relaxed_reactor_leaves_the_device_lock_alone_without_a_flip() {
        use crate::display::chan_page::{ChanPage, BASE as WINDOW};
        use crate::poll::Hook;
        let (p, _shared, _msi, _wake) = page(Config::default());
        let kicks = ChanPage::create(&p).unwrap();
        for relaxed in [false, true] {
            let calls = Arc::new(AtomicU64::new(0));
            let (c, k) = (calls.clone(), kicks.clone());
            let mut hook = PageHook::new(p.clone()).unwrap().0.with_kicks(
                kicks.clone(),
                Arc::new(move || {
                    c.fetch_add(1, Ordering::Relaxed);
                    crate::display::chan_page::poll(&k, |_, put| Some(put))
                }),
            );
            if relaxed {
                hook = hook.with_relaxed_wait(10, Box::new(|| true));
            }
            assert!(!hook.poll(false));
            assert!(!hook.poll(false));
            assert_eq!(calls.load(Ordering::Relaxed), if relaxed { 0 } else { 2 });
            let put = 0x40 + 0x40 * u32::from(relaxed);
            kicks.write(WINDOW, &put.to_le_bytes());
            assert!(hook.poll(false));
            assert_eq!(kicks.read32(WINDOW + 4), put);
            assert!(!hook.poll(false));
        }
    }

    /// The leaf enables are reported, not modelled: the guest's per-vector enable loop
    /// at state load (eight stores to one register before one scan) still shows the whole
    /// table, a bit outside the table is learned, clears are dropped. A set store while a
    /// vector is pending is a re-arm (one MSI), also when a whole lock cycle lands between
    /// two scans; without a pending vector it is nothing.
    #[test]
    fn enables_are_reported_and_a_release_rearms() {
        let (p, shared, mut msi, _) = page(Config::default());
        p.enable_vectors(&[1, 2, 3, 4, 5, 6, 7, 0, 64, 65, 156, 192, 193]);
        assert_eq!(load(&p, LEAF_EN_SET), 0xFF);
        assert_eq!(load(&p, LEAF_EN_SET + 16), 0x1000_0000);
        for b in 0..8 {
            store(&p, LEAF_EN_SET, 1 << b);
        }
        store(&p, LEAF_EN_SET + 16, 1 << 1);
        assert!(!p.scan().msi, "nothing pending: no re-arm");
        assert_eq!(load(&p, LEAF_EN_SET), 0xFF);
        assert_eq!(
            load(&p, LEAF_EN_SET + 16),
            0x1000_0002,
            "the self-test's vector 129 learned"
        );
        store(&p, LEAF_EN_CLEAR + 16, 0xFFFF_FFFF);
        p.scan();
        assert_eq!(
            load(&p, LEAF_EN_SET + 16),
            0x1000_0002,
            "clears are dropped"
        );
        assert_eq!(load(&p, LEAF_EN_CLEAR + 16), 0);
        // The GSP vector pending, its raise MSI taken.
        assert!(shared.raise(192));
        assert!(p.scan().msi);
        assert_eq!(count(&mut msi), 1);
        assert_eq!(load(&p, TOP), 1 << 3);
        // A lock cycle between two scans: acquire, release (0xfffffffe then 0x9).
        // The last visible set includes the pending GSP subtree (bit 3).
        store(&p, LEAF_EN_CLEAR + 8, 0x3);
        store(&p, TOP_EN_CLEAR, 0x8);
        store(&p, LEAF_EN_SET + 8, 0x3);
        store(&p, TOP_EN_SET, 0xFFFF_FFFE);
        store(&p, TOP_EN_SET, 0x9);
        assert!(p.scan().msi, "the release re-arms");
        assert_eq!(count(&mut msi), 1);
        assert_eq!(p.stats.msi_edge.load(Ordering::Relaxed), 1);
        // The ack; the next release has nothing pending.
        store(&p, LEAF + 24, 0x1);
        p.scan();
        store(&p, TOP_EN_SET, 0xFFFF_FFFE);
        assert!(!p.scan().msi);
        assert_eq!(count(&mut msi), 0);
        // Reset keeps the table's enables.
        p.reset();
        assert_eq!(load(&p, LEAF_EN_SET), 0xFF);
        assert_eq!(p.model().leaf, [0; LEAVES]);
    }

    #[test]
    fn fail_closed_cases() {
        let (p, _shared, mut msi, _) = page(Config::default());
        // A store to TOP is restored.
        store(&p, TOP, 0x5);
        p.scan();
        assert_eq!(load(&p, TOP), 0);
        // A trigger outside the vectors and one at a tag bit are ignored.
        store(&p, LEAF_TRIGGER, 0x7FF);
        p.scan();
        store(&p, LEAF_TRIGGER, 31);
        p.scan();
        assert_eq!(p.model().leaf, [0; LEAVES]);
        assert_eq!(load(&p, LEAF_TRIGGER), TRIGGER_IDLE);
        // A leaf store with the tag bit: the tag is ignored, the rest applied.
        store(&p, LEAF_TRIGGER, 5);
        p.scan();
        store(&p, LEAF_TRIGGER, 6);
        p.scan();
        assert_eq!(load(&p, LEAF), 0x60 | TAG);
        store(&p, LEAF, TAG | 0x20);
        p.scan();
        assert_eq!(p.model().leaf[0], 0x40);
        assert_eq!(load(&p, LEAF), 0x40 | TAG);
        // Boot constants and tree holes are restored at the tick.
        p.write(0, &0xFFFF_FFFFu32.to_le_bytes());
        store(&p, 0x614, 0xFFFF_FFFF);
        store(&p, 0x900, 0x1234);
        p.tick(Instant::now());
        assert_eq!(p.read32(0), identity().boot_0);
        assert_eq!(load(&p, 0x614), 0, "TOP_EN_CLEAR(1) is no register here");
        assert_eq!(
            load(&p, 0x900),
            0x1234,
            "beyond the tree the page is latched memory"
        );
        let odd: Vec<u64> = p
            .stats
            .odd
            .iter()
            .map(|a| a.load(Ordering::Relaxed))
            .collect();
        assert_eq!(odd, vec![1, 1, 0, 2, 1, 1, 0]);
        assert!(p
            .summary()
            .contains("inconsistencies: 1 x a store to the read-only TOP"));
        // MSI off: the vector stays pending and nothing is written.
        count(&mut msi);
        p.shared.set_msi_enabled(false);
        store(&p, LEAF_EN_SET, 0xFF);
        store(&p, TOP_EN_SET, 1);
        store(&p, LEAF_TRIGGER, 4);
        assert!(!p.scan().msi);
        assert_eq!(count(&mut msi), 0);
        assert_eq!(p.stats.msi_refused.load(Ordering::Relaxed), 1);
        // Reset: everything back.
        p.reset();
        assert_eq!(p.model(), Model::default());
        assert_eq!(load(&p, LEAF), TAG);
        assert!(!p.dirty());
    }

    /// Two TOP_EN_SET stores before one scan lose the first (the stall subtree stays
    /// disabled); the watchdog brings the pending GSP vector back as a late MSI.
    #[test]
    fn watchdog_turns_a_lost_enable_into_a_late_interrupt() {
        let cfg = Config {
            sleep_ms: 1,
            retrigger: Some(Duration::from_millis(10)),
            ..Config::default()
        };
        let (p, shared, mut msi, _) = page(cfg);
        store(&p, LEAF_EN_SET + 24, 0x1);
        store(&p, TOP_EN_SET, 0xF);
        p.scan();
        store(&p, TOP_EN_CLEAR, 0x8);
        p.scan();
        // Release: 0xfffffffe then 0x1 before the reactor looks.
        store(&p, TOP_EN_SET, 0xFFFF_FFFE);
        store(&p, TOP_EN_SET, 0x1);
        assert!(shared.raise(192));
        let t0 = Instant::now();
        assert!(p.scan().msi, "the raise's own MSI");
        assert_eq!(count(&mut msi), 1);
        assert_eq!(p.model().top_en & 0x8, 0, "the lost enable");
        // Suppose the guest dropped that MSI (lock busy): nothing acks.
        assert!(!p.tick(t0));
        assert!(!p.tick(t0 + Duration::from_millis(9)));
        assert!(p.tick(t0 + Duration::from_millis(10)));
        assert_eq!(count(&mut msi), 1);
        assert_eq!(p.model().top_en & SUBTREES, SUBTREES);
        assert_eq!(load(&p, TOP_EN_SET), SUBTREES | TAG);
        // At most once per period.
        assert!(!p.tick(t0 + Duration::from_millis(15)));
        assert!(p.tick(t0 + Duration::from_millis(20)));
        // The ack ends it.
        store(&p, LEAF + 24, 0x1);
        p.scan();
        assert!(!p.tick(t0 + Duration::from_millis(40)));
        assert_eq!(p.stats.msi_watchdog.load(Ordering::Relaxed), 2);
        // Off: never.
        let (q, _, _, _) = page(Config {
            sleep_ms: 1,
            retrigger: None,
            ..Config::default()
        });
        store(&q, LEAF_EN_SET, 1);
        store(&q, LEAF_TRIGGER, 0);
        q.scan();
        assert!(!q.tick(t0) && !q.tick(t0 + Duration::from_secs(1)));
    }

    fn tagged_rearm() -> Config {
        Config { tagged_rearm: true, ..Config::default() }
    }

    /// Off by default and then without effect; refused without the page.
    #[test]
    fn the_tagged_rearm_is_a_switch() {
        assert_eq!(tagged_rearm_requested(None, false), Ok(false));
        assert_eq!(tagged_rearm_requested(Some("1"), true), Ok(true));
        assert!(tagged_rearm_requested(Some("1"), false).unwrap_err().contains(TAGGED_REARM_ENV));
        assert!(tagged_rearm_requested(Some("yes"), true).is_err());
        assert!(!requested(true).unwrap().tagged_rearm);

        let (p, shared, mut msi, _) = page(Config::default());
        assert!(!p.takes_rearm());
        store(&p, LEAF_EN_SET, 0x10);
        store(&p, TOP_EN_SET, 1);
        p.scan();
        assert!(shared.raise(4));
        p.scan();
        assert_eq!(count(&mut msi), 1);
        assert!(!p.rearm());
        assert_eq!(count(&mut msi), 0);
        assert!(!p.summary().contains(TAGGED_REARM_ENV));

        let (p, _, _, _) = page(tagged_rearm());
        assert!(p.takes_rearm());
        assert!(p.summary().contains(TAGGED_REARM_ENV));
    }

    /// A stall vector (GSP, 192) raised under the RM lock. The lock's holder cleared the
    /// stall subtree, the handler cannot take the lock and only re-arms: no MSI while
    /// masked, as on the card. The release stores 0xfffffffe and 1 before a scan and frees
    /// the lock last, so the MSI of these stores finds it still taken: the re-arm of that
    /// handler sends the next one at once, without the watchdog.
    #[test]
    fn tagged_rearm_delivers_a_vector_raised_while_masked() {
        let (p, shared, mut msi, _) = page(tagged_rearm());
        store(&p, LEAF_EN_SET + 24, 1);
        store(&p, TOP_EN_SET, 0xFFFF_FFFE);
        p.scan();
        store(&p, TOP_EN_CLEAR, 8);
        p.scan();
        assert_eq!(p.model().top_en, SUBTREES & !8);
        assert!(shared.raise(192));
        assert!(p.scan().msi, "the raise's own MSI, as without the re-arm");
        assert_eq!(count(&mut msi), 1);
        for _ in 0..3 {
            assert!(!p.rearm(), "masked");
        }
        assert_eq!(count(&mut msi), 0);
        store(&p, TOP_EN_SET, 0xFFFF_FFFE);
        store(&p, TOP_EN_SET, 1);
        assert!(p.scan().msi, "the release, though the page kept only its last store");
        assert_eq!(count(&mut msi), 1);
        assert!(p.rearm(), "the lock was not free yet: again");
        assert_eq!(count(&mut msi), 1);
        store(&p, LEAF + 24, 1);
        assert!(!p.rearm(), "serviced");
        assert_eq!(count(&mut msi), 0);
        assert_eq!(p.stats.msi_rearm.load(Ordering::Relaxed), 1);
        assert_eq!(p.stats.msi_edge_top_masked.load(Ordering::Relaxed), 0);
    }

    /// nvidia-uvm's fault vector (64) comes once with nothing left to serve: the handler only
    /// re-arms, and the vector stays pending. The next raise is a new fault, and the guest hears
    /// of it at once; while an MSI is on its way a raise brings no second one.
    #[test]
    fn a_raise_after_an_unserviced_rearm_brings_its_own_msi() {
        let (p, shared, mut msi, _) = page(tagged_rearm());
        store(&p, LEAF_EN_SET + 8, 1);
        store(&p, TOP_EN_SET, 2);
        p.scan();
        assert!(shared.raise(64));
        assert!(p.scan().msi);
        assert!(shared.raise(64));
        assert!(!p.scan().msi, "the first MSI is on its way");
        assert!(p.rearm() && !p.rearm(), "one at once, then the retry");
        count(&mut msi);
        assert!(shared.raise(64));
        assert!(p.scan().msi);
        assert_eq!(count(&mut msi), 1);
        // Masked at its leaf, it waits for the enable.
        assert!(p.rearm() && !p.rearm());
        store(&p, LEAF_EN_CLEAR + 8, 1);
        p.scan();
        assert!(shared.raise(64));
        assert!(!p.scan().msi);
    }

    /// Windows' lock (LEAF_EN_CLEAR(2) = 3, LEAF_EN_CLEAR(4) = 0xffffffff, TOP_EN_CLEAR = 8)
    /// masks the display vector (156) at its leaf only. While it is masked the re-arm sends
    /// nothing for it, and the watchdog's repeats are counted as such. An enabling store
    /// ends the mask, also one the page cannot show, by the release's TOP_EN_SET.
    #[test]
    fn tagged_rearm_respects_a_leaf_mask() {
        let (p, shared, mut msi, _) = page(tagged_rearm());
        store(&p, LEAF_EN_SET, 0x10);
        store(&p, LEAF_EN_SET + 16, 0x3000_0000);
        store(&p, TOP_EN_SET, 1);
        p.scan();
        let lock = || {
            store(&p, LEAF_EN_CLEAR + 8, 3);
            store(&p, LEAF_EN_CLEAR + 16, 0xFFFF_FFFF);
            store(&p, TOP_EN_CLEAR, 8);
            p.scan();
        };
        lock();
        assert!(shared.raise(156));
        assert!(p.scan().msi, "the raise's own MSI, as without the re-arm");
        for _ in 0..3 {
            assert!(!p.rearm(), "masked at the leaf");
        }
        // The re-arm after an engine vector's ack finds only the masked one.
        assert!(shared.raise(4));
        assert!(p.scan().msi);
        assert!(p.rearm(), "vector 4 is not masked");
        store(&p, LEAF, 0x10);
        assert!(!p.rearm());
        assert_eq!(count(&mut msi), 3);
        let t0 = Instant::now();
        assert!(!p.tick(t0) && !p.tick(t0 + Duration::from_millis(9)), "no retry");
        assert!(p.tick(t0 + Duration::from_millis(10)), "the watchdog, as ever");
        assert_eq!(p.stats.watchdog_masked.load(Ordering::Relaxed), 1);
        count(&mut msi);

        // The release with the display's bit in the store: seen in the word.
        store(&p, LEAF_EN_SET + 16, 0x1000_0000);
        assert!(p.scan().msi);
        assert!(p.rearm() && !p.rearm(), "one at once, then the retry");
        // A release that leaves it masked, then one that stores the value shown.
        lock();
        store(&p, LEAF_EN_SET + 16, 0x2000_0000);
        store(&p, TOP_EN_SET, 8);
        p.scan();
        assert!(!p.rearm(), "still masked");
        store(&p, LEAF_EN_SET + 16, 0x3000_0000);
        assert!(!p.dirty(), "not visible");
        assert!(!p.rearm());
        store(&p, TOP_EN_SET, 8);
        p.scan();
        assert!(p.rearm(), "the TOP_EN_SET store ends the mask");
        store(&p, LEAF + 16, 0x1000_0000);
        assert!(!p.rearm());

        lock();
        assert!(shared.raise(156));
        p.scan();
        p.reset();
        store(&p, LEAF_EN_SET + 16, 0x3000_0000);
        store(&p, TOP_EN_SET, 4);
        p.scan();
        assert!(shared.raise(156));
        p.scan();
        assert!(p.rearm(), "no mask survives a reset");
        assert_eq!(p.stats.watchdog_masked.load(Ordering::Relaxed), 1);
    }

    /// A raise between the handler's ack and its re-arm costs one MSI, whether the reactor
    /// saw the raise before the ack or after it.
    #[test]
    fn tagged_rearm_with_a_raise_between_ack_and_rearm() {
        for raise_seen_first in [true, false] {
            let (p, shared, mut msi, _) = page(tagged_rearm());
            store(&p, LEAF_EN_SET, 0x10);
            store(&p, TOP_EN_SET, 1);
            p.scan();
            assert!(shared.raise(4));
            p.scan();
            assert_eq!(count(&mut msi), 1);
            if raise_seen_first {
                assert!(shared.raise(4));
                assert!(!p.scan().msi, "still pending: coalesced");
                store(&p, LEAF, 0x10);
            } else {
                store(&p, LEAF, 0x10);
                assert!(shared.raise(4));
            }
            assert!(p.rearm());
            assert_eq!(count(&mut msi), 1, "raise seen first: {raise_seen_first}");
            assert_eq!(load(&p, LEAF), 0x10 | TAG);
            store(&p, LEAF, 0x10);
            assert!(!p.rearm());
            assert_eq!((count(&mut msi), load(&p, LEAF)), (0, TAG));
        }
    }

    /// Two vectors of one leaf acknowledged one by one between two scans: the word keeps
    /// the second ack, the first vector stays pending and later raises of it coalesce. The
    /// re-arm brings the guest back for it at once; without, the watchdog does.
    #[test]
    fn tagged_rearm_recovers_a_lost_ack() {
        for on in [true, false] {
            let (p, shared, mut msi, _) = page(Config { tagged_rearm: on, ..Config::default() });
            store(&p, LEAF_EN_SET, 0x30);
            store(&p, TOP_EN_SET, 1);
            p.scan();
            assert!(shared.raise(4) && shared.raise(5));
            p.scan();
            assert_eq!(count(&mut msi), 1);
            store(&p, LEAF, 0x10);
            store(&p, LEAF, 0x20);
            assert_eq!(p.rearm(), on);
            p.scan();
            assert_eq!(count(&mut msi), u64::from(on));
            assert_eq!(load(&p, LEAF), 0x10 | TAG);
            assert!(shared.raise(4));
            assert!(!p.scan().msi, "coalesced");
            if !on {
                let t0 = Instant::now();
                assert!(!p.tick(t0) && !p.tick(t0 + Duration::from_millis(9)));
                assert!(p.tick(t0 + Duration::from_millis(10)), "10 ms late");
            }
            // The next ack pends the coalesced raise, with its MSI.
            count(&mut msi);
            store(&p, LEAF, 0x10);
            p.rearm();
            p.scan();
            assert_eq!(count(&mut msi), 1);
            assert_eq!(p.stats.watchdog_served.load(Ordering::Relaxed), u64::from(!on));
        }
    }

    /// A handler that re-arms before its deferred work acknowledges: one MSI more, and
    /// none after the ack.
    #[test]
    fn tagged_rearm_before_the_ack() {
        let (p, shared, mut msi, _) = page(tagged_rearm());
        store(&p, LEAF_EN_SET, 0x10);
        store(&p, TOP_EN_SET, 1);
        p.scan();
        for _ in 0..100 {
            assert!(shared.raise(4));
            p.scan();
            assert!(p.rearm());
            assert_eq!(count(&mut msi), 2);
            assert!(!p.rearm(), "the second handler finds it pending too: a retry");
            store(&p, LEAF, 0x10);
            assert!(!p.rearm());
            assert!(!p.tick(Instant::now() + Duration::from_secs(1)), "the retry ended with the ack");
            assert_eq!(count(&mut msi), 0);
        }
        assert_eq!(p.stats.msi_retry.load(Ordering::Relaxed), 0);
    }

    /// A vector the guest never services, re-armed at every MSI (C74, C78): the MSIs back
    /// off to the watchdog's rate and nothing is withdrawn; the first ack ends the backoff.
    #[test]
    fn tagged_rearm_does_not_storm() {
        let (p, shared, mut msi, _) = page(tagged_rearm());
        p.set_hint_vectors(&[4]);
        store(&p, LEAF_EN_SET, 0x10);
        store(&p, TOP_EN_SET, 1);
        p.scan();
        assert!(shared.raise(4));
        p.scan();
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut at = Vec::new();
        for n in 0..1000 {
            p.tick(ms(n));
            while count(&mut msi) != 0 {
                at.push(n);
                p.rearm_tagged(ms(n));
            }
        }
        assert_eq!(at[..8], [0, 0, 1, 3, 7, 15, 25, 35], "the raise, the re-arm, the retries");
        assert_eq!(at.len(), 104);
        assert_eq!(p.stats.msi_rearm.load(Ordering::Relaxed), 1);
        assert_eq!(p.stats.msi_retry.load(Ordering::Relaxed), 102);
        assert_eq!(p.stats.withdrawn.load(Ordering::Relaxed), 0);
        assert_eq!(load(&p, LEAF), 0x10 | TAG, "still pending");
        // A guest that re-arms in a loop without an interrupt sends no MSI by it and does
        // not put the retry (from 995 ms) off either.
        for n in 1000..1005 {
            for _ in 0..1000 {
                assert!(!p.rearm_tagged(ms(n)));
            }
            assert!(!p.tick(ms(n)));
        }
        assert_eq!(count(&mut msi), 0);
        assert!(p.tick(ms(1005)));
        assert_eq!(count(&mut msi), 1);
        store(&p, LEAF, 0x10);
        assert!(!p.rearm());
        assert!(shared.raise(4));
        p.scan();
        assert!(p.rearm(), "at once again");
        assert_eq!(count(&mut msi), 2);
    }

    /// A pending retry respects a mask the guest has set since, keeps to the watchdog's
    /// period then, and does not survive a reset. With MSI off nothing is sent.
    #[test]
    fn tagged_rearm_retry_ends_with_a_mask_or_a_reset() {
        let (p, shared, mut msi, _) = page(tagged_rearm());
        let raise_and_retry = || {
            store(&p, LEAF_EN_SET + 24, 1);
            store(&p, TOP_EN_SET, 0xFFFF_FFFE);
            p.scan();
            assert!(shared.raise(192));
            p.scan();
            let t0 = Instant::now();
            assert!(p.rearm_tagged(t0) && !p.rearm_tagged(t0));
            t0
        };
        let t0 = raise_and_retry();
        assert_eq!(count(&mut msi), 2);
        store(&p, TOP_EN_CLEAR, 8);
        p.scan();
        assert!(!p.tick(t0 + Duration::from_millis(9)), "masked");
        assert!(p.tick(t0 + Duration::from_millis(10)), "the watchdog, as ever");
        assert_eq!(count(&mut msi), 1);
        assert!(!p.rearm(), "and the mask is still known");
        store(&p, TOP_EN_SET, 0xFFFF_FFFE);
        assert!(p.scan().msi, "the unmasking store");
        assert!(!p.tick(t0 + Duration::from_millis(11)), "the retry ended with that MSI");
        store(&p, LEAF + 24, 1);
        p.scan();
        count(&mut msi);

        let t0 = raise_and_retry();
        assert_eq!(count(&mut msi), 2);
        p.reset();
        assert!(!p.tick(t0 + Duration::from_millis(1)) && !p.tick(t0 + Duration::from_secs(1)));
        assert!(!p.rearm(), "nothing pending after the reset");
        assert_eq!(count(&mut msi), 0);

        shared.set_msi_enabled(false);
        store(&p, LEAF_EN_SET + 24, 1);
        store(&p, TOP_EN_SET, 0xFFFF_FFFE);
        p.scan();
        assert!(shared.raise(192));
        assert!(!p.scan().msi && !p.rearm());
        assert_eq!(count(&mut msi), 0);
        assert_eq!(p.stats.msi_refused.load(Ordering::Relaxed), 2);
    }

    /// A guest store that lands between the reactor's read and its write-back is kept
    /// and applied by the next scan.
    #[test]
    fn a_store_racing_the_write_back_is_kept() {
        let (p, shared, _msi, _) = page(Config::default());
        assert!(shared.raise(4));
        assert!(shared.raise(5));
        p.scan();
        assert_eq!(load(&p, LEAF), 0x30 | TAG);
        // The first ack is in the snapshot; the second lands after it, before the
        // write-back. The write-back must not overwrite it.
        store(&p, LEAF, 0x10);
        let s = p.scan_racing(&mut || store(&p, LEAF, 0x20));
        assert!(s.work);
        assert_eq!(p.stats.cas_retries.load(Ordering::Relaxed), 1);
        assert_eq!(load(&p, LEAF), 0x20, "the racing store is still there");
        assert_eq!(p.model().leaf[0], 0x20);
        assert!(p.dirty());
        p.scan();
        assert_eq!(p.model().leaf[0], 0);
        assert_eq!(load(&p, LEAF), TAG);
        assert_eq!(p.stats.acks.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn start_up_refusals() {
        let (p, _, _, _) = page(Config::default());
        let none = |_: u64| false;
        assert!(p.check(&none, 0x800, &[1, 4, 156, 192, 199]).is_ok());
        assert!(p
            .check(&none, 0x800, &[159])
            .unwrap_err()
            .contains("bit 31"));
        assert!(p.check(&none, 0x2000, &[]).is_err());
        let owns_pmc = |off: u64| off == 0x200;
        assert!(p
            .check(&owns_pmc, 0x800, &[])
            .unwrap_err()
            .contains("0x200"));
        // The tree's own registers and the boot constants are expected owners.
        let owns_tree = |off: u64| (BASE..BASE + 0x800).contains(&off) || off == 0;
        assert!(p.check(&owns_tree, 0x800, &[]).is_ok());
        let owns_after_tree = |off: u64| off == BASE + 0x900;
        assert!(p.check(&owns_after_tree, 0x800, &[]).is_err());
        assert!(IntrPage::create(
            16 << 20,
            BASE + 4,
            identity(),
            IntrShared::new(),
            Config::default()
        )
        .is_err());
        assert!(IntrPage::create(
            16 << 20,
            0,
            identity(),
            IntrShared::new(),
            Config::default()
        )
        .is_err());
    }

    /// The real TU106 model: no register of page 0 or of the rest of the tree page is
    /// owned by the boot model, and no table vector sits at a tag.
    #[test]
    fn tu106_pages_are_free() {
        let f = crate::fixture::rtx2070();
        let d = f.chip.data();
        let bar0 = crate::bar0::Bar0::new(f.chip, vec![0x55, 0xAA], None).with_boot_model(
            crate::boot::BootModel::new(
                f.chip,
                crate::fb::FbLayout::plain(4 << 30),
                f.identity(4 << 30),
            ),
        );
        let (p, _, _, _) = page(Config::default());
        let mut vectors: Vec<u32> = d
            .interrupts
            .entries
            .iter()
            .flat_map(|e| [e.vector_stall, e.vector_nonstall])
            .collect();
        vectors.push(156);
        p.check(
            &|off| bar0.model_owns(off),
            d.registers.intr_tree_size,
            &vectors,
        )
        .unwrap();
        assert_eq!(d.registers.intr_tree, BASE);
    }

    /// The hook in a real reactor: a spinning one applies an ack; a hybrid one that
    /// blocked wakes on a raise and writes the MSI.
    #[test]
    fn hook_in_the_reactor() {
        use crate::poll::{Config as PollConfig, Mode, Pin, Reactor};
        for mode in [
            Mode::Spin,
            Mode::Hybrid {
                idle: Duration::from_micros(50),
            },
        ] {
            let shared = IntrShared::new();
            let (msi_w, mut msi_r) = eventfd();
            shared.set_msi_fd(Some(msi_w));
            shared.set_msi_enabled(true);
            let p = IntrPage::create(
                16 << 20,
                BASE,
                identity(),
                shared.clone(),
                Config::default(),
            )
            .unwrap();
            let (hook, wake) = PageHook::new(p.clone()).unwrap();
            shared.attach_page(wake);
            // One doorbell eventfd, as the token pool would give.
            let (_db_w, db_r) = eventfd();
            let r = Reactor::new(
                "t",
                PollConfig {
                    mode,
                    pin: Pin::None,
                },
                None,
            )
            .unwrap();
            let stats = r
                .spawn_hooked(vec![db_r], |_, _, _| {}, Some(Box::new(hook)))
                .unwrap();
            std::thread::sleep(Duration::from_millis(5));
            assert!(shared.raise(4));
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut got = 0;
            while got == 0 && Instant::now() < deadline {
                got = count(&mut msi_r);
                std::thread::yield_now();
            }
            assert_eq!(got, 1, "{mode:?}");
            assert_eq!(load(&p, LEAF), 0x10 | TAG);
            store(&p, LEAF, 0x10);
            let deadline = Instant::now() + Duration::from_secs(5);
            while load(&p, LEAF) != TAG && Instant::now() < deadline {
                std::thread::yield_now();
            }
            assert_eq!(load(&p, LEAF), TAG, "{mode:?}: the ack was applied");
            stats.stop.store(true, Ordering::Relaxed);
            assert!(shared.raise(4), "wakes a blocked reactor so it can stop");
        }
    }
}
