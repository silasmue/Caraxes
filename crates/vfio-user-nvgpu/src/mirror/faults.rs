// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Replayable faults of the guest's CUDA channels (`LEA_UVM=1`, uvmhost.rs): what becomes of an
//! access that waits on the card. The device lock is held throughout; the page tables belong to
//! the shadow worker, so whatever touches them is a job of the root.

use super::*;
use crate::ptcache::{PROT_NO_ATOMICS, PROT_READ_ONLY};
use crate::uvm::{FaultOp, GuestFault};
use crate::uvmhost::{Fault, Machine, Session, F_HUB, F_PHYSICAL, F_REPLAYABLE, KIND_FATAL};

/// So often an access may wait at a page the guest has mapped, without a change of the guest's
/// tables in between, before its channel is given up.
const STUCK: u32 = 32;

/// So long the guest may leave an access waiting, with or without replays, in ns. The graphics engine runs nothing else
/// meanwhile, not even the host's desktop (host-module/leandro_uvm/README.md), and after about 4 s
/// the host RM ends the channel itself.
const ANSWER_WITHIN: u64 = 2_000_000_000;

/// So long the host RM has to end the channel of a cancelled access.
const RC_WITHIN: Duration = Duration::from_millis(500);
/// Accesses cancelled at a time.
const CANCELS: usize = 64;

/// The faults of one shadow VA space.
pub(super) struct Root {
    session: Arc<Session>,
    open: Vec<Open>,
    /// Repairs without the guest, by page.
    synced: BTreeMap<u64, Repairs>,
    ending: Option<Ending>,
}

/// The repairs of one page that the guest had mapped all along.
#[derive(Default)]
struct Repairs {
    /// Of the guest's tables.
    generation: u64,
    count: u32,
    /// The GPU's clock at the last.
    last: u64,
}

impl Repairs {
    /// One more, for an access at `fault`: how many did not help. The host may read hundreds of
    /// packets of one burst, each long after the page is there: only an access after the last
    /// repair says anything about it.
    fn again(&mut self, generation: u64, fault: u64, now: u64) -> u32 {
        if self.generation != generation {
            *self = Repairs { generation, ..Repairs::default() };
        }
        self.count += u32::from(fault >= self.last);
        self.last = now;
        self.count
    }
}

/// A root whose programs are dead.
struct Ending {
    chid: u32,
    since: Instant,
    /// The accesses to cancel, `(VA, VEID)`.
    at: BTreeSet<(u64, u16)>,
    /// The host RM has ended the channel, or nothing waits any more (shadow.rs `uvm_flood`).
    over: bool,
}

impl Root {
    pub(super) fn new(session: Arc<Session>) -> Self {
        Root { session, open: Vec::new(), synced: BTreeMap::new(), ending: None }
    }
}

/// A fault the guest was given and has not answered.
struct Open {
    fault: Fault,
    chid: u32,
    /// Its number among all faults given to the guest.
    seq: u64,
}

#[derive(Default, Debug)]
pub(super) struct Stats {
    reported: u64,
    synced: u64,
    /// Older than the last time a page was taken out there.
    stale: u64,
    given: u64,
    /// Of those, given again at a replay that came without the page.
    again: u64,
    replays: u64,
    answered: u64,
    dead: u64,
    longest_us: u64,
}

/// A channel to end with an MMU fault.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dead {
    pub root: u64,
    pub chid: u32,
    pub text: String,
    /// The access to cancel on the card, `(VA, VEID)`: the host RM then ends the channel, and the
    /// guest learns it from there. None: there is none that waits, or that did not work.
    pub cancel: Option<(u64, u16)>,
}

/// Where the card can cancel `f`.
fn cancel_at(f: &Fault) -> Option<(u64, u16)> {
    (f.flags & F_REPLAYABLE != 0 && f.flags & (F_HUB | F_PHYSICAL) == 0).then_some((f.va, f.veid))
}

/// Whether the cancel `op` means `f`, a fault of a channel with this instance block below `root`.
fn cancels(op: &FaultOp, root: u64, f: &Fault, instance: Option<Target>) -> bool {
    match *op {
        FaultOp::Replay => false,
        FaultOp::CancelVa { pdb, va, writes } => {
            pdb.is_none_or(|p| p == Target::Fb(root)) && f.va & !0xFFF == va && (!writes || f.access >= 2)
        }
        FaultOp::Cancel(i) => i.is_none() || i == instance,
    }
}

/// What [`Mirror::uvm_faults`] leaves for the caller.
#[derive(Default)]
pub struct Taken {
    /// For the guest's fault buffer, in this order.
    pub give: Vec<GuestFault>,
    pub dead: Vec<Dead>,
    pub notes: Vec<String>,
}

/// Whether a page with the restrictions `prot` lets the access through (uvmhost.rs
/// `Fault::access`).
fn allows(prot: u8, access: u8) -> bool {
    match access {
        2 => prot & PROT_READ_ONLY == 0,
        3 | 4 => prot & (PROT_READ_ONLY | PROT_NO_ATOMICS) == 0,
        _ => true,
    }
}

/// One look at the card's clock, a few microseconds, for all faults taken together.
struct Look<'a> {
    reg: &'a Registry,
    /// The card's time and CLOCK_MONOTONIC's.
    at: std::cell::OnceCell<(u64, u64)>,
}

impl<'a> Look<'a> {
    fn new(reg: &'a Registry) -> Self {
        Look { reg, at: std::cell::OnceCell::new() }
    }

    fn at(&self) -> (u64, u64) {
        *self.at.get_or_init(|| self.reg.both_clocks())
    }

    /// Whether the access `f` is older than the last time the guest took a page out there.
    fn before_unmap(&self, gm: &GpuMem, root: u64, f: &Fault) -> bool {
        let Some(lost) = gm.fb.with_walk(Target::Fb(root), |c| c.lost_at(f.va)).flatten() else { return false };
        let (gpu, host) = self.at();
        self.reg.gpu_clock().is_physical() && f.gpu_ns < gpu.saturating_sub(host.saturating_sub(lost))
    }
}

fn describe(f: &Fault) -> String {
    let access = ["prefetch", "read", "write", "weak atomic", "atomic"].get(usize::from(f.access)).copied().unwrap_or("access");
    let kind = ["no page table", "no page", "no atomics", "read-only", "write-only"].get(usize::from(f.kind)).copied().unwrap_or("fatal");
    format!("{access} at {:#x} ({kind}, GPC {} client {:#x})", f.va, f.gpc, f.client)
}

// LUVM_REPAIRED takes only the module's fault spinlock. Keep large bursts
// off the device lock and never pass a pending shadow change.
fn repair_here(progress: &crate::invgate::Progress, count: usize) -> bool {
    count <= 16 && progress.idle()
}

impl Mirror {
    /// Have the guest's nvidia-uvm serve the page faults of its channels through `m`.
    pub fn set_uvm(&mut self, m: Arc<Machine>) {
        self.uvm = Some(m);
    }

    /// Whether the guest is told that managed memory works.
    pub fn has_uvm(&self) -> bool {
        self.uvm.is_some() && self.own_tables
    }

    /// Whether VA space `key` becomes one with replayable faults on the host.
    pub(super) fn uvm_wanted(&self, reg: &Registry, key: (u32, u32)) -> bool {
        self.has_uvm() && reg.vas_faults(key)
    }

    /// Take host channel `id` of `root` off the card for good.
    pub(super) fn uvm_stop(&mut self, root: u64, id: u32) {
        if let Some(r) = self.uvm_roots.get_mut(&root) {
            r.open.retain(|o| o.fault.channel != id);
        }
        self.worker.submit(Job::Space(root, Box::new(move |hm, sv| sv.map_or(Vec::new(), |sv| sv.uvm_stop(hm, id)))));
        self.worker.wait_root(root);
    }

    /// Whether an access of a channel on `root` waits for its page. Its group does not leave the
    /// engine before it has one, and the device serves no fault while it waits for that.
    pub(super) fn uvm_waits(&self, root: u64) -> bool {
        self.uvm_roots.get(&root).is_some_and(|r| r.session.stats().open > 0)
    }

    /// Let go of host channel `id` of `root`, before the RM frees it. `stopped`: the guest has
    /// stopped it ([`Self::uvm_stop`]).
    pub(super) fn uvm_end(&mut self, root: u64, id: u32, stopped: bool) {
        if !stopped {
            self.uvm_stop(root, id);
        }
        if let Some(Err(e)) = self.uvm_roots.get(&root).map(|r| r.session.release(id)) {
            eprintln!("vfio-user-nvgpu: ERROR uvm: channel {id}: {e}");
        }
    }

    /// The context buffers of the freed channel `id`.
    pub(super) fn uvm_forget(&mut self, root: u64, id: u32) {
        self.worker.submit(Job::Space(root, Box::new(move |hm, sv| sv.map_or(Vec::new(), |sv| sv.uvm_forget(hm, id)))));
    }

    /// The faults `ids` are repaired once the root's jobs so far are done. By `clock` what the
    /// host still reads of older accesses there is told from a new one.
    fn uvm_repaired(&mut self, root: u64, ids: Vec<u32>, clock: crate::gpuclock::GpuClock) {
        if ids.is_empty() {
            return;
        }
        let Some(session) = self.uvm_roots.get(&root).map(|r| r.session.clone()) else { return };
        let count = ids.len();
        let repair = move || {
            let now = if clock.is_physical() { clock.now_ns() } else { 0 };
            ids.into_iter().filter_map(|id| session.repaired(id, now).err()).map(|e| format!("ERROR uvm: {e} [host]")).collect::<Vec<_>>()
        };
        // The device lock excludes new submissions. No shadow data is needed here.
        if self.worker.thread.is_some() && repair_here(&self.worker.progress, count) {
            for line in repair() {
                self.worker.intr.note(line);
            }
        } else {
            self.worker.submit(Job::Space(root, Box::new(move |_, _| repair())));
        }
    }

    /// Once the root's jobs so far are done, let `ids` be new faults again.
    fn uvm_ack(&mut self, root: u64, ids: Vec<u32>) {
        if ids.is_empty() {
            return;
        }
        let Some(session) = self.uvm_roots.get(&root).map(|r| r.session.clone()) else { return };
        self.worker.submit(Job::Space(
            root,
            Box::new(move |_, _| ids.into_iter().filter_map(|id| session.ack(id).err()).map(|e| format!("ERROR uvm: {e} [host]")).collect()),
        ));
    }

    /// The faults the host reports. One at a page the guest has mapped is the shadow's own lag:
    /// it is repaired here. The others are for the guest.
    pub fn uvm_faults(&mut self, reg: &Registry, gm: &mut GpuMem) -> Taken {
        let mut out = Taken::default();
        let roots: Vec<(u64, Arc<Session>)> = self.uvm_roots.iter().map(|(r, u)| (*r, u.session.clone())).collect();
        for (root, session) in roots {
            let new = match session.faults() {
                Ok(f) if f.is_empty() => continue,
                Ok(f) => f,
                Err(e) => {
                    out.notes.push(format!("ERROR uvm: {e} [host]"));
                    continue;
                }
            };
            self.uvm_stats.reported += new.len() as u64;
            out.notes.extend(self.resync(reg, gm, Some(root)).notes);
            let mut repaired = Vec::new();
            let look = Look::new(reg);
            for f in new {
                let chid = self
                    .channels
                    .iter()
                    .find(|(_, hc)| hc.shadow_root == Some(root) && hc.uvm == Some(f.channel))
                    .map(|(c, _)| *c);
                let ch = chid.and_then(|c| reg.channel(c));
                let ending = self.uvm_roots.get_mut(&root).and_then(|r| r.ending.as_mut());
                let (Some(ch), None) = (ch, &ending) else {
                    if let (Some(e), Some(at)) = (ending, cancel_at(&f)) {
                        if e.at.len() < CANCELS {
                            e.at.insert(at);
                        }
                    }
                    repaired.push(f.id); // of a channel that goes
                    continue;
                };
                let instance = ch.structures.first().map(|(t, _)| *t);
                match (self.uvm_verdict(&look, gm, root, &f), instance) {
                    (Verdict::Synced, _) => {
                        self.uvm_stats.synced += 1;
                        repaired.push(f.id);
                    }
                    // The guest would take it for an access to memory it has freed, and cancel
                    // it. If the access still waits, the replay brings a newer packet.
                    (Verdict::Guest, _) if look.before_unmap(gm, root, &f) => {
                        self.uvm_stats.stale += 1;
                        repaired.push(f.id);
                    }
                    (Verdict::Guest, Some(instance)) => {
                        out.give.push(guest_fault(&f, ch, instance));
                        let seq = self.uvm_stats.given;
                        self.uvm_stats.given += 1;
                        let r = self.uvm_roots.get_mut(&root).expect("a root of the list");
                        r.open.push(Open { fault: f, chid: ch.chid, seq });
                    }
                    (Verdict::Dead(why), _) => out.dead.push(Dead {
                        root,
                        chid: ch.chid,
                        text: format!("Leandro: channel {} faulted: {}: {why}", ch.chid, describe(&f)),
                        cancel: cancel_at(&f),
                    }),
                    (Verdict::Guest, None) => out.dead.push(Dead {
                        root,
                        chid: ch.chid,
                        text: format!("Leandro: channel {} faulted: {}: it has no instance block", ch.chid, describe(&f)),
                        cancel: cancel_at(&f),
                    }),
                }
            }
            self.uvm_repaired(root, repaired, reg.gpu_clock());
        }
        out
    }

    fn uvm_verdict(&mut self, look: &Look, gm: &GpuMem, root: u64, f: &Fault) -> Verdict {
        if f.kind >= KIND_FATAL || f.flags & F_PHYSICAL != 0 {
            return Verdict::Dead("no mapping can repair it");
        }
        if f.flags & F_REPLAYABLE == 0 {
            return Verdict::Dead("a fault of a copy engine or of the host interface, which are not repaired yet");
        }
        let unit = f.va & !((2 << 20) - 1);
        let page = gm.fb.with_walk(Target::Fb(root), |c| {
            let l = c.unit_leaves(unit).iter().find(|l| l.0 <= f.va && f.va < l.0 + l.2)?;
            let prot = c.unit_protected(unit).iter().find(|p| p.0 == l.0).map_or(0, |p| p.1);
            Some((l.0, prot, c.generation()))
        });
        let Some((leaf, _, generation)) = page.flatten().filter(|p| allows(p.1, f.access)) else {
            return Verdict::Guest;
        };
        if self.shadows.get(&root).is_some_and(|sp| sp.front.refuses(leaf) || sp.exclude.iter().any(|(lo, hi)| (*lo..*hi).contains(&f.va))) {
            return Verdict::Dead("the guest's page there cannot be mapped on the host");
        }
        let r = self.uvm_roots.get_mut(&root).expect("a root of the list");
        if r.synced.len() > 4096 {
            r.synced.clear();
        }
        if r.synced.entry(f.va).or_default().again(generation, f.gpu_ns, look.at().0) > STUCK {
            return Verdict::Dead("the page is mapped, and the access faults all the same");
        }
        Verdict::Synced
    }

    /// A push of the guest's nvidia-uvm asks for `op`; it has read the first `read` faults it was
    /// given. A cancel ends whatever waits, read or not; one that finds nothing was for an old
    /// packet and says nothing about the next access there, which may be another allocation's.
    /// After a replay the accesses try again, on tables that have what the guest wrote before
    /// it: nvidia-uvm invalidates no TLB for a page that was not mapped.
    pub fn uvm_op(&mut self, reg: &Registry, gm: &mut GpuMem, op: FaultOp, read: u64) -> Taken {
        let mut out = Taken::default();
        let now = crate::uvmhost::now_ns();
        self.uvm_stats.replays += u64::from(op == FaultOp::Replay);
        if op != FaultOp::Replay {
            for (root, r) in &mut self.uvm_roots {
                let instance = |chid| reg.channel(chid).and_then(|c| c.structures.first().map(|(t, _)| *t));
                out.dead.extend(r.open.iter().filter(|o| cancels(&op, *root, &o.fault, instance(o.chid))).map(|o| no_page(*root, o.chid, &o.fault)));
            }
            return out;
        }
        let mut roots = Vec::new();
        for (root, r) in &mut self.uvm_roots {
            let (hit, rest): (Vec<Open>, Vec<Open>) = std::mem::take(&mut r.open).into_iter().partition(|o| o.seq < read);
            r.open = rest;
            if !hit.is_empty() {
                roots.push((*root, hit));
            }
        }
        for (root, hit) in roots {
            out.notes.extend(self.resync(reg, gm, Some(root)).notes);
            let mut repaired = Vec::new();
            let look = Look::new(reg);
            for mut o in hit {
                let ch = reg.channel(o.chid);
                let instance = ch.and_then(|c| c.structures.first().map(|(t, _)| *t));
                match (self.uvm_verdict(&look, gm, root, &o.fault), ch, instance) {
                    // nvidia-uvm replays before it cancels, to see whether the access is still
                    // there: this one may have been served long ago.
                    (Verdict::Guest, ..) if look.before_unmap(gm, root, &o.fault) => {
                        self.uvm_stats.stale += 1;
                        repaired.push(o.fault.id);
                    }
                    // On the card the access comes back at once, before the replay is done.
                    (Verdict::Guest, Some(ch), Some(instance)) => {
                        out.give.push(guest_fault(&o.fault, ch, instance));
                        o.seq = self.uvm_stats.given;
                        self.uvm_stats.given += 1;
                        self.uvm_stats.again += 1;
                        self.uvm_roots.get_mut(&root).expect("a root of the list").open.push(o);
                    }
                    (Verdict::Dead(why), Some(_), _) => out.dead.push(Dead {
                        root,
                        chid: o.chid,
                        text: format!("Leandro: channel {} faulted: {}: {why}", o.chid, describe(&o.fault)),
                        cancel: cancel_at(&o.fault),
                    }),
                    _ => {
                        self.uvm_stats.answered += 1;
                        self.uvm_stats.longest_us = self.uvm_stats.longest_us.max(now.saturating_sub(o.fault.host_ns) / 1000);
                        repaired.push(o.fault.id);
                    }
                }
            }
            self.uvm_repaired(root, repaired, reg.gpu_clock());
        }
        out
    }

    /// The channels whose accesses the guest left waiting for too long.
    pub fn uvm_overdue(&self) -> Vec<Dead> {
        let now = crate::uvmhost::now_ns();
        let late = |r: &Root| r.open.iter().find(|o| now.saturating_sub(o.fault.host_ns) > ANSWER_WITHIN).map(|o| (o.chid, o.fault));
        self.uvm_roots
            .iter()
            .filter_map(|(root, r)| {
                let (chid, f) = late(r)?;
                let text = format!("Leandro: channel {chid} faulted: {}: the guest brought no page within {} s", describe(&f), ANSWER_WITHIN / 1_000_000_000);
                Some(Dead { root: *root, chid, text, cancel: cancel_at(&f) })
            })
            .collect()
    }

    /// The programs of `d.root` are dead. With an access to cancel the host RM ends the channel;
    /// otherwise the guest has been told, and every access that waits ends without its page.
    pub fn uvm_kill(&mut self, d: &Dead) {
        let Some(r) = self.uvm_roots.get_mut(&d.root) else { return };
        let mut open: Vec<Open> = std::mem::take(&mut r.open);
        let ids = open.iter().map(|o| o.fault.id).collect();
        let first = r.ending.is_none();
        let e = r.ending.get_or_insert_with(|| Ending { chid: d.chid, since: Instant::now(), at: BTreeSet::new(), over: false });
        e.at.extend(open.drain(..).filter_map(|o| cancel_at(&o.fault)).chain(d.cancel).take(CANCELS));
        self.uvm_stats.dead += u64::from(first);
        if d.cancel.is_some() {
            self.uvm_cancel(d.root);
        } else {
            e.over = true;
            self.worker.submit(Job::Space(d.root, Box::new(|hm, sv| sv.map_or(Vec::new(), |sv| sv.uvm_flood(hm)))));
        }
        self.uvm_ack(d.root, ids);
    }

    fn uvm_cancel(&mut self, root: u64) {
        let Some(e) = self.uvm_roots.get(&root).and_then(|r| r.ending.as_ref()) else { return };
        let at: Vec<_> = e.at.iter().copied().collect();
        self.worker.submit(Job::Space(root, Box::new(move |hm, sv| sv.map_or(Vec::new(), |sv| sv.uvm_cancel(hm, &at)))));
    }

    /// Whether the host RM has yet to end a channel ([`Self::uvm_pursue`]).
    pub fn uvm_ending(&self) -> bool {
        self.uvm_roots.values().any(|r| r.ending.as_ref().is_some_and(|e| !e.over))
    }

    /// Cancel again where the access was on its way through a replay when the cancel came. The
    /// channels for which that does not work.
    pub fn uvm_pursue(&mut self) -> Vec<Dead> {
        let mut out = Vec::new();
        let ending: Vec<(u64, u32, Instant)> =
            self.uvm_roots.iter().filter_map(|(root, r)| r.ending.as_ref().filter(|e| !e.over).map(|e| (*root, e.chid, e.since))).collect();
        for (root, chid, since) in ending {
            if self.rc_notifier(chid).is_none_or(|n| n.iter().any(|b| *b != 0)) {
                if let Some(e) = self.uvm_roots.get_mut(&root).and_then(|r| r.ending.as_mut()) {
                    e.over = true;
                }
            } else if since.elapsed() > RC_WITHIN {
                let text = format!("Leandro: channel {chid} faulted, and the host did not end it within {} ms", RC_WITHIN.as_millis());
                out.push(Dead { root, chid, text, cancel: None });
            } else {
                self.uvm_cancel(root);
            }
        }
        out
    }

    /// Faults the guest was given and has not answered.
    pub fn uvm_open(&self) -> usize {
        self.uvm_roots.values().map(|r| r.open.len()).sum()
    }

    /// For the live state dump: every VA space with its open faults and the module's counters.
    pub fn uvm_state(&self) -> Vec<String> {
        let root = |(root, r): (&u64, &Root)| {
            let open: Vec<_> = r.open.iter().take(8).map(|o| format!("#{} chid {} {}", o.seq, o.chid, describe(&o.fault))).collect();
            let ending = r.ending.as_ref().map(|e| format!("; ending chid {} since {} ms, over {}", e.chid, e.since.elapsed().as_millis(), e.over));
            format!("uvm root {root:#x}: {:?}; {} open to the guest: {}{}", r.session.stats(), r.open.len(), open.join(", "), ending.unwrap_or_default())
        };
        self.uvm_line().into_iter().chain([self.worker.progress.state_line()]).chain(self.uvm_roots.iter().map(root)).collect()
    }

    /// The exit summary's line.
    pub fn uvm_line(&self) -> Option<String> {
        self.uvm.as_ref()?;
        let s = &self.uvm_stats;
        Some(format!(
            "uvm: {} fault(s) reported by the host: {} repaired without the guest, {} from before an unmap, {} given to it ({} again), {} answered by {} replay(s) (the slowest after {} us); {} VA space(s) ended by a fault",
            s.reported, s.synced, s.stale, s.given, s.again, s.answered, s.replays, s.longest_us, s.dead
        ))
    }
}

/// `f` in the terms of the guest, whose channel is `ch`.
fn guest_fault(f: &Fault, ch: &crate::channel::Channel, instance: Target) -> GuestFault {
    let hub = f.flags & F_HUB != 0;
    GuestFault {
        instance,
        va: f.va,
        timestamp: f.gpu_ns,
        kind: f.kind,
        access: f.access,
        gpc: f.gpc,
        client: f.client,
        hub,
        veid: ch.subctx.filter(|_| !hub).map_or(0, |s| s.id as u16),
        engine: None,
        replayable: true,
    }
}

fn no_page(root: u64, chid: u32, f: &Fault) -> Dead {
    Dead { root, chid, text: format!("Leandro: channel {chid} faulted: {}: the guest has no page for it", describe(f)), cancel: cancel_at(f) }
}

enum Verdict {
    /// The guest has the page: the sync just planned brings it.
    Synced,
    /// The guest has to map it.
    Guest,
    Dead(&'static str),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_repairs_wait_for_the_last_shadow_job() {
        let progress = crate::invgate::Progress::default();
        progress.begin(1, 0x10000);
        progress.begin(2, 0x20000);
        progress.finish(2);
        assert!(!repair_here(&progress, 1));
        progress.finish(1);
        assert!(repair_here(&progress, 16));
        assert!(!repair_here(&progress, 17));
    }

    /// 2026-12-24: under load the host read one burst of packets for 2 ms, a new fault each time
    /// the last one was repaired, and a program with nothing wrong was ended.
    #[test]
    fn old_packets_of_a_repaired_page_do_not_end_its_channel() {
        let mut r = Repairs::default();
        for i in 0..1000 {
            assert_eq!(r.again(1, 5_000, 10_000 + 15_000 * i), 1);
        }
        // An access that faults after every repair is stuck.
        let from = 20_000_000;
        let n = (0..u64::from(STUCK)).map(|i| r.again(1, from + 15_000 * i + 5_000, from + 15_000 * (i + 1))).last();
        assert_eq!(n, Some(STUCK + 1));
        // A change of the guest's tables gives it another chance.
        assert_eq!(r.again(2, from * 2, from * 2 + 1), 1);
    }

    #[test]
    fn a_restricted_page_lets_reads_through() {
        for access in [0, 1] {
            assert!(allows(PROT_READ_ONLY | PROT_NO_ATOMICS, access));
        }
        assert!(allows(PROT_NO_ATOMICS, 2) && !allows(PROT_READ_ONLY, 2));
        for access in [3, 4] {
            assert!(allows(0, access) && !allows(PROT_NO_ATOMICS, access) && !allows(PROT_READ_ONLY, access));
        }
    }
}
