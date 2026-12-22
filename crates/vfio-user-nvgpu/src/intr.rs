// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The CPU interrupt tree of the virtual-function window (docs/caraxes/
//! kernel-rm-hw-surface.md §C, `dev_vm.h`): 8 leaf registers of 32 vectors,
//! leaf enables, one top register whose bit s summarizes subtree s (leaves 2s
//! and 2s+1), and a top enable. `LEAF_TRIGGER` raises a vector by software; the
//! driver's environment self-test fires vector 129 and expects an MSI. The tree's
//! base is the chip's (`registers.intr_tree`); the layout below is relative to it.

use std::fs::File;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

pub(crate) const LEAF: u64 = 0x000;
pub(crate) const LEAF_EN_SET: u64 = 0x200;
pub(crate) const LEAF_EN_CLEAR: u64 = 0x400;
pub(crate) const TOP: u64 = 0x600;
pub(crate) const TOP_EN_SET: u64 = 0x608;
pub(crate) const TOP_EN_CLEAR: u64 = 0x610;
pub(crate) const LEAF_TRIGGER: u64 = 0x640;
pub const LEAVES: usize = 8;

/// Vectors raised from outside the server thread (E5b part 2: the host OS-event thread
/// of `mirror.rs` turns a GR0/CE non-stall interrupt of the physical GPU into the
/// guest's vector, cuda-path.md §5.2). The thread sets the bit here and signals the MSI
/// eventfd itself; the tree folds the bits into its leaves at the guest's next access.
#[derive(Default)]
pub struct IntrShared {
    pending: [AtomicU32; LEAVES],
    /// Captured by asynchronous producers; a reset barrier retires their token.
    producer_generation: AtomicU64,
    /// The VMM owns the exact tree/MSI after local-IRQ PREPARE.
    remote_owner: AtomicBool,
    msi_fd: Mutex<Option<File>>,
    msi_enabled: AtomicBool,
    /// Serializes raises with changes that make MSI delivery available.
    delivery: Mutex<()>,
    /// Counters for the summary: vectors raised, MSIs written, host RC events seen.
    pub raised: AtomicU64,
    pub msis: AtomicU64,
    pub coalesced: AtomicU64,
    pub rc_events: AtomicU64,
    /// Lines the event thread wants in the trace (drained by the server thread).
    pub notes: Mutex<crate::limits::NoteRing>,
    /// Nobody reads the notes (no trace): the callers do not even format them.
    pub notes_off: AtomicBool,
    /// The interrupt page (host execution, intr_page.rs): when set, a raise does
    /// not write the MSI itself but hands the vector to the reactor, which writes the
    /// page first and then the MSI.
    page: Mutex<Option<File>>,
    page_mode: AtomicBool,
    /// A vector was raised since the reactor last folded them in.
    pub(crate) page_raised: AtomicBool,
    /// A raise asked for an MSI (the trapped path would have written one).
    pub(crate) page_msi: AtomicBool,
    /// The direct completion (intr_page.rs `DIRECT_ENV`): the raising thread folds the
    /// vector into the page and writes the MSI itself, in the page's order (page stores,
    /// then the eventfd), instead of waking the reactor to do it.
    direct: OnceLock<Weak<crate::intr_page::IntrPage>>,
    /// Raises the direct completion folded on the raising thread.
    pub direct_scans: AtomicU64,
    /// Per vector of leaves 0 and 1 (the engines' non-stall vectors among them): raises,
    /// the raises that found the vector idle, the guest's acks of it, raises dropped while
    /// muted (intr_page.rs), and the time from the raise that made it pending to the ack
    /// (docs/research/windows-findings.md, the NVENC async timeout).
    vec: Vectors,
    epoch: OnceLock<std::time::Instant>,
}

/// [`VectorStats`] of vectors 0-63.
struct Vectors([VectorStats; 64]);

impl Default for Vectors {
    fn default() -> Self {
        Vectors(std::array::from_fn(|_| VectorStats::default()))
    }
}

/// One vector's counters ([`IntrShared::vector_summary`]).
#[derive(Default)]
struct VectorStats {
    raised: AtomicU64,
    fresh: AtomicU64,
    acked: AtomicU64,
    muted: AtomicU64,
    pending_since_ns: AtomicU64,
    ack_ns: AtomicU64,
    ack_max_ns: AtomicU64,
}

impl IntrShared {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Keep a duplicate of the client's MSI eventfd for raising from the thread.
    pub fn set_msi_fd(&self, fd: Option<File>) {
        let _delivery = self.delivery.lock().unwrap();
        if self.remote_owner.load(Ordering::Acquire) {
            drop(fd);
            return;
        }
        let mut slot = self.msi_fd.lock().unwrap();
        let became_available = slot.is_none() && fd.is_some();
        *slot = fd;
        drop(slot);
        if became_available && !self.page_mode.load(Ordering::SeqCst) && self.pending() {
            self.signal_msi_locked();
        }
    }

    /// Mirror the PCI MSI enable bit, replaying one MSI when pending work becomes
    /// deliverable. Pending bits stay set until the guest reads the interrupt tree.
    pub fn set_msi_enabled(&self, enabled: bool) {
        let _delivery = self.delivery.lock().unwrap();
        let was = self.msi_enabled.swap(enabled, Ordering::SeqCst);
        if enabled
            && !was
            && !self.remote_owner.load(Ordering::Acquire)
            && !self.page_mode.load(Ordering::SeqCst)
            && self.pending()
        {
            self.signal_msi_locked();
        }
    }

    /// Function-level reset: the vectors raised before it and not yet folded into the
    /// tree (or read by the guest) go with the rest of the interrupt state. Returns the
    /// vectors dropped, per leaf, for the trace.
    pub fn reset_pending(&self) -> [u32; LEAVES] {
        let _delivery = self.delivery.lock().unwrap();
        self.page_raised.store(false, Ordering::SeqCst);
        self.page_msi.store(false, Ordering::SeqCst);
        std::array::from_fn(|i| self.pending[i].swap(0, Ordering::SeqCst))
    }

    fn pending(&self) -> bool {
        self.pending
            .iter()
            .any(|p| p.load(Ordering::SeqCst) != 0)
    }

    /// Raise `vector` from any thread: mark it pending and write the MSI eventfd when
    /// the guest has MSI enabled. A vector that is already pending (the guest has not
    /// read its leaf since the last raise) costs no second MSI: a host engine's
    /// non-stall interrupt fires for every client's work on that engine (31927 GR0
    /// events in three minutes from the host desktop, measured 2026-09-23), and the
    /// guest kernel re-checks all its waiters on one interrupt anyway. Returns whether
    /// an MSI was written.
    pub fn raise(&self, vector: u32) -> bool {
        self.raise_in_generation(self.producer_generation(), vector)
    }

    pub fn producer_generation(&self) -> u64 {
        self.producer_generation.load(Ordering::Acquire)
    }

    /// After old producer threads have stopped, retire any in-flight callback
    /// that may finish later (notably the display ticker's driver outcome).
    pub fn advance_producer_generation(&self) -> u64 {
        let _delivery = self.delivery.lock().unwrap();
        self.producer_generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn begin_remote_owner(&self) {
        let _delivery = self.delivery.lock().unwrap();
        self.remote_owner.store(true, Ordering::Release);
        *self.msi_fd.lock().unwrap() = None;
    }

    pub fn remote_owner(&self) -> bool {
        self.remote_owner.load(Ordering::Acquire)
    }

    pub fn raise_in_generation(&self, generation: u64, vector: u32) -> bool {
        let delivery = self.delivery.lock().unwrap();
        if generation != self.producer_generation.load(Ordering::Acquire) {
            return false;
        }
        let leaf = (vector / 32) as usize;
        self.raised.fetch_add(1, Ordering::Relaxed);
        crate::profile::window("interrupts: vector raises", 0);
        self.note_raise(vector);
        if leaf < LEAVES {
            let bit = 1u32 << (vector % 32);
            if self.pending[leaf].fetch_or(bit, Ordering::SeqCst) & bit != 0 {
                self.coalesced.fetch_add(1, Ordering::Relaxed);
                crate::profile::window("interrupts: raises coalesced while pending", 0);
                return false;
            }
        }
        if self.page_mode.load(Ordering::SeqCst) {
            // The reactor folds the vector into the page and signals the MSI after it.
            self.page_msi.store(true, Ordering::SeqCst);
            self.page_raised.store(true, Ordering::SeqCst);
            // The direct completion: the reactor's scan on this thread. The page's mutex
            // orders it against the reactor's; whichever takes the raised flag writes the
            // page and then the MSI. Without the page (dropped): the wake below.
            if let Some(p) = self.direct.get().and_then(Weak::upgrade) {
                // The scan signals the MSI through `signal_msi`, which takes `delivery`
                // itself. In page mode no availability change replays a pending vector
                // (`set_msi_fd`, `set_msi_enabled`), so the guard has done its job here.
                drop(delivery);
                p.scan();
                self.direct_scans.fetch_add(1, Ordering::Relaxed);
                // The guest answers a tagged page with stores that do not trap (its ack):
                // only an awake reactor sees them, so it wakes after the MSI.
                if p.polled() {
                    self.wake_reactor();
                }
                return true;
            }
            self.wake_reactor();
            return true;
        }
        self.signal_msi_locked()
    }

    /// Wake the interrupt page's reactor from a blocking wait.
    pub fn wake_reactor(&self) {
        use std::io::Write;
        if let Some(w) = self.page.lock().unwrap().as_mut() {
            let _ = w.write_all(&1u64.to_ne_bytes());
        }
    }

    fn now_ns(&self) -> u64 {
        self.epoch.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64
    }

    /// A raise of `vector` (before it is folded anywhere): counted, and its pending time
    /// starts when the vector was not waiting for an ack already.
    fn note_raise(&self, vector: u32) {
        let Some(v) = self.vec.0.get(vector as usize) else { return };
        v.raised.fetch_add(1, Ordering::Relaxed);
        if v.pending_since_ns.load(Ordering::Acquire) == 0 {
            v.fresh.fetch_add(1, Ordering::Relaxed);
            v.pending_since_ns.store(self.now_ns().max(1), Ordering::Release);
        }
    }

    /// The guest acknowledged (wrote 1 to clear) the bits `mask` of leaf `leaf`: counted per
    /// vector with the time since the raise that made it pending.
    pub fn note_ack(&self, leaf: usize, mask: u32) {
        if leaf >= 2 || mask == 0 {
            return;
        }
        let now = self.now_ns();
        for b in (0..32).filter(|b| mask & (1 << b) != 0) {
            let v = &self.vec.0[leaf * 32 + b];
            let since = v.pending_since_ns.swap(0, Ordering::AcqRel);
            if since != 0 {
                let d = now.saturating_sub(since);
                v.acked.fetch_add(1, Ordering::Relaxed);
                v.ack_ns.fetch_add(d, Ordering::Relaxed);
                v.ack_max_ns.fetch_max(d, Ordering::Relaxed);
            }
        }
    }

    /// Raises of the bits `mask` of leaf `leaf` dropped while muted (intr_page.rs): their
    /// pending time ends without an ack.
    pub fn note_muted(&self, leaf: usize, mask: u32) {
        if leaf >= 2 {
            return;
        }
        for b in (0..32).filter(|b| mask & (1 << b) != 0) {
            let v = &self.vec.0[leaf * 32 + b];
            v.muted.fetch_add(1, Ordering::Relaxed);
            v.pending_since_ns.store(0, Ordering::Release);
        }
    }

    /// The exit summary's line: every vector raised, with its acks and ack times; a vector
    /// the guest never acknowledges is one its interrupt handler does not service.
    pub fn vector_summary(&self) -> Option<String> {
        let parts: Vec<String> = self
            .vec
            .0
            .iter()
            .enumerate()
            .filter(|(_, v)| v.raised.load(Ordering::Relaxed) > 0)
            .map(|(i, v)| {
                let acked = v.acked.load(Ordering::Relaxed);
                format!(
                    "{i}: {} raise(s), {} from idle, {} ack(s) (mean {} us, max {} us){}{}",
                    v.raised.load(Ordering::Relaxed),
                    v.fresh.load(Ordering::Relaxed),
                    acked,
                    v.ack_ns.load(Ordering::Relaxed) / acked.max(1) / 1000,
                    v.ack_max_ns.load(Ordering::Relaxed) / 1000,
                    match v.muted.load(Ordering::Relaxed) {
                        0 => String::new(),
                        n => format!(", {n} dropped while muted"),
                    },
                    if v.pending_since_ns.load(Ordering::Relaxed) != 0 { ", pending now" } else { "" }
                )
            })
            .collect();
        (!parts.is_empty()).then(|| {
            format!(
                "interrupt vectors by the guest's acks (0-3 GSP/FIFO/TMR, 4 GR0, 5-7 CE2-CE4, 8 NVDEC0, 9 NVENC0, 32+ leaf 1): {}",
                parts.join("; ")
            )
        })
    }

    /// Hand raises to the interrupt page's reactor from now on: `wake` is an eventfd in
    /// the reactor's epoll set (intr_page.rs).
    pub fn attach_page(&self, wake: File) {
        *self.page.lock().unwrap() = Some(wake);
        self.page_mode.store(true, Ordering::SeqCst);
    }

    /// Fold raises into `page` on the raising thread from now on (the direct completion).
    /// Needs [`IntrShared::attach_page`] first; false when refused or already set.
    pub fn attach_direct(&self, page: &Arc<crate::intr_page::IntrPage>) -> bool {
        self.page_mode() && self.direct.set(Arc::downgrade(page)).is_ok()
    }

    /// Whether the direct completion is attached.
    pub fn direct(&self) -> bool {
        self.direct.get().is_some()
    }

    /// Whether raises go to the interrupt page.
    pub fn page_mode(&self) -> bool {
        self.page_mode.load(Ordering::Relaxed)
    }

    /// Write the MSI eventfd when the guest has MSI enabled; whether it was written.
    pub fn signal_msi(&self) -> bool {
        let _delivery = self.delivery.lock().unwrap();
        self.signal_msi_locked()
    }

    fn signal_msi_locked(&self) -> bool {
        use std::io::Write;
        if self.remote_owner.load(Ordering::Acquire) {
            return false;
        }
        if !self.msi_enabled.load(Ordering::Relaxed) {
            return false;
        }
        let mut g = self.msi_fd.lock().unwrap();
        let Some(f) = g.as_mut() else { return false };
        if f.write_all(&1u64.to_le_bytes()).is_ok() {
            self.msis.fetch_add(1, Ordering::Relaxed);
            crate::profile::window("interrupts: MSIs written", 0);
            true
        } else {
            false
        }
    }

    pub fn note(&self, s: String) {
        self.note_with(|| s);
    }

    /// [`Self::note`] with a line made only when somebody reads it.
    pub fn note_with(&self, line: impl FnOnce() -> String) {
        if !self.notes_off.load(Ordering::Relaxed) {
            self.notes.lock().unwrap().push(line());
        }
    }

    pub fn take_notes(&self) -> Vec<String> {
        self.notes.lock().unwrap().take()
    }

    pub(crate) fn take_pending(&self, leaf: usize) -> u32 {
        self.pending[leaf].swap(0, Ordering::SeqCst)
    }
}

pub struct IntrTree {
    base: u64,
    size: u64,
    leaf: [u32; LEAVES],
    leaf_en: [u32; LEAVES],
    top_en: u32,
    /// Set when a change made `TOP & TOP_EN` non-zero (edge); the device turns it into an MSI.
    msi_pending: bool,
    shared: Option<Arc<IntrShared>>,
}

impl IntrTree {
    pub fn new(base: u64, size: u64) -> Self {
        IntrTree {
            base,
            size,
            leaf: [0; LEAVES],
            leaf_en: [0; LEAVES],
            top_en: 0,
            msi_pending: false,
            shared: None,
        }
    }

    /// Fold vectors raised from other threads into the leaves on every access.
    pub fn with_shared(mut self, shared: Arc<IntrShared>) -> Self {
        self.shared = Some(shared);
        self
    }

    fn merge(&mut self) {
        if let Some(s) = &self.shared {
            for i in 0..LEAVES {
                self.leaf[i] |= s.take_pending(i);
            }
        }
    }

    pub fn handles(&self, off: u64) -> bool {
        (self.base..self.base + self.size).contains(&off)
    }

    /// Pending subtrees: bit s when an enabled vector of leaf 2s or 2s+1 is pending.
    pub fn top(&self) -> u32 {
        let mut t = 0u32;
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

    fn asserted(&self) -> bool {
        self.top() & self.top_en != 0
    }

    fn edge(&mut self, before: bool) {
        if !before && self.asserted() {
            self.msi_pending = true;
        }
    }

    /// Raise `vector` (0..255).
    pub fn trigger(&mut self, vector: u32) {
        if self.shared.as_ref().is_some_and(|shared| shared.remote_owner()) {
            // Headless BootModel::post_events raises the GSP stall vector here.
            // Once the VMM owns the exact page, this is a typed host cause and
            // must enter the same pending Fold as host non-stall completions.
            self.shared.as_ref().unwrap().raise(vector);
            return;
        }
        let before = self.asserted();
        let leaf = (vector / 32) as usize;
        if leaf < LEAVES {
            self.leaf[leaf] |= 1 << (vector % 32);
        }
        self.edge(before);
    }

    pub fn take_msi(&mut self) -> bool {
        std::mem::take(&mut self.msi_pending)
    }

    pub fn read32(&mut self, off: u64) -> u32 {
        self.merge();
        let r = off - self.base;
        match r {
            o if (LEAF..LEAF + 4 * LEAVES as u64).contains(&o) => {
                self.leaf[((o - LEAF) / 4) as usize]
            }
            o if (LEAF_EN_SET..LEAF_EN_SET + 4 * LEAVES as u64).contains(&o) => {
                self.leaf_en[((o - LEAF_EN_SET) / 4) as usize]
            }
            o if (LEAF_EN_CLEAR..LEAF_EN_CLEAR + 4 * LEAVES as u64).contains(&o) => {
                self.leaf_en[((o - LEAF_EN_CLEAR) / 4) as usize]
            }
            TOP => self.top(),
            TOP_EN_SET | TOP_EN_CLEAR => self.top_en,
            _ => 0,
        }
    }

    pub fn write32(&mut self, off: u64, v: u32) -> Option<String> {
        self.merge();
        let r = off - self.base;
        let before = self.asserted();
        let note = match r {
            o if (LEAF..LEAF + 4 * LEAVES as u64).contains(&o) => {
                // Write 1 to clear.
                let i = ((o - LEAF) / 4) as usize;
                if let Some(s) = &self.shared {
                    s.note_ack(i, v & self.leaf[i]);
                }
                self.leaf[i] &= !v;
                None
            }
            o if (LEAF_EN_SET..LEAF_EN_SET + 4 * LEAVES as u64).contains(&o) => {
                self.leaf_en[((o - LEAF_EN_SET) / 4) as usize] |= v;
                None
            }
            o if (LEAF_EN_CLEAR..LEAF_EN_CLEAR + 4 * LEAVES as u64).contains(&o) => {
                self.leaf_en[((o - LEAF_EN_CLEAR) / 4) as usize] &= !v;
                None
            }
            TOP_EN_SET => {
                self.top_en |= v;
                None
            }
            TOP_EN_CLEAR => {
                self.top_en &= !v;
                None
            }
            LEAF_TRIGGER => {
                let vector = v & 0xFFF;
                self.trigger(vector);
                Some(format!(
                    "intr trigger vector {vector}: leaf {} bit {} (enabled {}, top {:#x} & en {:#x})",
                    vector / 32,
                    vector % 32,
                    (self.leaf_en.get((vector / 32) as usize).copied().unwrap_or(0) >> (vector % 32)) & 1 == 1,
                    self.top(),
                    self.top_en
                ))
            }
            _ => None,
        };
        self.edge(before);
        note
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The per-vector counters (the NVENC async timeout, windows-findings.md): a raise that
    /// finds the vector idle starts its pending time, a second raise before the ack does not,
    /// the guest's ack ends it; a vector the guest never acknowledges shows raises and no ack.
    #[test]
    fn vectors_count_raises_and_the_guests_acks() {
        let s = IntrShared::new();
        assert!(s.vector_summary().is_none());
        s.raise(9);
        s.raise(9);
        s.raise(4);
        s.note_ack(0, 1 << 9);
        s.raise(9);
        let l = s.vector_summary().unwrap();
        assert!(l.contains("4: 1 raise(s), 1 from idle, 0 ack(s)"), "{l}");
        assert!(l.contains("9: 3 raise(s), 2 from idle, 1 ack(s)"), "{l}");
        assert!(l.contains("pending now"), "{l}");
        s.note_muted(0, 1 << 9);
        assert!(s.vector_summary().unwrap().contains("1 dropped while muted"));
    }
    use std::io::Read;

    const BASE: u64 = 0x00B8_1000;

    fn eventfd() -> (File, File) {
        // SAFETY: a fresh eventfd, immediately wrapped in an owned File.
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK) };
        assert!(fd >= 0);
        // SAFETY: `fd` is fresh and owned by this test.
        let writer = unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(fd) };
        (writer.try_clone().unwrap(), writer)
    }

    fn read_eventfd(mut reader: File) -> u64 {
        let mut b = [0u8; 8];
        assert_eq!(reader.read(&mut b).unwrap(), 8);
        u64::from_le_bytes(b)
    }

    #[test]
    fn pending_vector_is_replayed_once_when_msi_is_enabled() {
        let shared = IntrShared::new();
        let (reader, writer) = eventfd();
        shared.set_msi_fd(Some(writer));

        assert!(!shared.raise(4));
        shared.set_msi_enabled(true);
        // Repeating the same state transition must not duplicate the replay.
        shared.set_msi_enabled(true);
        assert_eq!(read_eventfd(reader), 1);
        assert_eq!(shared.msis.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn pending_vector_is_replayed_once_when_eventfd_is_installed() {
        let shared = IntrShared::new();
        shared.set_msi_enabled(true);
        assert!(!shared.raise(4));

        let (reader, writer) = eventfd();
        shared.set_msi_fd(Some(writer));
        assert_eq!(read_eventfd(reader), 1);
        assert_eq!(shared.msis.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn transition_before_raise_delivers_only_the_raise() {
        // Together with the two replay-order tests above, this covers both sides of the
        // race. `delivery` serializes the pending fetch_or with each availability change:
        // the transition either observes the bit and replays it, or the later raise
        // observes the available MSI and delivers it itself.
        let shared = IntrShared::new();
        let (reader, writer) = eventfd();
        shared.set_msi_fd(Some(writer));
        shared.set_msi_enabled(true);
        assert!(shared.raise(4));
        assert_eq!(read_eventfd(reader), 1);
        assert_eq!(shared.msis.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn self_test_vector_raises_msi_when_enabled() {
        let mut t = IntrTree::new(BASE, 0x800);
        assert!(t.handles(BASE + 0x7FC) && !t.handles(BASE + 0x800));
        t.write32(BASE + LEAF_TRIGGER, 129);
        assert_eq!(t.read32(BASE + LEAF + 16), 1 << 1);
        assert_eq!(t.read32(BASE + TOP), 0);
        assert!(!t.take_msi());
        t.write32(BASE + LEAF_EN_SET + 16, 1 << 1);
        assert_eq!(t.read32(BASE + TOP), 1 << 2);
        assert!(!t.take_msi());
        t.write32(BASE + TOP_EN_SET, 1 << 2);
        assert!(t.take_msi());
        assert!(!t.take_msi());
        t.write32(BASE + LEAF + 16, 1 << 1);
        assert_eq!(t.read32(BASE + TOP), 0);
        t.write32(BASE + LEAF_TRIGGER, 129);
        assert!(t.take_msi());
        t.write32(BASE + LEAF_EN_CLEAR + 16, 0xFFFF_FFFF);
        assert_eq!(t.read32(BASE + LEAF_EN_SET + 16), 0);
        t.write32(BASE + TOP_EN_CLEAR, 0xFFFF_FFFF);
        assert_eq!(t.read32(BASE + TOP_EN_SET), 0);
    }

    /// A vector raised from another thread lands in its leaf at the next access and
    /// writes the MSI eventfd when MSI is enabled.
    #[test]
    fn shared_vectors_reach_the_leaves_and_the_msi() {
        let shared = IntrShared::new();
        let mut t = IntrTree::new(BASE, 0x800).with_shared(shared.clone());
        // No MSI fd, MSI disabled: pending only; a second raise before the guest reads
        // the leaf is coalesced.
        assert!(!shared.raise(5));
        assert!(!shared.raise(5));
        assert_eq!(shared.coalesced.load(Ordering::Relaxed), 1);
        assert_eq!(t.read32(BASE + LEAF), 1 << 5);
        assert_eq!(shared.raised.load(Ordering::Relaxed), 2);
        // With an eventfd and MSI enabled, the write lands.
        // SAFETY: a fresh eventfd owned by the test.
        let efd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK) };
        assert!(efd >= 0);
        // SAFETY: `efd` is a valid fd we own.
        shared.set_msi_fd(Some(unsafe {
            <File as std::os::fd::FromRawFd>::from_raw_fd(efd)
        }));
        shared.set_msi_enabled(true);
        let raised = std::thread::spawn({
            let s = shared.clone();
            move || s.raise(6)
        })
        .join()
        .unwrap();
        assert!(raised);
        let mut b = [0u8; 8];
        // SAFETY: reading our own eventfd through a duplicated fd.
        let mut f = unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(libc::dup(efd)) };
        assert_eq!(f.read(&mut b).unwrap(), 8);
        assert_eq!(u64::from_le_bytes(b), 1);
        t.write32(BASE + LEAF_EN_SET, 1 << 6);
        assert_eq!(t.read32(BASE + LEAF) & (1 << 6), 1 << 6);
        assert_eq!(t.read32(BASE + TOP), 1);
        // Write-1-to-clear takes it away; nothing pending remains.
        t.write32(BASE + LEAF, 1 << 6);
        assert_eq!(t.read32(BASE + LEAF) & (1 << 6), 0);
        assert_eq!(shared.msis.load(Ordering::Relaxed), 1);
        shared.note("x".into());
        assert_eq!(shared.take_notes(), vec!["x".to_string()]);
        assert!(shared.take_notes().is_empty());
    }

    /// A function-level reset drops the vectors raised before it: after the reset the
    /// guest's tree shows none of them (C64: a display raise from before the FLR).
    #[test]
    fn a_reset_drops_the_raised_vectors() {
        let shared = IntrShared::new();
        assert!(!shared.raise(6), "no MSI without an eventfd");
        assert!(!shared.raise(40));
        let dropped = shared.reset_pending();
        assert_eq!(dropped[0], 1 << 6);
        assert_eq!(dropped[1], 1 << 8);
        assert!(!shared.pending());
        let mut t = IntrTree::new(BASE, 0x1000).with_shared(shared.clone());
        t.write32(BASE + LEAF_EN_SET, 1 << 6);
        assert_eq!(t.read32(BASE + LEAF) & (1 << 6), 0);
    }
}
