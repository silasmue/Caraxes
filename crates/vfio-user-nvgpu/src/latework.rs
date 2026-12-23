// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! What a doorbell still finds to do (docs/vfio/target-architecture.md "How it is measured").
//!
//! The target's rule is that nothing is left to do at a doorbell. Until then the device looks
//! at every ring of a mirrored channel, and this module counts what it finds, by kind. A route
//! that skips the look (the early ring, later the kernel's) is safe only for the kinds that
//! stay 0.
//!
//! The parts of a ring run in different modules on one thread, so they report to a
//! thread-local record: [`begin`] opens it, [`found`] and [`looked`] fill it, [`Stats::end`]
//! closes it. Outside a ring both do nothing. One doorbell can ring several channels: what the
//! memory hand-over before them found goes to the first that counts.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Work that a ring found and that belonged before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Late {
    /// Invalidates `ALLOC_LAZY` had put off, planned now (lazy.rs). Amount: invalidates.
    Deferred = 0,
    /// The guest's page tables had changed and no invalidate had named the change. Amount:
    /// plans. With `Deferred` in the same ring such a change is part of that plan.
    Unnamed,
    /// Set B changed: ranges left or entered the mirror. Amount: changes.
    SetB,
    /// The root's plans were not applied yet; the ring waits (ringgate.rs).
    Unapplied,
    /// The ring was held for another reason: a page move, another job of the root, a disabled or
    /// quarantined channel, a changed root, a context that is not ready.
    Held,
    /// The host channel was built, or its build was under way.
    Build,
    /// BAR2 bytes the memfd still kept from VRAM. Amount: pages.
    Bar2,
    /// A flush was owed (bar2area.rs) and settled with a full sync.
    Flush,
    /// BAR1 replicas whose bytes went home (bar1pool.rs). Amount: pages.
    Bar1,
    /// The submission was copied into the host channel's private USERD.
    Userd,
}

const LATE: usize = 10;
const LATE_NAMES: [&str; LATE] = [
    "deferred", "unnamed", "set_b", "unapplied", "held", "build", "bar2", "flush", "bar1", "userd",
];

/// Comparisons a ring made, whether they found something or not. Amount: pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    Bar2 = 0,
    Bar1,
    /// Table pages in BAR2, before the look at the guest's page tables.
    Tables,
}

const LOOK: usize = 3;
const LOOK_NAMES: [&str; LOOK] = ["bar2", "bar1", "tables"];

/// Who asked for the ring.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Source {
    #[default]
    Guest = 0,
    /// The USERD poller found the submission; the guest rang nothing the device saw.
    Poller,
    /// The device rings a channel that was off, or whose root was not named, and may run now.
    Again,
    /// The poller found a submission that waits already: its first ring counted.
    Repeat,
}

const SOURCES: usize = 3;

#[derive(Clone, Copy, Debug)]
struct Counts {
    late: [u64; LATE],
    look: [u64; LOOK],
}

const NOTHING: Counts = Counts { late: [0; LATE], look: [0; LOOK] };

#[derive(Clone, Copy, Debug)]
struct Ring {
    open: bool,
    source: Source,
    now: Counts,
    /// What the hand-over had found when the ring of this channel began.
    handed: Counts,
}

const CLOSED: Ring = Ring { open: false, source: Source::Guest, now: NOTHING, handed: NOTHING };

thread_local! {
    static RING: Cell<Ring> = const { Cell::new(CLOSED) };
}

/// A doorbell starts on this thread; what an earlier one left is dropped.
pub fn begin() {
    RING.set(Ring { open: true, ..CLOSED });
}

/// The ring of one channel starts: the doorbell's record goes on, or a new one opens.
pub fn dispatch() {
    let r = RING.get();
    RING.set(Ring { open: true, handed: r.now, ..r });
}

/// The channel's ring that starts next is not the guest's doorbell.
pub fn source(s: Source) {
    RING.set(Ring { open: true, source: s, ..RING.get() });
}

pub fn found(what: Late, n: u64) {
    let mut r = RING.get();
    if r.open && n > 0 {
        r.now.late[what as usize] += n;
        RING.set(r);
    }
}

pub fn looked(what: Look, n: u64) {
    let mut r = RING.get();
    if r.open && n > 0 {
        r.now.look[what as usize] += n;
        RING.set(r);
    }
}

/// One kind over all rings: how many had it, and the amounts added up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Sum {
    rings: u64,
    amount: u64,
}

/// The device's counters.
#[derive(Clone, Debug, Default)]
pub struct Stats {
    rings: [u64; SOURCES],
    /// Rings with late work, and without any but with a comparison; the rest were clean.
    late: u64,
    compared: u64,
    late_time: Duration,
    time: Duration,
    found: [Sum; LATE],
    looked: [Sum; LOOK],
    /// Rings of channels the device runs in software: they need the device by design.
    software: u64,
    /// Rings the device repeated for a submission that waits already, or for a software
    /// channel that goes on.
    repeated: u64,
}

impl Stats {
    /// The ring on this thread is over after `spent` (from the dispatch on; the memory
    /// hand-over before it is not in it).
    pub fn end(&mut self, software: bool, spent: Duration) {
        let r = RING.get();
        let repeated = r.source == Source::Repeat || software && r.source != Source::Guest;
        if software || repeated {
            *(if repeated { &mut self.repeated } else { &mut self.software }) += 1;
            // The hand-over's findings wait for the doorbell's next channel.
            RING.set(Ring { source: Source::Guest, now: r.handed, ..r });
            return;
        }
        RING.set(CLOSED);
        self.rings[r.source as usize] += 1;
        self.time += spent;
        let add = |sums: &mut [Sum], ring: &[u64]| {
            for (s, n) in sums.iter_mut().zip(ring).filter(|(_, n)| **n > 0) {
                s.rings += 1;
                s.amount += n;
            }
        };
        add(&mut self.found, &r.now.late);
        add(&mut self.looked, &r.now.look);
        if r.now.late.iter().any(|n| *n > 0) {
            self.late += 1;
            self.late_time += spent;
        } else if r.now.look.iter().any(|n| *n > 0) {
            self.compared += 1;
        }
    }

    /// One line of `name=value`, for the exit summary and the live state dump. A kind reads
    /// `rings/amount`.
    pub fn line(&self, beside: &Beside) -> String {
        let Beside { early, gp_put_held, unnamed } = beside;
        let rings: u64 = self.rings.iter().sum();
        let kinds = |names: &[&str], sums: &[Sum]| -> String {
            names.iter().zip(sums).map(|(n, s)| format!(" {n}={}/{}", s.rings, s.amount)).collect()
        };
        format!(
            "late work: looked_at={rings} guest={} poller={} again={} early={early} gp_put_held={gp_put_held} software={} repeated={}; clean={} compared={} late={} late_us={} other_us={}; found{}; compared{}; unnamed: named_after={} never_named={} open={}",
            self.rings[0],
            self.rings[1],
            self.rings[2],
            self.software,
            self.repeated,
            rings - self.late - self.compared,
            self.compared,
            self.late,
            self.late_time.as_micros(),
            (self.time - self.late_time).as_micros(),
            kinds(&LATE_NAMES, &self.found),
            kinds(&LOOK_NAMES, &self.looked),
            unnamed.named_after,
            unnamed.never_named,
            unnamed.open.len(),
        )
    }
}

/// What the line says beside the rings the device looked at.
pub struct Beside<'a> {
    /// Rings that went to the card without a look (early.rs).
    pub early: u64,
    /// Trapped GPPut stores that did page-table work before the ring could (untrapped.rs).
    pub gp_put_held: u64,
    pub unnamed: &'a Unnamed,
}

/// How long an unnamed change waits for its invalidate before a ring settles it.
const NAMED_WITHIN: Duration = Duration::from_millis(100);

/// Unnamed changes ([`Late::Unnamed`]) by what followed. `named_after`: the guest invalidated
/// the root later, so the ring only came while it was still writing its tables. `never_named`:
/// it rang again after `NAMED_WITHIN`, or freed the root, without one. Both are hints: the
/// invalidate that followed need not be the change's own. A guest that needs no look has
/// `unnamed=0` in a run whose every ring is looked at (`CARAXES_EARLY_RING=0`).
#[derive(Clone, Debug, Default)]
pub struct Unnamed {
    /// Roots with an unnamed change, and when a ring first found it.
    open: BTreeMap<u64, Instant>,
    pub named_after: u64,
    pub never_named: u64,
}

impl Unnamed {
    /// A ring of `root` begins at `now`, before its look at the tables.
    pub fn rung(&mut self, root: u64, now: Instant) {
        if self.open.get(&root).is_some_and(|t| now.saturating_duration_since(*t) > NAMED_WITHIN) {
            self.forget(root);
        }
    }

    /// The ring of `root` found an unnamed change at `now`.
    pub fn found(&mut self, root: u64, now: Instant) {
        self.open.entry(root).or_insert(now);
    }

    /// The guest invalidated `root` (`None`: every root).
    pub fn invalidated(&mut self, root: Option<u64>) {
        self.named_after += match root {
            Some(r) => u64::from(self.open.remove(&r).is_some()),
            None => std::mem::take(&mut self.open).len() as u64,
        };
    }

    /// The root is gone.
    pub fn forget(&mut self, root: u64) {
        self.never_named += u64::from(self.open.remove(&root).is_some());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Duration = Duration::from_micros(3);

    fn sum(s: &Stats, k: Late) -> (u64, u64) {
        (s.found[k as usize].rings, s.found[k as usize].amount)
    }

    /// A ring counts once per kind with its amounts, and once as clean, compared or late.
    #[test]
    fn a_ring_is_clean_compared_or_late() {
        let mut s = Stats::default();
        begin();
        s.end(false, T);
        begin();
        looked(Look::Bar2, 4);
        s.end(false, T);
        begin();
        looked(Look::Bar2, 4);
        found(Late::Bar2, 1);
        found(Late::Unnamed, 1);
        found(Late::Unnamed, 2);
        s.end(false, T);
        assert_eq!((s.compared, s.late, s.rings), (1, 1, [3, 0, 0]));
        assert_eq!(sum(&s, Late::Unnamed), (1, 3));
        assert_eq!(sum(&s, Late::Bar2), (1, 1));
        assert_eq!(s.looked[0], Sum { rings: 2, amount: 8 });
        let l = s.line(&Beside { early: 7, gp_put_held: 2, unnamed: &Unnamed::default() });
        assert!(l.contains("looked_at=3 guest=3 poller=0 again=0 early=7 gp_put_held=2 software=0 repeated=0; clean=1 compared=1 late=1 late_us=3 other_us=6;"), "{l}");
        assert!(l.contains(" unnamed=1/3 ") && l.contains("; compared bar2=2/8 bar1=0/0 tables=0/0;"), "{l}");
    }

    /// Reports outside a ring count nowhere, and a zero amount is no finding.
    #[test]
    fn reports_need_an_open_ring() {
        let mut s = Stats::default();
        found(Late::Build, 1);
        looked(Look::Bar1, 1);
        begin();
        found(Late::Bar1, 0);
        s.end(false, T);
        assert_eq!((s.late, s.compared), (0, 0));
        // A ring that never reached its end leaves nothing for the next.
        begin();
        found(Late::Build, 1);
        begin();
        s.end(false, T);
        assert_eq!(s.late, 0);
    }

    /// The hand-over before a ring opens it; the dispatch keeps what it reported. A ring the
    /// device starts itself has its source, and the next one is the guest's again.
    #[test]
    fn the_dispatch_joins_the_ring_the_hand_over_opened() {
        let mut s = Stats::default();
        begin();
        found(Late::Flush, 1);
        dispatch();
        s.end(false, T);
        assert_eq!(sum(&s, Late::Flush), (1, 1));
        source(Source::Poller);
        dispatch();
        s.end(false, T);
        dispatch();
        s.end(false, T);
        assert_eq!(s.rings, [2, 1, 0]);
    }

    /// A software channel's ring is counted apart. What the hand-over found before it goes to
    /// the doorbell's next channel, what the software ring did itself does not.
    #[test]
    fn software_channels_do_not_count_as_late() {
        let mut s = Stats::default();
        begin();
        found(Late::Bar2, 5);
        dispatch();
        found(Late::Held, 1);
        s.end(true, T);
        assert_eq!((s.software, s.late, s.rings), (1, 0, [0; SOURCES]));
        dispatch();
        s.end(false, T);
        assert_eq!((sum(&s, Late::Bar2), sum(&s, Late::Held)), ((1, 5), (0, 0)));
        begin();
        found(Late::Bar2, 5);
        dispatch();
        s.end(true, T);
        begin();
        dispatch();
        s.end(false, T);
        assert_eq!(sum(&s, Late::Bar2), (1, 5));
    }

    /// The poller rings a waiting submission again and again, and a software channel that waits
    /// for a semaphore goes on by itself: neither is a look at a ring of its own.
    #[test]
    fn repeats_count_apart() {
        let mut s = Stats::default();
        for (from, software) in [(Source::Repeat, false), (Source::Again, true)] {
            begin();
            source(from);
            dispatch();
            found(Late::Unapplied, 1);
            s.end(software, T);
        }
        assert_eq!((s.repeated, s.software, s.late, s.rings), (2, 0, 0, [0; SOURCES]));
        begin();
        source(Source::Again);
        dispatch();
        s.end(false, T);
        assert_eq!(s.rings, [0, 0, 1]);
    }

    /// An unnamed change is settled by the next invalidate of its root, by a ring of the root
    /// long after it, or by the root's end; another root's touch neither.
    #[test]
    fn an_unnamed_change_is_named_after_or_never() {
        const A: u64 = 0xA000;
        const B: u64 = 0xB000;
        let t = Instant::now();
        let late = t + NAMED_WITHIN * 2;
        let mut u = Unnamed::default();
        u.found(A, t);
        u.found(B, t);
        u.invalidated(Some(A));
        u.rung(A, late);
        u.rung(B, t + NAMED_WITHIN / 2);
        assert_eq!((u.named_after, u.never_named, u.open.len()), (1, 0, 1));
        // A second finding does not start the wait again.
        u.found(B, late - Duration::from_millis(1));
        u.rung(B, late);
        u.rung(B, late);
        assert_eq!((u.named_after, u.never_named), (1, 1));
        u.found(A, t);
        u.found(B, t);
        u.invalidated(None);
        assert_eq!((u.named_after, u.never_named), (3, 1));
        u.found(A, t);
        u.forget(A);
        assert_eq!((u.named_after, u.never_named, u.open.len()), (3, 2, 0));
    }
}
