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
//! closes it. Outside a ring both do nothing.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::time::Duration;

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
    /// The ring was held for another reason: a page move, a disabled or quarantined channel,
    /// a changed root, a context that is not ready.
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
}

const LOOK: usize = 2;
const LOOK_NAMES: [&str; LOOK] = ["bar2", "bar1"];

/// Who asked for the ring.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Source {
    #[default]
    Guest = 0,
    /// The USERD poller found the submission; the guest rang nothing the device saw.
    Poller,
    /// A doorbell held earlier, repeated by the device.
    Again,
}

const SOURCES: usize = 3;

#[derive(Clone, Copy, Debug, Default)]
struct Ring {
    open: bool,
    source: Source,
    late: [u64; LATE],
    look: [u64; LOOK],
}

thread_local! {
    static RING: Cell<Ring> = const {
        Cell::new(Ring { open: false, source: Source::Guest, late: [0; LATE], look: [0; LOOK] })
    };
}

/// A ring starts on this thread; what an abandoned one left is dropped.
pub fn begin() {
    RING.set(Ring { open: true, ..Ring::default() });
}

/// [`begin`], unless the memory hand-over before the ring (boot.rs `bar2_before_ring`) did it.
pub fn begin_if_none() {
    if !RING.get().open {
        begin();
    }
}

/// The ring that is open or starts now is not the guest's doorbell.
pub fn source(s: Source) {
    begin_if_none();
    RING.set(Ring { source: s, ..RING.get() });
}

pub fn found(what: Late, n: u64) {
    let mut r = RING.get();
    if r.open && n > 0 {
        r.late[what as usize] += n;
        RING.set(r);
    }
}

pub fn looked(what: Look, n: u64) {
    let mut r = RING.get();
    if r.open && n > 0 {
        r.look[what as usize] += n;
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
}

impl Stats {
    /// The ring on this thread is over after `spent` (from the dispatch on; the memory
    /// hand-over before it is not in it).
    pub fn end(&mut self, software: bool, spent: Duration) {
        let r = RING.replace(Ring::default());
        if software {
            self.software += 1;
            return;
        }
        self.rings[r.source as usize] += 1;
        self.time += spent;
        let add = |sums: &mut [Sum], ring: &[u64]| {
            for (s, n) in sums.iter_mut().zip(ring).filter(|(_, n)| **n > 0) {
                s.rings += 1;
                s.amount += n;
            }
        };
        add(&mut self.found, &r.late);
        add(&mut self.looked, &r.look);
        if r.late.iter().any(|n| *n > 0) {
            self.late += 1;
            self.late_time += spent;
        } else if r.look.iter().any(|n| *n > 0) {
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
            "late work: looked_at={rings} guest={} poller={} again={} early={early} gp_put_held={gp_put_held} software={}; clean={} compared={} late={} late_us={} other_us={}; found{}; compared{}; unnamed: named_after={} never_named={}",
            self.rings[0],
            self.rings[1],
            self.rings[2],
            self.software,
            rings - self.late - self.compared,
            self.compared,
            self.late,
            self.late_time.as_micros(),
            (self.time - self.late_time).as_micros(),
            kinds(&LATE_NAMES, &self.found),
            kinds(&LOOK_NAMES, &self.looked),
            unnamed.named_after,
            unnamed.never_named,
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

/// Unnamed changes ([`Late::Unnamed`]) by what followed. An invalidate after the ring: the ring
/// only came while the guest was still writing its tables, and nothing depended on it. The
/// root's next ring without one: the guest relies on the look at the doorbell.
#[derive(Clone, Debug, Default)]
pub struct Unnamed {
    open: BTreeSet<u64>,
    pub named_after: u64,
    pub never_named: u64,
}

impl Unnamed {
    /// A ring of `root` begins, before its look at the tables.
    pub fn rung(&mut self, root: u64) {
        self.never_named += u64::from(self.open.remove(&root));
    }

    /// The ring of `root` found an unnamed change.
    pub fn found(&mut self, root: u64) {
        self.open.insert(root);
    }

    /// The guest invalidated `root` (`None`: every root).
    pub fn invalidated(&mut self, root: Option<u64>) {
        self.named_after += match root {
            Some(r) => u64::from(self.open.remove(&r)),
            None => std::mem::take(&mut self.open).len() as u64,
        };
    }

    /// The root is gone.
    pub fn forget(&mut self, root: u64) {
        self.open.remove(&root);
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
        assert!(l.contains("looked_at=3 guest=3 poller=0 again=0 early=7 gp_put_held=2 software=0; clean=1 compared=1 late=1 late_us=3 other_us=6;"), "{l}");
        assert!(l.contains(" unnamed=1/3 ") && l.contains("; compared bar2=2/8 bar1=0/0;"), "{l}");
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
        begin_if_none();
        s.end(false, T);
        assert_eq!(sum(&s, Late::Flush), (1, 1));
        source(Source::Poller);
        begin_if_none();
        s.end(false, T);
        begin_if_none();
        s.end(false, T);
        assert_eq!(s.rings, [2, 1, 0]);
    }

    /// A software channel's ring is counted apart, with nothing else.
    #[test]
    fn software_channels_do_not_count_as_late() {
        let mut s = Stats::default();
        begin();
        found(Late::Bar2, 5);
        s.end(true, T);
        assert_eq!((s.software, s.late, s.rings), (1, 0, [0; SOURCES]));
        assert_eq!(sum(&s, Late::Bar2), (0, 0));
    }

    /// An unnamed change is settled by the next invalidate of its root, or by the root's next
    /// ring; another root's touch neither.
    #[test]
    fn an_unnamed_change_is_named_after_or_never() {
        const A: u64 = 0xA000;
        const B: u64 = 0xB000;
        let mut u = Unnamed::default();
        u.found(A);
        u.found(B);
        u.invalidated(Some(A));
        u.rung(A);
        assert_eq!((u.named_after, u.never_named), (1, 0));
        u.rung(B);
        u.rung(B);
        assert_eq!((u.named_after, u.never_named), (1, 1));
        u.found(A);
        u.found(B);
        u.invalidated(None);
        assert_eq!((u.named_after, u.never_named), (3, 1));
        u.found(A);
        u.forget(A);
        u.rung(A);
        assert_eq!((u.named_after, u.never_named), (3, 1));
    }
}
