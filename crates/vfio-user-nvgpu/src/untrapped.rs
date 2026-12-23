// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The GPPut store that does not trap (docs/caraxes/bar1-pool.md §9, the Xid 31 of the
//! morning matrix).
//!
//! The mirror's ordering rule is that nothing reaches the GPU before the shadow worker has
//! applied every plan of the guest's tables (mirror.rs `gr_shadow_doorbell`). The device
//! enforces it at the doorbell, and at a trapped GPPut store (boot.rs `gp_put_barrier`),
//! because a host channel that is still loaded fetches a new GPPut from its USERD without a
//! doorbell (display-e.md §9). A mirrored channel whose USERD the guest writes **without a
//! trap** escapes both: its USERD page lives in the BAR1 pool (the guest mapped the page into
//! the pool area before it created the channel, so the host channel was created on the pool
//! page, bar1pool.rs), or it lives in guest RAM. The guest's order is page tables,
//! invalidate, GPFIFO entry, GPPut, doorbell. A loaded host channel then runs the new work
//! while the worker still applies the plan of that invalidate (or, with
//! `CARAXES_ALLOC_LAZY=1`, before the plan is even made), and a kernel that writes a freshly
//! allocated 2 MiB region meets a shadow without a PDE there: `FAULT_PDE` on a GR write.
//!
//! The rule for such a channel moves the barrier to the last point the device sees: the
//! guest's invalidate. An invalidate that names the shadow root of a channel with an
//! untrapped USERD (or every root) plans that root now, together with everything lazy mode
//! deferred, and returns to the guest only after the worker applied it ([`must_hold`]). The
//! return is the trigger's busy bit reading clear, which the guest polls (invgate.rs); the
//! device lock is free while the worker applies. The counters say how often and how long.
//! `CARAXES_SHADOW_UNTRAPPED_HOLD=0` turns the rule off, for the A/B reproduction only.
//!
//! nvidia-uvm's page-table updates of a CUDA VA space never reach that register: they end
//! in a `MEM_OP` TLB invalidate on UVM's own CE channel, which the software executor runs,
//! followed by the semaphore release UVM waits for. Such an invalidate of any shadow root
//! stops its push until the worker applied the root's plan ([`memop_holds`], channel.rs
//! `doorbell_holding`, docs/research/shadow-fault-race-2026-09-28.md). The same switch
//! turns it off.
//!
//! The same module counts the evidence: a doorbell of a shadow channel whose host channel
//! already fetched entries past the GPPut of the device's last forward ran ahead of the
//! doorbell ([`ran_ahead`]); with plans pending at that moment it may have run on a mirror
//! older than the guest's tables.

use std::collections::BTreeSet;
use std::time::Duration;

/// What a held invalidate may take at the median (docs/roadmap.md "Next", step 3).
const HELD_GOAL: Duration = Duration::from_micros(100);

/// Findings logged at most (the counters are complete).
const LOG_FIRST: usize = 16;

/// The shadow roots whose invalidates the guest waits for, from the `(root, untrapped)` of
/// every host channel. On page tables of ours (`own_tables`, owntables.rs) all of them: a plan
/// is applied in about 100 us there, an invalidate is finished when the guest is told so, as
/// on the card, and no doorbell inherits work. That includes plans that only remove mappings:
/// the guest hands the pages to another process once the invalidate is done. Through the host
/// RM one mapping takes about 32 us, so only the roots that cannot be caught at the doorbell
/// are held (`untrapped`).
pub fn roots_to_hold(own_tables: bool, channels: impl Iterator<Item = (u64, bool)>) -> BTreeSet<u64> {
    channels.filter(|(_, untrapped)| own_tables || *untrapped).map(|(root, _)| root).collect()
}

/// Whether a guest MMU invalidate of `pdb` (`None`: `ALL_PDB`) must be planned and applied
/// before it returns: it names one of the `roots` to hold ([`roots_to_hold`]).
pub fn must_hold(pdb: Option<u64>, roots: &BTreeSet<u64>) -> bool {
    match pdb {
        Some(r) => roots.contains(&r),
        None => !roots.is_empty(),
    }
}

/// The roots a held invalidate of `pdb` (`None`: `ALL_PDB`) waits for, when it holds
/// ([`must_hold`]): the root it names, or for `ALL_PDB` every one of the `roots` to hold. Any
/// other root has no host channel, or its channel runs after a doorbell barrier that plans
/// and waits for the root (mirror.rs `gr_shadow_doorbell`), so the invalidate's completion
/// does not wait for it.
pub fn held_roots(pdb: Option<u64>, roots: &BTreeSet<u64>) -> Vec<u64> {
    match pdb {
        Some(r) => vec![r],
        None => roots.iter().copied().collect(),
    }
}

/// Whether a `MEM_OP` TLB invalidate of page directory `pdb` (`None`: every one) that the
/// software executor runs must stop its push until the shadow is applied: it names one of
/// the shadow `roots`. nvidia-uvm updates the page tables of a CUDA VA space from its own
/// CE channels (they carry `GP100_UVM_SW` and stay in software) and never through the
/// invalidate register, so this is the last point the device sees before the guest
/// submits work on the new mappings (docs/research/shadow-fault-race-2026-09-28.md). Unlike
/// [`must_hold`] it holds every shadow root: a trapped GPPut store waits only for plans
/// already made, and nothing else plans a root at a `MEM_OP` invalidate.
pub fn memop_holds(pdb: Option<crate::fb::Target>, roots: &BTreeSet<u64>) -> bool {
    match pdb {
        Some(crate::fb::Target::Fb(r)) => roots.contains(&r),
        Some(_) => false,
        None => !roots.is_empty(),
    }
}

/// The shadow `roots` that the `MEM_OP` invalidates `inv` name ([`memop_holds`]).
pub fn memop_roots(inv: &[Option<crate::fb::Target>], roots: &BTreeSet<u64>) -> BTreeSet<u64> {
    let mut out = BTreeSet::new();
    for pdb in inv {
        match pdb {
            Some(crate::fb::Target::Fb(r)) if roots.contains(r) => {
                out.insert(*r);
            }
            None => out.extend(roots.iter().copied()),
            _ => {}
        }
    }
    out
}

/// Whether a host channel fetched GPFIFO entries the device never forwarded: at a doorbell,
/// its GPGet `get` has moved past `fwd`, the GPPut the device saw at its last forward,
/// towards the guest's current GPPut `put`, on a ring of `entries` entries.
pub fn ran_ahead(fwd: u32, get: u32, put: u32, entries: u32) -> bool {
    if entries == 0 || fwd >= entries || get >= entries || put >= entries {
        return false;
    }
    let dist = |a: u32, b: u32| (b + entries - a) % entries;
    put != fwd && get != fwd && dist(fwd, get) <= dist(fwd, put)
}

/// Counters for the exit summary.
#[derive(Default, Debug, Clone)]
pub struct HoldStats {
    /// Invalidates held until the worker applied their plan, and the time.
    pub held: u64,
    /// Those that took at most [`HELD_GOAL`].
    pub held_in_goal: u64,
    pub held_total: Duration,
    pub held_max: Duration,
    /// Software `MEM_OP` invalidates of a shadow root whose push waited until the worker
    /// applied the root's plan ([`memop_holds`]), and the time.
    pub memop_held: u64,
    pub memop_total: Duration,
    pub memop_max: Duration,
    /// Those whose channel waited on without the device lock.
    pub memop_later: u64,
    /// Doorbells whose host channel had run ahead of them, and of those the ones that found
    /// plans pending (lazy or in the worker).
    pub ahead: u64,
    pub ahead_pending: u64,
    /// Of those, the ones that found plans of the channel's own shadow root pending: the
    /// entries the host channel fetched may have met a stale or missing leaf. The others
    /// found only other roots' plans pending, which the channel does not translate through.
    pub ahead_own_root: u64,
    pub first: Vec<String>,
}

impl HoldStats {
    pub fn note_held(&mut self, d: Duration) {
        self.held += 1;
        self.held_in_goal += u64::from(d <= HELD_GOAL);
        self.held_total += d;
        self.held_max = self.held_max.max(d);
    }

    /// A software TLB invalidate planned, and waited for under the device lock for `d` in
    /// all; `applied`: the shadow was applied in that time.
    pub fn note_memop_held(&mut self, d: Duration, applied: bool) {
        self.memop_held += 1;
        self.memop_later += u64::from(!applied);
        self.memop_total += d;
        self.memop_max = self.memop_max.max(d);
    }

    /// A doorbell that found its host channel ahead; `pending` whether plans were pending.
    /// Returns the log line of the first few with plans pending.
    pub fn note_ahead(
        &mut self,
        pending: bool,
        own_root: bool,
        line: impl FnOnce() -> String,
    ) -> Option<String> {
        self.ahead += 1;
        if !pending {
            return None;
        }
        self.ahead_pending += 1;
        if own_root {
            self.ahead_own_root += 1;
        }
        (self.first.len() < LOG_FIRST).then(|| {
            let l = line();
            self.first.push(l.clone());
            l
        })
    }

    pub fn summary(&self) -> String {
        format!(
            "untrapped GPPut: {} invalidate(s) held until applied ({} ms in total, longest {} us, {} within {} us); {} software MEM_OP invalidate(s) of a shadow root planned and waited for under the device lock ({} ms in total, longest {} us), {} of them applied later without it; {} doorbell(s) found the host channel ahead of them, {} of them with plans pending, {} with plans of the channel's own root pending (docs/caraxes/bar1-pool.md §9)",
            self.held,
            self.held_total.as_millis(),
            self.held_max.as_micros(),
            self.held_in_goal,
            HELD_GOAL.as_micros(),
            self.memop_held,
            self.memop_total.as_millis(),
            self.memop_max.as_micros(),
            self.memop_later,
            self.ahead,
            self.ahead_pending,
            self.ahead_own_root
        )
    }
}

/// Seconds since the epoch with milliseconds, for lines a reader correlates with the host
/// kernel log (`journalctl -o short-unix`).
pub fn wall() -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}.{:03}", t.as_secs(), t.subsec_millis())
}

#[cfg(test)]
mod tests {
    /// A held invalidate waits for its own root, or for ALL_PDB for the untrapped roots
    /// only (not every shadow root).
    #[test]
    fn a_held_invalidate_waits_for_its_scope_only() {
        let untrapped: BTreeSet<u64> = [0xA000, 0xB000].into_iter().collect();
        assert!(must_hold(Some(0xA000), &untrapped));
        assert_eq!(held_roots(Some(0xA000), &untrapped), vec![0xA000]);
        assert!(must_hold(None, &untrapped));
        assert_eq!(held_roots(None, &untrapped), vec![0xA000, 0xB000]);
        assert!(!must_hold(Some(0xC000), &untrapped), "a trapped root is not held");
        assert!(!must_hold(None, &BTreeSet::new()));
    }

    use super::*;

    /// Through the host RM only the roots of untrapped channels are held; on page tables of
    /// ours every root with a host channel, and no root without one.
    #[test]
    fn own_page_tables_hold_every_root_with_a_host_channel() {
        let channels = [(0xA000, true), (0xA000, false), (0xB000, false)];
        let rm = roots_to_hold(false, channels.into_iter());
        assert_eq!(rm, [0xA000].into());
        assert!(!must_hold(Some(0xB000), &rm));
        let own = roots_to_hold(true, channels.into_iter());
        assert_eq!(own, [0xA000, 0xB000].into());
        assert!(must_hold(Some(0xB000), &own));
        assert_eq!(held_roots(None, &own), vec![0xA000, 0xB000]);
        assert!(!must_hold(Some(0xC000), &own), "a root no host channel runs on");
        assert!(!must_hold(None, &roots_to_hold(true, [].into_iter())));
    }

    /// An invalidate is held when it names a root with an untrapped USERD, or every root
    /// while there is one; never when no mirrored channel has an untrapped USERD.
    #[test]
    fn an_invalidate_of_a_root_with_an_untrapped_userd_is_held() {
        let none = BTreeSet::new();
        let one: BTreeSet<u64> = [0x1_2980_0000].into();
        assert!(!must_hold(Some(0x1_2980_0000), &none));
        assert!(!must_hold(None, &none));
        assert!(must_hold(Some(0x1_2980_0000), &one));
        assert!(!must_hold(Some(0x1_2990_0000), &one));
        assert!(must_hold(None, &one));
    }

    /// A software `MEM_OP` invalidate holds every shadow root it names, untrapped or not;
    /// one of every page directory holds them all; a sysmem or unknown directory none.
    #[test]
    fn a_memop_invalidate_holds_the_shadow_roots_it_names() {
        use crate::fb::Target;
        let none = BTreeSet::new();
        let roots: BTreeSet<u64> = [0xef20_1000, 0x1_2980_0000].into();
        assert!(memop_holds(Some(Target::Fb(0xef20_1000)), &roots));
        assert!(!memop_holds(Some(Target::Fb(0xef20_0000)), &roots));
        assert!(!memop_holds(Some(Target::Sys(0xef20_1000)), &roots));
        assert!(memop_holds(None, &roots));
        assert!(!memop_holds(None, &none));
        assert!(!memop_holds(Some(Target::Fb(0xef20_1000)), &none));
        // The run of 2026-09-28: UVM's invalidates of root 0xef201000, and its fault-replay
        // invalidates that name page directory 0.
        let inv = [Some(Target::Fb(0xef20_1000)), Some(Target::Fb(0)), Some(Target::Fb(0xef20_1000))];
        assert_eq!(memop_roots(&inv, &roots), [0xef20_1000].into());
        assert_eq!(memop_roots(&[None], &roots), roots);
        assert!(memop_roots(&[Some(Target::Fb(0))], &roots).is_empty());
        assert!(memop_roots(&[None], &none).is_empty());
    }

    #[test]
    fn a_channel_ran_ahead_when_gpget_passed_the_last_forward() {
        // Forwarded at 10, the guest published up to 14 since.
        assert!(!ran_ahead(10, 10, 14, 1024), "still at the forward");
        assert!(ran_ahead(10, 12, 14, 1024));
        assert!(ran_ahead(10, 14, 14, 1024), "consumed all before the doorbell");
        assert!(!ran_ahead(10, 9, 14, 1024), "behind the forward: older work");
        assert!(!ran_ahead(10, 10, 10, 1024), "nothing new");
        // Across the wrap of the ring.
        assert!(ran_ahead(1022, 1, 3, 1024));
        assert!(!ran_ahead(1022, 5, 3, 1024));
        // Values outside the ring are never evidence.
        assert!(!ran_ahead(10, 2000, 14, 1024));
        assert!(!ran_ahead(10, 12, 14, 0));
    }

    #[test]
    fn only_the_first_pending_cases_are_logged() {
        let mut s = HoldStats::default();
        assert!(s.note_ahead(false, false, || "x".into()).is_none());
        for i in 0..LOG_FIRST {
            assert!(s.note_ahead(true, i % 2 == 0, || "y".into()).is_some());
        }
        assert!(s.note_ahead(true, true, || "z".into()).is_none());
        assert_eq!((s.ahead, s.ahead_pending), (LOG_FIRST as u64 + 2, LOG_FIRST as u64 + 1));
        assert_eq!(s.ahead_own_root, LOG_FIRST as u64 / 2 + 1, "own-root cases counted apart");
        assert!(s.summary().contains("with plans of the channel's own root pending"));
        s.note_held(Duration::from_micros(300));
        s.note_held(Duration::from_micros(100));
        assert_eq!((s.held, s.held_max), (2, Duration::from_micros(300)));
        assert!(s.summary().contains("2 invalidate(s) held until applied (0 ms in total, longest 300 us, 1 within 100 us)"));
        s.note_memop_held(Duration::from_micros(3123), true);
        assert_eq!((s.memop_held, s.memop_max), (1, Duration::from_micros(3123)));
        assert!(s
            .summary()
            .contains("1 software MEM_OP invalidate(s) of a shadow root planned and waited for under the device lock (3 ms in total, longest 3123 us), 0 of them applied later without it"));
    }
}
