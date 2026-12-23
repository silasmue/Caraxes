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

/// So long the guest may leave an access waiting, in ns. The graphics engine runs nothing else
/// meanwhile, not even the host's desktop (host-module/leandro_uvm/README.md), and after about 4 s
/// the host RM ends the channel itself.
const ANSWER_WITHIN: u64 = 2_000_000_000;

/// The faults of one shadow VA space.
pub(super) struct Root {
    session: Arc<Session>,
    open: Vec<Open>,
    /// Repairs without the guest, by page: how many since this generation of the walk.
    synced: BTreeMap<u64, (u64, u32)>,
    /// Its programs are dead: nothing faults any more (shadow.rs `uvm_flood`).
    dead: bool,
}

impl Root {
    pub(super) fn new(session: Arc<Session>) -> Self {
        Root { session, open: Vec::new(), synced: BTreeMap::new(), dead: false }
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
    given: u64,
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

fn describe(f: &Fault) -> String {
    let access = ["prefetch", "read", "write", "weak atomic", "atomic"].get(usize::from(f.access)).copied().unwrap_or("access");
    let kind = ["no page table", "no page", "no atomics", "read-only", "write-only"].get(usize::from(f.kind)).copied().unwrap_or("fatal");
    format!("{access} at {:#x} ({kind}, GPC {} client {:#x})", f.va, f.gpc, f.client)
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

    /// Take host channel `id` of `root` off the card for good, before the RM frees it.
    pub(super) fn uvm_end(&mut self, root: u64, id: u32) {
        if let Some(r) = self.uvm_roots.get_mut(&root) {
            r.open.retain(|o| o.fault.channel != id);
        }
        self.worker.submit(Job::Space(root, Box::new(move |hm, sv| sv.map_or(Vec::new(), |sv| sv.uvm_end(hm, id)))));
        self.worker.wait_root(root);
    }

    /// The context buffers of the freed channel `id`.
    pub(super) fn uvm_forget(&mut self, root: u64, id: u32) {
        self.worker.submit(Job::Space(root, Box::new(move |hm, sv| sv.map_or(Vec::new(), |sv| sv.uvm_forget(hm, id)))));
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
            for f in new {
                let chid = self
                    .channels
                    .iter()
                    .find(|(_, hc)| hc.shadow_root == Some(root) && hc.uvm == Some(f.channel))
                    .map(|(c, _)| *c);
                let ch = chid.and_then(|c| reg.channel(c));
                let (Some(ch), false) = (ch, self.uvm_roots.get(&root).is_none_or(|r| r.dead)) else {
                    repaired.push(f.id); // of a channel that goes
                    continue;
                };
                let instance = ch.structures.first().map(|(t, _)| *t);
                match (self.uvm_verdict(gm, root, &f), instance) {
                    (Verdict::Synced, _) => {
                        self.uvm_stats.synced += 1;
                        repaired.push(f.id);
                    }
                    (Verdict::Guest, Some(instance)) => {
                        let hub = f.flags & F_HUB != 0;
                        out.give.push(GuestFault {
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
                        });
                        let seq = self.uvm_stats.given;
                        self.uvm_stats.given += 1;
                        let r = self.uvm_roots.get_mut(&root).expect("a root of the list");
                        r.open.push(Open { fault: f, chid: ch.chid, seq });
                    }
                    (Verdict::Dead(why), _) => out.dead.push(Dead {
                        root,
                        chid: ch.chid,
                        text: format!("Leandro: channel {} faulted: {}: {why}", ch.chid, describe(&f)),
                    }),
                    (Verdict::Guest, None) => out.dead.push(Dead {
                        root,
                        chid: ch.chid,
                        text: format!("Leandro: channel {} faulted: {}: it has no instance block", ch.chid, describe(&f)),
                    }),
                }
            }
            self.uvm_ack(root, repaired);
        }
        out
    }

    fn uvm_verdict(&mut self, gm: &GpuMem, root: u64, f: &Fault) -> Verdict {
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
        let n = r.synced.entry(f.va).or_insert((generation, 0));
        *n = if n.0 == generation { (generation, n.1 + 1) } else { (generation, 1) };
        if n.1 > STUCK {
            return Verdict::Dead("the page is mapped, and the access faults all the same");
        }
        Verdict::Synced
    }

    /// A push of the guest's nvidia-uvm asks for `op`; it has read the first `read` faults it was
    /// given. After a replay the accesses try again, on tables that have what the guest wrote
    /// before it: nvidia-uvm invalidates no TLB for a page that was not mapped.
    pub fn uvm_op(&mut self, reg: &Registry, gm: &mut GpuMem, op: FaultOp, read: u64) -> Taken {
        let mut out = Taken::default();
        let hits = |o: &Open, root: u64| match op {
            FaultOp::Replay => true,
            FaultOp::CancelVa { pdb, va, writes } => {
                pdb.is_none_or(|p| p == Target::Fb(root)) && o.fault.va & !0xFFF == va && (!writes || o.fault.access >= 2)
            }
            FaultOp::Cancel(None) => true,
            FaultOp::Cancel(i) => i == reg.channel(o.chid).and_then(|c| c.structures.first().map(|(t, _)| *t)),
        };
        let mut roots = Vec::new();
        for (root, r) in &mut self.uvm_roots {
            let (hit, rest): (Vec<Open>, Vec<Open>) = std::mem::take(&mut r.open).into_iter().partition(|o| o.seq < read && hits(o, *root));
            r.open = rest;
            if !hit.is_empty() {
                roots.push((*root, hit));
            }
        }
        self.uvm_stats.replays += u64::from(op == FaultOp::Replay);
        let now = crate::uvmhost::now_ns();
        for (root, hit) in roots {
            if op != FaultOp::Replay {
                for o in &hit {
                    if !out.dead.iter().any(|d| d.chid == o.chid) {
                        out.dead.push(Dead {
                            root,
                            chid: o.chid,
                            text: format!("Leandro: channel {} faulted: {}: the guest has no page for it", o.chid, describe(&o.fault)),
                        });
                    }
                }
                continue;
            }
            self.uvm_stats.answered += hit.len() as u64;
            let longest = hit.iter().map(|o| now.saturating_sub(o.fault.host_ns) / 1000).max().unwrap_or(0);
            self.uvm_stats.longest_us = self.uvm_stats.longest_us.max(longest);
            out.notes.extend(self.resync(reg, gm, Some(root)).notes);
            self.uvm_ack(root, hit.into_iter().map(|o| o.fault.id).collect());
        }
        out
    }

    /// The channels whose faults the guest left unanswered for too long.
    pub fn uvm_overdue(&self) -> Vec<Dead> {
        let now = crate::uvmhost::now_ns();
        let late = |r: &Root| r.open.iter().find(|o| now.saturating_sub(o.fault.host_ns) > ANSWER_WITHIN).map(|o| (o.chid, describe(&o.fault)));
        self.uvm_roots
            .iter()
            .filter_map(|(root, r)| {
                let (chid, fault) = late(r)?;
                let text = format!("Leandro: channel {chid} faulted: {fault}: no answer from the guest for {} s", ANSWER_WITHIN / 1_000_000_000);
                Some(Dead { root: *root, chid, text })
            })
            .collect()
    }

    /// The programs of `root` are dead and have been told: every access that waits ends.
    pub fn uvm_kill(&mut self, root: u64) {
        let Some(r) = self.uvm_roots.get_mut(&root).filter(|r| !r.dead) else { return };
        r.dead = true;
        r.open.clear();
        self.uvm_stats.dead += 1;
        self.worker.submit(Job::Space(root, Box::new(|hm, sv| sv.map_or(Vec::new(), |sv| sv.uvm_flood(hm)))));
    }

    /// Faults the guest was given and has not answered.
    pub fn uvm_open(&self) -> usize {
        self.uvm_roots.values().map(|r| r.open.len()).sum()
    }

    /// The exit summary's line.
    pub fn uvm_line(&self) -> Option<String> {
        self.uvm.as_ref()?;
        let s = &self.uvm_stats;
        Some(format!(
            "uvm: {} fault(s) reported by the host: {} repaired without the guest, {} given to it, {} of those answered by {} replay(s) (the slowest after {} us); {} VA space(s) ended by a fault",
            s.reported, s.synced, s.given, s.answered, s.replays, s.longest_us, s.dead
        ))
    }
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
