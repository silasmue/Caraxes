// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The early ring (llm/design/vfio/launch-path.md §7): a pool token's doorbell reaches the card
//! before the reactor takes the device lock.
//!
//! A ring under the device lock checks whether anything stands between the guest's doorbell
//! and the card: plans to apply first, a held root, BAR2 or BAR1 bytes to write back. In a
//! loop of short kernels nothing does, and the check itself is what the kernel waits for. So
//! a full ring that found nothing *arms* its token slot, and the next doorbell of the slot is
//! written to the card at once, provided that nobody took the device lock since. Everything
//! the check reads changes only under that lock, or is asked again here
//! ([`Slots::ring`]'s `clear`).
//!
//! **Exclusion** ([`Gate`]). The early ring must not land inside another thread's hold of the
//! lock: a pool move preempts a channel there and a late doorbell would run it on moving
//! memory. Both sides write their own flag and then read the other's (sequentially
//! consistent): the holder moves `taken`, then waits while a ring is under way; the ring sets
//! `ringing`, then looks at `taken`. So a ring either sees the holder and falls back to the
//! full path, or it is finished before the holder's first action.
//!
//! **Private USERDs.** A channel whose USERD the device keeps itself (Windows, mirror.rs
//! `UserdSlot`) needs one step more than the doorbell: the guest's GPPut goes to the host's
//! page first. That page has a lock of its own, below the device lock, so the ring takes it.
//! Such a guest rings with a token of its own; the reactor keeps those, with the channels they
//! name, in [`Named`].
//!
//! **Bound.** An arm lasts [`ARMED_FOR`]; then one ring takes the full path again and does the
//! bookkeeping of those before it.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// How long a full ring's check stands.
pub const ARMED_FOR: Duration = Duration::from_millis(10);

/// Keeps early rings out of every hold of the device lock.
#[derive(Debug, Default)]
pub struct Gate {
    taken: AtomicU64,
    ringing: AtomicBool,
}

impl Gate {
    pub const fn new() -> Self {
        Gate { taken: AtomicU64::new(0), ringing: AtomicBool::new(false) }
    }

    /// The device lock was just taken: no early ring is under way when this returns, and none
    /// starts on an older arm.
    #[inline]
    pub fn taken(&self) {
        self.taken.fetch_add(1, Ordering::SeqCst);
        let mut spins = 0u32;
        while self.ringing.load(Ordering::SeqCst) {
            // The ring is one store to the card; the thread may have lost its core in it.
            spins += 1;
            if spins < 64 { std::hint::spin_loop() } else { std::thread::yield_now() }
        }
    }

    /// How often the lock was taken; stable for a thread that holds it.
    pub fn count(&self) -> u64 {
        self.taken.load(Ordering::SeqCst)
    }

    /// Run `f` if nobody took the lock since it was taken `at` times, with every later holder
    /// waiting until it returned.
    #[inline]
    fn ring(&self, at: u64, f: impl FnOnce() -> bool) -> bool {
        self.ringing.store(true, Ordering::SeqCst);
        let rung = self.taken.load(Ordering::SeqCst) == at && f();
        self.ringing.store(false, Ordering::SeqCst);
        rung
    }
}

/// The process's device lock (dlock.rs).
pub static GATE: Gate = Gate::new();

/// What a full ring found ([`crate::boot::BootModel::early_token`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Armed {
    /// The host's work-submit token of the slot's channel.
    pub token: u32,
    /// When the check has to be made again.
    pub until: Instant,
}

/// The card's doorbell page and what may change without the device lock, for the reactor.
pub struct Page {
    /// Weak: the device frees the page under the lock, when no arm stands any more.
    pub page: std::sync::Weak<nvrm_client::mem::CpuMap>,
    /// The guest's flush read marks a BAR2 sync owed without the lock (fastread.rs).
    pub flush: Option<std::sync::Arc<crate::bar2area::DeferredFlush>>,
    pub posted: std::sync::Arc<crate::ringgate::RingGate>,
    /// The guest's RAM, where the private USERDs' guest side is.
    pub mem: crate::guestmem::MemView,
}

// SAFETY: the mapping is one device page in this process; a store to it is valid from every
// thread, and `Weak` keeps it from being used after its owner unmapped it.
unsafe impl Send for Page {}

impl Page {
    /// Nothing arrived since that a doorbell must not pass.
    pub fn clear(&self) -> bool {
        !self.flush.as_ref().is_some_and(|f| f.told()) && !self.posted.has_posted()
    }

    /// Whether the mapping is still there (a device reset frees it).
    pub fn alive(&self) -> bool {
        self.page.strong_count() > 0
    }

    /// Store `token` to the card; false when the mapping is gone.
    pub fn write(&self, token: u32) -> bool {
        self.page.upgrade().map(|p| p.write_u32(crate::mirror::DOORBELL_OFFSET, token)).is_some()
    }
}

/// The token slots of one reactor thread.
#[derive(Debug, Default)]
pub struct Slots {
    armed: Vec<Option<Armed>>,
    /// The lock's count all arms stand on.
    at: u64,
    /// Early rings per slot the device has not counted yet.
    owed: Vec<u64>,
}

impl Slots {
    pub fn new(n: usize) -> Self {
        Slots { armed: vec![None; n], at: 0, owed: vec![0; n] }
    }

    /// Ring `slot` now if it is armed. `clear` is asked last, for what changes without the
    /// device lock; `write` stores the token to the
    /// card and says whether it could.
    #[inline]
    pub fn ring(&mut self, gate: &Gate, slot: usize, now: Instant, clear: impl FnOnce() -> bool, write: impl FnOnce(u32) -> bool) -> bool {
        let Some(a) = self.armed.get(slot).copied().flatten().filter(|a| now < a.until) else {
            return false;
        };
        let rung = gate.ring(self.at, || clear() && write(a.token));
        self.owed[slot] += u64::from(rung);
        rung
    }

    /// The early rings of `slot` since the last call.
    pub fn take_owed(&mut self, slot: usize) -> u64 {
        self.owed.get_mut(slot).map_or(0, std::mem::take)
    }

    /// Under the device lock after full rings: `before` is the lock's count before this
    /// thread took it, `quiet` whether nothing is pending in the device at all. The arms of
    /// the other slots stand when nobody else held the lock in between and all is quiet.
    pub fn renew(&mut self, gate: &Gate, before: u64, quiet: bool) {
        let now = gate.count();
        if !quiet || self.at != before || now != before + 1 {
            self.armed.fill(None);
        }
        self.at = now;
    }

    /// Arm `slot` (or not), after [`Self::renew`] in the same hold.
    pub fn arm(&mut self, slot: usize, a: Option<Armed>) {
        if let Some(s) = self.armed.get_mut(slot) {
            *s = a;
        }
    }
}

/// A channel with a private USERD, and the host's token for it.
pub struct Private {
    pub chid: u32,
    pub token: u32,
    pub userd: std::sync::Arc<crate::mirror::UserdSlot>,
}

impl Private {
    /// Its part of a ring; false when only the device lock can.
    fn ring(&self, mem: &crate::guestmem::GuestMemory, page: &Page) -> bool {
        self.userd.submit(mem, || page.write(self.token))
    }
}

/// The channels a guest's own token names: all of them ring.
pub type Named = std::sync::Arc<[Private]>;

/// So many tokens of channels with private USERDs are armed at a time.
const NAMED: usize = 32;

/// The early ring of the usermode page's reactor (um_page.rs), which takes the tokens from
/// memory instead of eventfds.
#[derive(Default)]
pub struct ByToken {
    /// The pool's slots, then those of `named`.
    slots: Slots,
    pool: usize,
    named: Vec<Option<(u32, Named)>>,
    /// The entry of `named` to go when all are in use.
    oldest: usize,
    /// The other channels rung lately ([`Self::beside`]).
    watched: Vec<(u32, u64, u32)>,
    page: Option<Page>,
}

impl ByToken {
    /// `tokens`: the pool's size; `NAMED` slots for private USERDs follow it.
    pub fn new(tokens: usize) -> Self {
        ByToken { slots: Slots::new(tokens + NAMED), pool: tokens, named: (0..NAMED).map(|_| None).collect(), ..Default::default() }
    }

    fn slot(&self, token: u32) -> Option<usize> {
        if crate::tokens::is_pool_token(token, self.pool) {
            return Some((token - crate::tokens::TOKEN_BASE) as usize);
        }
        let i = self.named.iter().position(|n| n.as_ref().is_some_and(|(t, _)| *t == token))?;
        Some(self.pool + i)
    }

    /// The channels behind `slot`, when it is one of `named`.
    fn named(&self, slot: usize) -> Option<&Named> {
        self.named.get(slot.checked_sub(self.pool)?)?.as_ref().map(|(_, n)| n)
    }

    /// The slot for `token`'s channels `n`, instead of the oldest one's if there is no other.
    fn name(&mut self, token: u32, n: Named) -> usize {
        let i = self.slot(token).map(|s| s - self.pool)
            .or_else(|| self.named.iter().position(Option::is_none))
            .unwrap_or_else(|| {
                self.oldest = (self.oldest + 1) % self.named.len();
                self.oldest
            });
        self.named[i] = Some((token, n));
        self.pool + i
    }

    /// Ring the channel of `token` before the device lock, if it is armed.
    #[inline]
    pub fn ring(&mut self, token: u32) -> bool {
        let (Some(slot), Some(page)) = (self.slot(token), &self.page) else {
            return false;
        };
        let now = Instant::now();
        let Some(named) = self.named(slot).cloned() else {
            return self.slots.ring(&GATE, slot, now, || page.clear(), |t| page.write(t));
        };
        let mem = page.mem.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let rung = self.slots.ring(&GATE, slot, now, || page.clear(), |_| named.iter().all(|c| c.ring(&mem, page)));
        if rung {
            crate::flight::note("early ring", token.into(), 0);
            named.iter().for_each(|c| c.userd.harvest_after_ring(&mem));
        }
        rung
    }

    /// After a doorbell was served: did the guest write it over another one? The page holds one,
    /// and a guest that rings two channels at once is quicker than the reactor, so the follow-up
    /// scan (um_page.rs) used to find the first one 50 us to 1 ms later. This looks at the GPPuts of
    /// the channels in use, all in guest RAM, and rings what is armed. True: another one waits
    /// that needs the device lock. Only for guests with private USERDs; for the others a look is a
    /// read of the card.
    pub fn beside(&mut self) -> bool {
        let Some(page) = self.page.as_ref().filter(|_| self.named.iter().any(Option::is_some)) else {
            return false;
        };
        let mem = page.mem.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let mut more = self.watched.iter().any(|&(_, at, seen)| mem.read_u32(at).is_some_and(|put| put != seen));
        for i in 0..self.named.len() {
            let waits = self.named[i].as_ref().filter(|(_, n)| n.iter().any(|c| c.userd.pending(&mem))).map(|(t, _)| *t);
            more |= waits.is_some_and(|t| !self.ring(t));
        }
        more
    }

    /// Look for doorbells that were lost, under the device lock taken when [`Gate::count`] was
    /// `before`: an armed channel with entries the card has not fetched is rung again, which
    /// costs one store and does no harm to one that is merely busy, and one without an arm is
    /// rung in full. `None` when this cannot tell: that takes the full scan.
    pub fn scan(&mut self, d: &mut crate::device::Device, before: u64) -> Option<usize> {
        let quiet = d.early_quiet();
        self.slots.renew(&GATE, before, quiet);
        let page = self.page.as_ref().filter(|p| quiet && p.alive() && p.clear())?;
        let (mut rung, mut armed, mut named) = (0, Vec::new(), Vec::new());
        for (slot, a) in self.slots.armed.iter().enumerate() {
            let Some(a) = a else { continue };
            if let Some(n) = self.named(slot) {
                let mem = page.mem.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                named.extend(n.iter().map(|c| c.chid));
                rung += n.iter().filter(|c| c.userd.pending(&mem) && c.ring(&mem, page)).count();
                continue;
            }
            armed.push(slot);
            if d.early_unfetched(slot)? && page.write(a.token) {
                rung += 1;
            }
        }
        let lost = d.early_others_pending(&armed, &named);
        if !lost.is_empty() {
            self.settle(d);
            d.ring_lost(&lost);
            self.renew(d, before, None);
        }
        Some(rung + lost.len())
    }

    /// Before a full ring of `token` or a scan (`None`), under the device lock: count the early
    /// rings since the last one.
    pub fn settle(&mut self, d: &mut crate::device::Device) {
        for slot in 0..self.slots.owed.len() {
            let n = self.slots.take_owed(slot);
            match self.named(slot) {
                _ if n == 0 => {}
                Some(c) => c.iter().for_each(|c| d.note_early_of(c.chid, n)),
                None => d.note_early(slot, n),
            }
        }
    }

    /// After it, in the same hold; `before` is [`Gate::count`] before this thread took the lock.
    pub fn renew(&mut self, d: &mut crate::device::Device, before: u64, token: Option<u32>) {
        let quiet = d.early_quiet();
        self.slots.renew(&GATE, before, quiet);
        if !self.named.is_empty() {
            self.watched = d.early_watch();
            self.watched.retain(|w| !self.named.iter().flatten().any(|(_, n)| n.iter().any(|c| c.chid == w.0)));
        }
        if !quiet {
            return;
        }
        match token {
            Some(t) if crate::tokens::is_pool_token(t, self.pool) => {
                let slot = (t - crate::tokens::TOKEN_BASE) as usize;
                self.slots.arm(slot, d.early_token(slot));
            }
            Some(t) if !self.named.is_empty() => match d.early_named(t) {
                Some((a, n)) => {
                    let slot = self.name(t, n);
                    self.slots.arm(slot, Some(a));
                }
                None => {
                    if let Some(slot) = self.slot(t) {
                        self.slots.arm(slot, None);
                        self.named[slot - self.pool] = None;
                    }
                }
            },
            _ => {}
        }
        if self.page.as_ref().is_none_or(|p| !p.alive()) {
            self.page = d.early_page();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn armed(token: u32) -> Option<Armed> {
        Some(Armed { token, until: Instant::now() + Duration::from_secs(3600) })
    }

    /// The slots after a full ring of `slot` under the lock.
    fn full(s: &mut Slots, g: &Gate, slot: usize, quiet: bool) {
        let before = g.count();
        g.taken();
        s.renew(g, before, quiet);
        s.arm(slot, if quiet { armed(0x100 + slot as u32) } else { None });
    }

    fn try_ring(s: &mut Slots, g: &Gate, slot: usize) -> Option<u32> {
        let mut wrote = None;
        let rung = s.ring(g, slot, Instant::now(), || true, |t| wrote.replace(t).is_none());
        assert_eq!(rung, wrote.is_some());
        wrote
    }

    #[test]
    fn a_slot_rings_early_only_after_a_quiet_full_ring_and_until_the_lock_is_taken() {
        let (g, mut s) = (Gate::new(), Slots::new(4));
        assert_eq!(try_ring(&mut s, &g, 1), None, "never armed");
        full(&mut s, &g, 1, true);
        assert_eq!(try_ring(&mut s, &g, 1), Some(0x101));
        assert_eq!(try_ring(&mut s, &g, 1), Some(0x101));
        assert_eq!(try_ring(&mut s, &g, 0), None, "another slot is not armed by it");
        assert_eq!((s.take_owed(1), s.take_owed(1)), (2, 0));
        g.taken();
        assert_eq!(try_ring(&mut s, &g, 1), None, "somebody held the lock");
        full(&mut s, &g, 1, false);
        assert_eq!(try_ring(&mut s, &g, 1), None, "something is pending");
        assert_eq!(s.take_owed(1), 0);
    }

    #[test]
    fn a_full_ring_keeps_the_other_slots_only_when_nobody_else_held_the_lock() {
        let (g, mut s) = (Gate::new(), Slots::new(4));
        full(&mut s, &g, 0, true);
        full(&mut s, &g, 1, true);
        assert_eq!((try_ring(&mut s, &g, 0), try_ring(&mut s, &g, 1)), (Some(0x100), Some(0x101)));
        g.taken();
        full(&mut s, &g, 1, true);
        assert_eq!((try_ring(&mut s, &g, 0), try_ring(&mut s, &g, 1)), (None, Some(0x101)));
        full(&mut s, &g, 0, true);
        full(&mut s, &g, 2, false);
        assert_eq!((try_ring(&mut s, &g, 0), try_ring(&mut s, &g, 1)), (None, None));
        // Somebody held the lock between the count's reading and this thread's hold.
        full(&mut s, &g, 0, true);
        let before = g.count();
        g.taken();
        g.taken();
        s.renew(&g, before, true);
        assert_eq!(try_ring(&mut s, &g, 0), None);
    }

    #[test]
    fn an_arm_ends_and_what_needs_no_lock_is_asked_at_the_ring() {
        let (g, mut s) = (Gate::new(), Slots::new(1));
        full(&mut s, &g, 0, true);
        assert!(!s.ring(&g, 0, Instant::now(), || false, |_| panic!("written")));
        assert_eq!(s.take_owed(0), 0);
        assert!(!s.ring(&g, 0, Instant::now(), || true, |_| false), "the card's page is gone");
        assert_eq!(s.take_owed(0), 0);
        let end = s.armed[0].unwrap().until;
        assert!(!s.ring(&g, 0, end, || true, |_| panic!("written after its end")));
        assert_eq!(try_ring(&mut s, &g, 0), Some(0x100));
    }

    /// No early ring lands inside another thread's hold of the lock.
    #[test]
    fn no_early_ring_lands_inside_a_hold() {
        let gate = Arc::new(Gate::new());
        let device = Arc::new(Mutex::new(()));
        let busy = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let holders: Vec<_> = (0..2)
            .map(|_| {
                let (g, d, b, s) = (gate.clone(), device.clone(), busy.clone(), stop.clone());
                std::thread::spawn(move || {
                    while !s.load(Ordering::Relaxed) {
                        let held = d.lock().unwrap();
                        g.taken();
                        b.store(true, Ordering::Relaxed);
                        for _ in 0..50 { std::hint::spin_loop() }
                        b.store(false, Ordering::Relaxed);
                        drop(held);
                        std::thread::yield_now();
                    }
                })
            })
            .collect();
        let mut slots = Slots::new(1);
        let (mut early, end) = (0u64, Instant::now() + Duration::from_millis(300));
        while Instant::now() < end {
            let rung = slots.ring(&gate, 0, Instant::now(), || true, |_| {
                for _ in 0..20 {
                    assert!(!busy.load(Ordering::Relaxed), "a ring inside a hold");
                }
                true
            });
            if rung {
                early += 1;
                continue;
            }
            let before = gate.count();
            let held = device.lock().unwrap();
            gate.taken();
            slots.renew(&gate, before, true);
            slots.arm(0, armed(1));
            drop(held);
        }
        stop.store(true, Ordering::Relaxed);
        for h in holders { h.join().unwrap(); }
        assert!(early > 0, "the early path ran");
    }

    /// Channels that ring with their own token keep the slot they have; when all are in use the
    /// oldest goes, and the pool's tokens never land among them.
    #[test]
    fn channels_are_named_behind_the_pools_slots() {
        let mut b = ByToken::new(4);
        let named = |chid| Named::from([Private { chid, token: 0, userd: crate::mirror::UserdSlot::empty_for_test() }]);
        assert_eq!(b.slot(crate::tokens::TOKEN_BASE + 3), Some(3));
        assert_eq!(b.slot(0x2_0007), None);
        for i in 0..NAMED as u32 {
            assert_eq!(b.name(0x2_0000 + i, named(i)), 4 + i as usize);
        }
        assert_eq!(b.name(0x2_0007, named(70)), 11);
        assert_eq!(b.named(11).map(|n| n[0].chid), Some(70));
        assert!(b.named(3).is_none());
        let gone = b.name(0x3_0000, named(99));
        assert_eq!((b.slot(0x3_0000), b.slot(0x2_0000 + gone as u32 - 4)), (Some(gone), None));
    }

    /// The look past a doorbell finds the channel whose own doorbell was written over: one with
    /// a private USERD, and one the device runs itself.
    #[test]
    fn a_look_past_the_doorbell_finds_the_one_written_over() {
        let (mem, _, base, path) = crate::msgq::tests::queue_fixture("beside");
        let mem = Arc::new(mem);
        let host: &'static mut [u8; 4096] = Box::leak(Box::new([0u8; 4096]));
        let (guest, other) = (base + 0x2000, base + 0x3000);
        let put = |at: u64, v: u32| assert!(mem.write(at + 0x8c, &v.to_le_bytes()));
        let userd = crate::mirror::UserdSlot::for_test(crate::hostmem::HostUserd::for_test(host), guest, 16);
        let mut b = ByToken::new(4);
        assert!(!b.beside(), "no page yet");
        let view = Arc::new(std::sync::RwLock::new(mem.clone()));
        b.page = Some(Page { page: std::sync::Weak::new(), flush: None, posted: Default::default(), mem: view });
        b.watched = vec![(15, other + 0x8c, 3)];
        put(other, 4);
        assert!(!b.beside(), "nobody has a private USERD");
        b.name(0x2_0007, [Private { chid: 7, token: 0, userd: userd.clone() }].into());
        assert!(b.beside(), "the device's own channel waits");
        put(other, 3);
        assert!(!b.beside());
        put(guest, 5);
        assert!(b.beside(), "it is not armed");
        assert!(!userd.submit(&mem, || false));
        assert!(!b.beside(), "published");
        userd.forget_for_test();
        let _ = std::fs::remove_file(&path);
    }
}
