// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The guest's ZCULL context-switch binding on the host GR context
//! (docs/research/zcull-bind-2026-10-13.md).
//!
//! A graphics client binds a buffer to its channel with `NV2080_CTRL_CMD_GR_CTXSW_ZCULL_BIND`
//! {mode SEPARATE_BUFFER, VA}: the card then saves the ZCULL tables into that buffer at a
//! context switch and restores them, instead of resetting them (NO_CTXSW, the default of a
//! mirrored host context). The host desktop shares the card, so a guest context is switched
//! all the time.
//!
//! - **Owner.** The binding is the GR context's, which the channels of a TSG share
//!   (`kgrctxFromKernelChannel`, 615 tree: src/nvidia/src/kernel/gpu/gr/
//!   kernel_graphics_context.c:52-87): one record per guest TSG (or bare channel,
//!   [`Ledger`], kept by the registry), one [`Lease`] per host TSG.
//! - **Size.** The save writes the host's engine-context size of `GRAPHICS_ZCULL`
//!   ([`ENGINE_ID`], `FIFO_GET_ENGINE_CONTEXT_PROPERTIES`; 0x78600 on the TU106) from the
//!   bound VA. The control has no length and the host RM cannot check the mapping: a save
//!   into an unmapped VA is a GR MMU fault of that context (host Xid 31).
//! - **Rule.** The host context is bound only while the shadow VA space mirrors every byte
//!   of `[va, va + size)` as a guest leaf, and the binding is taken back (BIND {NO_CTXSW,
//!   VA 0}) before the shadow unmaps any of it and before the TSG's last host channel is
//!   freed. The leases live with the shadow VA space on the shadow worker, where the maps
//!   and unmaps happen in order (shadow.rs calls [`Leases::before_unmap`] and
//!   [`Leases::settle`]); the mirror sends [`Op`]s as jobs of the shadow root.
//! - **Never onto a stale image.** A restore loads what the last save wrote. A lease taken
//!   back before an unmap is not bound again, and the mirror hands one guest request to one
//!   host context only (mirror.rs `zcull_sync`); a changed guest BIND is a new request.
//! - **Unbind is synchronous.** The guest frees its buffer right after its unbind (or its
//!   rebind to another buffer) returns, and may reuse the memory. So the mirror waits for
//!   the worker's take-back before it answers that control (mirror.rs `zcull_sync`), and
//!   before it frees the lease's host channel (`zcull_before_free`). A new binding is not
//!   waited for.
//! - **Refusal.** A BIND the host refuses, or that `GR_GET_CTXSW_MODES` does not confirm,
//!   leaves the context in NO_CTXSW as before, with one WARN line; the guest's control was
//!   answered NV_OK already.
//!
//! The same control, the same mode and the guest's own VA reach the host RM, on the device's
//! own client and host channel (NON_PRIVILEGED, export flags 0x90348). GLOBAL (mode 0) is
//! never sent: it is the card's shared state.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

const NV_OK: u32 = 0;
const NV_ERR_INVALID_ARGUMENT: u32 = 0x1f;

/// `CARAXES_ZCULL_BIND=1` applies the guest's binding to the host context. Off by default:
/// with it on, a Windows guest's Fire Strike ran into display-driver timeouts (TDRs) in
/// three of five runs, with no host Xid (docs/research/zcull-bind-2026-10-13.md). Without
/// it the BIND is recorded and every host context stays in NO_CTXSW, as before.
pub const ENV: &str = "CARAXES_ZCULL_BIND";

/// `NV2080_CTRL_CMD_GR_CTXSW_ZCULL_BIND` and its params {hClient @0, hChannel @4, vMemPtr
/// @8, zcullMode @16}, 24 bytes with the trailing alignment (615 tree:
/// src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080gr.h:575-620).
pub const CMD_BIND: u32 = 0x2080_1208;
pub const BIND_SIZE: usize = 24;
/// `NV2080_CTRL_CTXSW_ZCULL_MODE_*` (ctrl2080gr.h:462-464).
pub const MODE_GLOBAL: u32 = 0;
pub const MODE_NO_CTXSW: u32 = 1;
pub const MODE_SEPARATE_BUFFER: u32 = 2;
/// `NV0080_CTRL_FIFO_GET_ENGINE_CONTEXT_PROPERTIES_ENGINE_ID_GRAPHICS_ZCULL`
/// (ctrl0080fifo.h:130): the size and alignment of the ZCULL save area.
pub const ENGINE_ID: u32 = 8;

pub fn mode_name(mode: u32) -> &'static str {
    match mode {
        MODE_GLOBAL => "GLOBAL",
        MODE_NO_CTXSW => "NO_CTXSW",
        MODE_SEPARATE_BUFFER => "SEPARATE_BUFFER",
        _ => "unknown",
    }
}

/// One guest BIND.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bind {
    pub h_client: u32,
    pub h_channel: u32,
    pub va: u64,
    pub mode: u32,
}

impl Bind {
    /// `None` unless the payload is the SDK's 24 bytes.
    pub fn decode(params: &[u8]) -> Option<Self> {
        (params.len() == BIND_SIZE).then(|| Bind {
            h_client: u32::from_le_bytes(params[0..4].try_into().unwrap()),
            h_channel: u32::from_le_bytes(params[4..8].try_into().unwrap()),
            va: u64::from_le_bytes(params[8..16].try_into().unwrap()),
            mode: u32::from_le_bytes(params[16..20].try_into().unwrap()),
        })
    }

    /// The buffer VA of a SEPARATE_BUFFER binding; `None` for an unbind (mode 0 or 1) and
    /// for a binding without a buffer.
    pub fn separate(&self) -> Option<u64> {
        (self.mode == MODE_SEPARATE_BUFFER && self.va != 0).then_some(self.va)
    }

    pub fn describe(&self) -> String {
        format!(
            "client {:#x} channel {:#x} va {:#x} mode {} ({})",
            self.h_client,
            self.h_channel,
            self.va,
            self.mode,
            mode_name(self.mode)
        )
    }
}

/// The host payload: the device's own client `root` and host channel `channel`.
pub fn bind_params(root: u32, channel: u32, va: u64, mode: u32) -> [u8; BIND_SIZE] {
    let mut p = [0u8; BIND_SIZE];
    p[0..4].copy_from_slice(&root.to_le_bytes());
    p[4..8].copy_from_slice(&channel.to_le_bytes());
    p[8..16].copy_from_slice(&va.to_le_bytes());
    p[16..20].copy_from_slice(&mode.to_le_bytes());
    p
}

/// The guest's last BIND for one GR context owner, and the request it belongs to: `seq`
/// changes when the binding does (another VA or mode), not when the guest repeats it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recorded {
    pub bind: Bind,
    pub seq: u64,
}

/// The guest's bindings by guest object (the TSG, or a bare channel that has its own TSG).
/// Owned by the registry, which drops an entry with its guest object.
#[derive(Debug, Default)]
pub struct Ledger {
    by_guest: BTreeMap<(u32, u32), Recorded>,
    next_seq: u64,
    /// BINDs by mode (0, 1, 2).
    modes: [u64; 3],
    /// BINDs whose hChannel named no TSG or channel of this device.
    unresolved: u64,
}

impl Ledger {
    /// Record `b` for guest object `guest` (`None`: unresolved). Returns the record and
    /// whether it is a new request (the VA or the mode changed).
    pub fn record(&mut self, guest: Option<(u32, u32)>, b: &Bind) -> Option<(Recorded, bool)> {
        if let Some(n) = self.modes.get_mut(b.mode as usize) {
            *n += 1;
        }
        let Some(g) = guest else {
            self.unresolved += 1;
            return None;
        };
        if let Some(r) = self.by_guest.get_mut(&g) {
            if (r.bind.va, r.bind.mode) == (b.va, b.mode) {
                // The same binding through another handle of the context: no new request.
                r.bind = *b;
                return Some((*r, false));
            }
        }
        self.next_seq += 1;
        let r = Recorded { bind: *b, seq: self.next_seq };
        self.by_guest.insert(g, r);
        Some((r, true))
    }

    pub fn get(&self, guest: (u32, u32)) -> Option<Recorded> {
        self.by_guest.get(&guest).copied()
    }

    /// Keep the records of the guest objects `keep` accepts (the registry's free).
    pub fn retain(&mut self, mut keep: impl FnMut(&(u32, u32)) -> bool) {
        self.by_guest.retain(|k, _| keep(k));
    }

    pub fn len(&self) -> usize {
        self.by_guest.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_guest.is_empty()
    }

    /// `None` when the guest sent no BIND.
    pub fn summary(&self) -> Option<String> {
        if self.modes.iter().sum::<u64>() == 0 && self.unresolved == 0 {
            return None;
        }
        Some(format!(
            "zcull, guest BINDs: {} SEPARATE_BUFFER, {} NO_CTXSW, {} GLOBAL ({} unresolved); {} guest record(s) live at exit",
            self.modes[2],
            self.modes[1],
            self.modes[0],
            self.unresolved,
            self.by_guest.len()
        ))
    }
}

/// The two host calls, on the device's own unprivileged host client (`HostMemory`; the
/// tests use a recording fake).
pub trait Host {
    /// `GR_CTXSW_ZCULL_BIND` {own client, `channel`, `va`, `mode`} on the host subdevice;
    /// the NV status.
    fn zcull_bind(&self, channel: u32, va: u64, mode: u32) -> u32;
    /// The ZCULL mode `GR_GET_CTXSW_MODES` reports for host channel `channel`:
    /// `(status, mode)`.
    fn zcull_mode(&self, channel: u32) -> (u32, u32);
}

impl Host for crate::hostmem::HostMemory {
    fn zcull_bind(&self, channel: u32, va: u64, mode: u32) -> u32 {
        let mut p = bind_params(self.root(), channel, va, mode);
        self.control(self.subdevice(), CMD_BIND, &mut p)
    }

    fn zcull_mode(&self, channel: u32) -> (u32, u32) {
        let m = crate::preempt::CtxswHost::modes(self, channel);
        (m.status, m.zcull)
    }
}

/// What the mirror wants for one host TSG: its GR context saves ZCULL into `[va, va +
/// size)` of the shadow VA space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    /// The host TSG whose context is bound (the lease's key).
    pub tsg: u32,
    /// A live host channel of that TSG, which the host control names.
    pub channel: u32,
    /// The guest's buffer VA, and the host's save size and alignment ([`ENGINE_ID`]).
    pub va: u64,
    pub size: u64,
    pub align: u64,
    /// The guest channel, for the log.
    pub chid: u32,
}

impl Request {
    fn end(&self) -> u64 {
        self.va.saturating_add(self.size)
    }

    fn who(&self) -> String {
        format!(
            "host TSG {:#x} (guest chid {}, host channel {:#x}) [{:#x}, {:#x})",
            self.tsg,
            self.chid,
            self.channel,
            self.va,
            self.end()
        )
    }
}

/// A job of the shadow root (mirror.rs `Job::Zcull`), applied in order with its plans.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// Bind as soon as the range is mirrored. The same VA again only moves the lease to
    /// `channel`; another VA replaces the lease (the old range is taken back first).
    Want(Request),
    /// The guest unbound, or the TSG's last host channel is about to be freed: take the
    /// binding back and forget the lease.
    Drop { tsg: u32, why: &'static str },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Not applied yet: the shadow does not mirror the whole range.
    Waiting,
    /// Bound on the host and confirmed by the GET.
    Bound,
    /// The host refused the BIND (its status) or did not confirm it: NO_CTXSW, not retried.
    Refused(u32),
    /// Taken back before an unmap of its range: NO_CTXSW, not bound again (the buffer holds
    /// an image older than the context).
    TakenBack,
}

#[derive(Clone, Copy, Debug)]
pub struct Lease {
    pub req: Request,
    pub state: State,
    /// The "not mapped yet" line of this request is in the log.
    gap_noted: bool,
}

/// Counters of every shadow VA space of the device, for the exit summary.
#[derive(Debug, Default)]
pub struct Stats {
    pub bound: AtomicU64,
    pub refused: AtomicU64,
    /// Requests that waited for their range at least once.
    pub waited: AtomicU64,
    /// Bindings taken back before an unmap, at a guest unbind or channel free, and for a
    /// new VA.
    pub taken_back_unmap: AtomicU64,
    pub taken_back_drop: AtomicU64,
    pub taken_back_rebind: AtomicU64,
    /// Take-backs the host refused.
    pub take_back_failed: AtomicU64,
}

impl Stats {
    pub fn summary(&self) -> String {
        let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
        format!(
            "zcull, host GR contexts: {} bound SEPARATE_BUFFER on the guest's buffer, {} REFUSED (NO_CTXSW kept), {} waited for their range; taken back: {} before a shadow unmap, {} at an unbind or a channel free, {} for a new VA, {} take-back(s) REFUSED",
            l(&self.bound),
            l(&self.refused),
            l(&self.waited),
            l(&self.taken_back_unmap),
            l(&self.taken_back_drop),
            l(&self.taken_back_rebind),
            l(&self.take_back_failed)
        )
    }
}

/// A live host channel of a host TSG: the guest ChID, the guest's channel handle and the
/// host channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Member {
    pub chid: u32,
    pub h_channel: u32,
    pub host: u32,
}

/// What the mirror handed the shadow worker for one host TSG: a lease for the guest's
/// request `seq`, on shadow root `root`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sent {
    pub seq: u64,
    pub req: Request,
    pub root: u64,
}

/// What the mirror does for one host TSG at a guest BIND or a build commit
/// ([`sync_step`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Nothing: no binding wanted and none sent, the lease stands for the record, or no
    /// host channel exists yet (the build commit comes back).
    Keep,
    /// Send [`Op::Want`] for request `seq`.
    Want(Request, u64),
    /// Send [`Op::Drop`]: the guest unbound.
    Drop(&'static str),
    /// Request `seq` was handed to an earlier host context of this guest context: this one
    /// stays in NO_CTXSW (the buffer holds the earlier context's image).
    Stale(u64),
    /// The host did not answer its ZCULL save size: nothing is bound.
    NoSize,
}

/// The step for host TSG `tsg` with the guest's `record`, its live host channels
/// `members`, the lease the mirror sent (`lease`), the request last handed to a host
/// context of the same guest object (`applied`) and the host's save size and alignment
/// (`props`, [`ENGINE_ID`]).
pub fn sync_step(
    tsg: u32,
    record: Option<Recorded>,
    members: &[Member],
    lease: Option<Sent>,
    applied: Option<u64>,
    props: Option<(u64, u64)>,
) -> Step {
    let Some((r, va)) = record.and_then(|r| r.bind.separate().map(|va| (r, va))) else {
        return if lease.is_some() { Step::Drop("at the guest's unbind") } else { Step::Keep };
    };
    // The channel the guest named when it is hosted, else another member: the context is
    // the TSG's.
    let Some(m) = members.iter().find(|m| m.h_channel == r.bind.h_channel).or(members.first()) else {
        return Step::Keep;
    };
    match lease {
        Some(s) if s.seq == r.seq && members.iter().any(|m| m.host == s.req.channel) => return Step::Keep,
        Some(_) => {}
        None if applied == Some(r.seq) => return Step::Stale(r.seq),
        None => {}
    }
    let Some((size, align)) = props else {
        return Step::NoSize;
    };
    Step::Want(Request { tsg, channel: m.host, va, size, align, chid: m.chid }, r.seq)
}

/// What the mirror does with a TSG's lease before it frees host channel `dying`
/// ([`free_step`]); a `Move` and a `Drop` are waited for on the worker before the free.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FreeStep {
    /// The lease names another live channel.
    Keep,
    /// The lease moves to this member ([`Op::Want`] with the same buffer: no host call).
    Move(Request),
    /// The TSG's last host channel goes: [`Op::Drop`], the binding is taken back first.
    Drop,
}

pub fn free_step(lease: &Sent, dying: u32, others: &[Member]) -> FreeStep {
    if lease.req.channel != dying {
        return FreeStep::Keep;
    }
    match others.first() {
        Some(m) => FreeStep::Move(Request { channel: m.host, chid: m.chid, ..lease.req }),
        None => FreeStep::Drop,
    }
}

/// Whether the shadow mirrors every byte of `[lo, hi)`: `Ok` describes the backing for the
/// log, `Err(va)` names the first gap.
pub type Covered<'a> = &'a dyn Fn(u64, u64) -> Result<String, u64>;

/// The leases of one shadow VA space, by host TSG.
#[derive(Debug, Default)]
pub struct Leases {
    by_tsg: BTreeMap<u32, Lease>,
    pub stats: Arc<Stats>,
}

fn log(line: String) -> String {
    eprintln!("vfio-user-nvgpu: {line}");
    line
}

impl Leases {
    pub fn new(stats: Arc<Stats>) -> Self {
        Leases { by_tsg: BTreeMap::new(), stats }
    }

    pub fn is_empty(&self) -> bool {
        self.by_tsg.is_empty()
    }

    pub fn get(&self, tsg: u32) -> Option<&Lease> {
        self.by_tsg.get(&tsg)
    }

    /// A lease still waits for its range ([`Self::settle`] has work).
    pub fn waiting(&self) -> bool {
        self.by_tsg.values().any(|l| l.state == State::Waiting)
    }

    /// The host context back to NO_CTXSW without a buffer. Whether the host took it. A
    /// refusal before an unmap (`unmap`) is an error: the context may still save into the
    /// range. Before its channel's free it is a warning: the free ends the context (a
    /// channel the host stopped after an RC may refuse the control).
    fn take_back<H: Host + ?Sized>(&self, host: &H, req: &Request, why: &str, unmap: bool, out: &mut Vec<String>) -> bool {
        let t0 = Instant::now();
        let st = host.zcull_bind(req.channel, 0, MODE_NO_CTXSW);
        if st == NV_OK {
            out.push(log(format!(
                "zcull: {}: taken back to NO_CTXSW {why}, in {} us [host]",
                req.who(),
                t0.elapsed().as_micros()
            )));
            true
        } else {
            self.stats.take_back_failed.fetch_add(1, Ordering::Relaxed);
            out.push(log(format!(
                "{} zcull: {}: the take-back to NO_CTXSW {why} was REFUSED {st:#x}{} [host]",
                if unmap { "ERROR" } else { "WARN" },
                req.who(),
                if unmap { "; the host context may still save into the range" } else { "" }
            )));
            false
        }
    }

    /// Bind a waiting lease when its whole range is mirrored.
    fn try_bind<H: Host + ?Sized>(&mut self, host: &H, tsg: u32, covered: Covered, out: &mut Vec<String>) {
        let Some(l) = self.by_tsg.get_mut(&tsg).filter(|l| l.state == State::Waiting) else {
            return;
        };
        let req = l.req;
        if req.size == 0 || req.align == 0 || req.va % req.align != 0 {
            l.state = State::Refused(NV_ERR_INVALID_ARGUMENT);
            self.stats.refused.fetch_add(1, Ordering::Relaxed);
            out.push(log(format!(
                "WARN zcull: {}: not applied: the VA does not fit the host's save area (size {:#x}, alignment {:#x}); NO_CTXSW kept [guest]",
                req.who(),
                req.size,
                req.align
            )));
            return;
        }
        let backing = match covered(req.va, req.end()) {
            Ok(b) => b,
            Err(gap) => {
                if !l.gap_noted {
                    l.gap_noted = true;
                    self.stats.waited.fetch_add(1, Ordering::Relaxed);
                    out.push(log(format!(
                        "zcull: {}: not bound yet: the shadow does not mirror {gap:#x}; bound when the whole range is mapped [guest]",
                        req.who()
                    )));
                }
                return;
            }
        };
        let t0 = Instant::now();
        let st = host.zcull_bind(req.channel, req.va, MODE_SEPARATE_BUFFER);
        let us = t0.elapsed().as_micros();
        let (get, mode) = if st == NV_OK { host.zcull_mode(req.channel) } else { (st, 0) };
        if st == NV_OK && get == NV_OK && mode == MODE_SEPARATE_BUFFER {
            l.state = State::Bound;
            self.stats.bound.fetch_add(1, Ordering::Relaxed);
            out.push(log(format!(
                "zcull: {}: SEPARATE_BUFFER bound on the guest's buffer ({backing}) in {us} us, host GET zcull {mode:#x} [host]",
                req.who()
            )));
            return;
        }
        l.state = State::Refused(if st != NV_OK { st } else { get });
        self.stats.refused.fetch_add(1, Ordering::Relaxed);
        out.push(log(format!(
            "WARN zcull: {}: SEPARATE_BUFFER REFUSED by the host (BIND {st:#x}{}); NO_CTXSW kept, as before this binding; the guest's BIND was answered NV_OK [host]",
            req.who(),
            if st == NV_OK { format!(", GET {get:#x} zcull {mode:#x}") } else { String::new() }
        )));
        // An accepted BIND the GET did not confirm leaves no buffer behind.
        if st == NV_OK {
            self.take_back(host, &req, "after the unconfirmed BIND", false, out);
        }
    }

    /// Apply `op` now (the shadow worker, in order with the root's plans).
    pub fn request<H: Host + ?Sized>(&mut self, host: &H, op: Op, covered: Covered) -> Vec<String> {
        let mut out = Vec::new();
        match op {
            Op::Want(req) => {
                match self.by_tsg.get_mut(&req.tsg) {
                    // The same buffer: the context is the TSG's, only the handle moves.
                    Some(l) if (l.req.va, l.req.size) == (req.va, req.size) => {
                        l.req.channel = req.channel;
                        l.req.chid = req.chid;
                    }
                    Some(l) => {
                        let old = *l;
                        if old.state == State::Bound {
                            self.take_back(host, &old.req, "for the guest's new buffer", false, &mut out);
                            self.stats.taken_back_rebind.fetch_add(1, Ordering::Relaxed);
                        }
                        self.by_tsg.insert(req.tsg, Lease { req, state: State::Waiting, gap_noted: false });
                    }
                    None => {
                        self.by_tsg.insert(req.tsg, Lease { req, state: State::Waiting, gap_noted: false });
                    }
                }
                self.try_bind(host, req.tsg, covered, &mut out);
            }
            Op::Drop { tsg, why } => {
                if let Some(l) = self.by_tsg.remove(&tsg) {
                    if l.state == State::Bound {
                        self.take_back(host, &l.req, why, false, &mut out);
                        self.stats.taken_back_drop.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        out
    }

    /// Before the shadow unmaps host mappings in `[lo, hi)`: every lease bound into the
    /// range is taken back first, and stays so.
    pub fn before_unmap<H: Host + ?Sized>(&mut self, host: &H, lo: u64, hi: u64) -> Vec<String> {
        let mut out = Vec::new();
        let hit: Vec<u32> = self
            .by_tsg
            .iter()
            .filter(|(_, l)| l.state == State::Bound && l.req.va < hi && l.req.end() > lo)
            .map(|(t, _)| *t)
            .collect();
        for tsg in hit {
            let req = self.by_tsg[&tsg].req;
            self.take_back(
                host,
                &req,
                &format!("before the shadow unmaps [{lo:#x}, {hi:#x}); not bound again for this request"),
                true,
                &mut out,
            );
            self.stats.taken_back_unmap.fetch_add(1, Ordering::Relaxed);
            self.by_tsg.get_mut(&tsg).expect("lease").state = State::TakenBack;
        }
        out
    }

    /// After a plan: bind the leases whose range is mirrored now.
    pub fn settle<H: Host + ?Sized>(&mut self, host: &H, covered: Covered) -> Vec<String> {
        let mut out = Vec::new();
        let waiting: Vec<u32> = self
            .by_tsg
            .iter()
            .filter(|(_, l)| l.state == State::Waiting)
            .map(|(t, _)| *t)
            .collect();
        for tsg in waiting {
            self.try_bind(host, tsg, covered, &mut out);
        }
        out
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A host GR context per channel handle: its ZCULL mode and buffer, and the calls.
    #[derive(Default)]
    pub(crate) struct Fake {
        pub modes: RefCell<BTreeMap<u32, (u32, u64)>>,
        /// `(channel, va, mode)` of every BIND, in order.
        pub binds: RefCell<Vec<(u32, u64, u32)>>,
        /// A SEPARATE_BUFFER bind answers this status.
        pub refuse: Option<u32>,
        /// A NO_CTXSW bind answers this status.
        pub refuse_take_back: Option<u32>,
        /// The GET answers this instead of the context's mode.
        pub get: Option<(u32, u32)>,
    }

    impl Host for Fake {
        fn zcull_bind(&self, channel: u32, va: u64, mode: u32) -> u32 {
            self.binds.borrow_mut().push((channel, va, mode));
            let refusal = if mode == MODE_SEPARATE_BUFFER { self.refuse } else { self.refuse_take_back };
            if let Some(st) = refusal {
                return st;
            }
            self.modes.borrow_mut().insert(channel, (mode, va));
            NV_OK
        }
        fn zcull_mode(&self, channel: u32) -> (u32, u32) {
            self.get.unwrap_or_else(|| {
                (NV_OK, self.modes.borrow().get(&channel).map_or(MODE_NO_CTXSW, |m| m.0))
            })
        }
    }

    const TSG: u32 = 0x8000_0010;
    const CH: u32 = 0x8000_0020;
    const VA: u64 = 0xbf000;
    const SIZE: u64 = 0x78600;

    fn req(va: u64) -> Request {
        Request { tsg: TSG, channel: CH, va, size: SIZE, align: 0x1000, chid: 44 }
    }

    fn bind(client: u32, channel: u32, va: u64, mode: u32) -> Bind {
        Bind::decode(&bind_params(client, channel, va, mode)).unwrap()
    }

    fn all(_: u64, _: u64) -> Result<String, u64> {
        Ok("121 leaves, first Fb(0x1000)".into())
    }

    /// The payload of the Windows trace (C151): client c1d000c4, channel ff040029, VA
    /// 0xbf000, mode 2; the cleanup's {mode 1, VA 0}.
    #[test]
    fn the_bind_payload_decodes_and_the_host_payload_names_the_own_client() {
        let mut p = [0u8; BIND_SIZE];
        p[0..4].copy_from_slice(&0xc1d0_00c4u32.to_le_bytes());
        p[4..8].copy_from_slice(&0xff04_0029u32.to_le_bytes());
        p[8..16].copy_from_slice(&0xbf000u64.to_le_bytes());
        p[16..20].copy_from_slice(&2u32.to_le_bytes());
        let b = Bind::decode(&p).unwrap();
        assert_eq!(b, Bind { h_client: 0xc1d0_00c4, h_channel: 0xff04_0029, va: 0xbf000, mode: 2 });
        assert_eq!(b.separate(), Some(0xbf000));
        assert_eq!(b.describe(), "client 0xc1d000c4 channel 0xff040029 va 0xbf000 mode 2 (SEPARATE_BUFFER)");
        assert_eq!(bind(1, 2, 0, MODE_NO_CTXSW).separate(), None);
        assert_eq!(bind(1, 2, 0x1000, MODE_GLOBAL).separate(), None);
        assert_eq!(bind(1, 2, 0, MODE_SEPARATE_BUFFER).separate(), None, "no buffer");
        assert!(Bind::decode(&p[..20]).is_none());
        // Nothing of the guest's identity reaches the host: its own client and channel.
        let h = bind_params(0xc1d0_1234, 0x8000_0627, 0xbf000, 2);
        assert_eq!(&h[0..4], &0xc1d0_1234u32.to_le_bytes());
        assert_eq!(&h[4..8], &0x8000_0627u32.to_le_bytes());
        assert_eq!(&h[8..16], &0xbf000u64.to_le_bytes());
        assert_eq!(&h[16..24], &[2, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(BIND_SIZE, std::mem::size_of::<nvrm_sys::NV2080_CTRL_GR_CTXSW_ZCULL_BIND_PARAMS>());
    }

    /// One record per guest context owner; a repeated BIND is the same request, another VA
    /// or an unbind and a bind are new ones.
    #[test]
    fn the_ledger_keeps_the_last_bind_and_numbers_the_requests() {
        let mut l = Ledger::default();
        let g = (0xc1, 0x30);
        let (r1, new) = l.record(Some(g), &bind(0xc1, 0x40, VA, 2)).unwrap();
        assert!(new);
        // The same buffer through the TSG's other channel: the same request.
        let (r2, new) = l.record(Some(g), &bind(0xc1, 0x41, VA, 2)).unwrap();
        assert!(!new);
        assert_eq!((r2.seq, r2.bind.h_channel), (r1.seq, 0x41));
        let (r3, new) = l.record(Some(g), &bind(0xc1, 0x41, 0x1e6000, 2)).unwrap();
        assert!(new && r3.seq != r1.seq);
        let (r4, new) = l.record(Some(g), &bind(0xc1, 0x41, 0, 1)).unwrap();
        assert!(new && r4.bind.separate().is_none());
        let (r5, new) = l.record(Some(g), &bind(0xc1, 0x41, 0x1e6000, 2)).unwrap();
        assert!(new && r5.seq != r3.seq, "unbind then bind is a new request");
        assert!(l.record(None, &bind(0xc1, 0x99, VA, 2)).is_none());
        assert_eq!(l.get(g), Some(r5));
        let s = l.summary().unwrap();
        assert!(s.contains("5 SEPARATE_BUFFER, 1 NO_CTXSW, 0 GLOBAL (1 unresolved); 1 guest record(s)"), "{s}");
        l.retain(|k| *k != g);
        assert!(l.is_empty());
        assert!(Ledger::default().summary().is_none());
    }

    #[test]
    fn a_mapped_range_is_bound_with_the_guests_va_and_confirmed() {
        let host = Fake::default();
        let mut l = Leases::default();
        let n = l.request(&host, Op::Want(req(VA)), &all);
        assert_eq!(l.get(TSG).unwrap().state, State::Bound);
        assert_eq!(host.binds.borrow().as_slice(), &[(CH, VA, MODE_SEPARATE_BUFFER)]);
        assert!(n[0].contains("SEPARATE_BUFFER bound on the guest's buffer (121 leaves, first Fb(0x1000)) in "), "{n:?}");
        assert!(n[0].ends_with("us, host GET zcull 0x2 [host]"), "{n:?}");
        assert!(n[0].contains("[0xbf000, 0x137600)"), "{n:?}");
        // The guest repeats its BIND: nothing more reaches the host.
        assert!(l.request(&host, Op::Want(req(VA)), &all).is_empty());
        assert_eq!(host.binds.borrow().len(), 1);
        assert_eq!(l.stats.bound.load(Ordering::Relaxed), 1);
    }

    /// The whole save extent must be mirrored: a mapped prefix is not enough. The lease
    /// waits (lazy plans, a bind before the map) and is bound by the plan that completes it.
    #[test]
    fn an_unmapped_range_waits_and_is_bound_once_it_is_mapped() {
        let host = Fake::default();
        let mut l = Leases::default();
        let asked = RefCell::new(Vec::new());
        let prefix = |lo: u64, hi: u64| {
            asked.borrow_mut().push((lo, hi));
            Err(VA + 0x10000)
        };
        let n = l.request(&host, Op::Want(req(VA)), &prefix);
        assert_eq!(l.get(TSG).unwrap().state, State::Waiting);
        assert!(host.binds.borrow().is_empty(), "no host call for a partly mapped buffer");
        assert_eq!(asked.borrow().as_slice(), &[(VA, VA + SIZE)], "the host's size, not a page");
        assert!(n[0].contains("not bound yet: the shadow does not mirror 0xcf000"), "{n:?}");
        // Still not mapped: one line per request.
        assert!(l.settle(&host, &prefix).is_empty());
        assert!(l.waiting());
        let n = l.settle(&host, &all);
        assert_eq!(l.get(TSG).unwrap().state, State::Bound);
        assert!(n[0].contains("SEPARATE_BUFFER bound"), "{n:?}");
        assert!(!l.waiting());
        assert_eq!(l.stats.waited.load(Ordering::Relaxed), 1);
    }

    /// The take-back precedes the unmap, and the lease is not bound again: its buffer then
    /// holds an image older than the context.
    #[test]
    fn a_binding_is_taken_back_before_an_unmap_in_its_range_and_stays_so() {
        let host = Fake::default();
        let mut l = Leases::default();
        l.request(&host, Op::Want(req(VA)), &all);
        // Outside the range, on both sides: nothing.
        assert!(l.before_unmap(&host, 0x1000, VA).is_empty());
        assert!(l.before_unmap(&host, VA + SIZE, VA + SIZE + 0x1000).is_empty());
        // The buffer's last page (the save ends at 0x137600).
        let n = l.before_unmap(&host, 0x137000, 0x138000);
        assert_eq!(host.binds.borrow().last(), Some(&(CH, 0, MODE_NO_CTXSW)));
        assert_eq!(host.modes.borrow()[&CH], (MODE_NO_CTXSW, 0));
        assert_eq!(l.get(TSG).unwrap().state, State::TakenBack);
        assert!(n[0].contains("taken back to NO_CTXSW before the shadow unmaps [0x137000, 0x138000); not bound again for this request, in "), "{n:?}");
        // Mapped again, the guest repeats its BIND: still NO_CTXSW.
        assert!(l.settle(&host, &all).is_empty());
        assert!(l.request(&host, Op::Want(req(VA)), &all).is_empty());
        assert!(l.before_unmap(&host, VA, VA + 0x1000).is_empty(), "taken back once");
        assert_eq!(host.binds.borrow().len(), 2);
        assert_eq!(l.stats.taken_back_unmap.load(Ordering::Relaxed), 1);
        // A new buffer is a new request.
        l.request(&host, Op::Want(req(0x1e6000)), &all);
        assert_eq!(l.get(TSG).unwrap().state, State::Bound);
        assert_eq!(host.binds.borrow().last(), Some(&(CH, 0x1e6000, MODE_SEPARATE_BUFFER)));
    }

    #[test]
    fn a_rebind_takes_the_old_range_back_first() {
        let host = Fake::default();
        let mut l = Leases::default();
        l.request(&host, Op::Want(req(VA)), &all);
        let n = l.request(&host, Op::Want(req(0x1e6000)), &all);
        assert_eq!(
            host.binds.borrow().as_slice(),
            &[(CH, VA, 2), (CH, 0, MODE_NO_CTXSW), (CH, 0x1e6000, 2)]
        );
        assert!(n[0].contains("taken back to NO_CTXSW for the guest's new buffer"), "{n:?}");
        assert_eq!(l.get(TSG).unwrap().req.va, 0x1e6000);
        // A new buffer that is not mapped yet: the old one is not kept bound meanwhile.
        let n = l.request(&host, Op::Want(req(0x40_0000)), &|_, _| Err(0x40_0000));
        assert_eq!(host.binds.borrow().last(), Some(&(CH, 0, MODE_NO_CTXSW)));
        assert_eq!(l.get(TSG).unwrap().state, State::Waiting);
        assert_eq!(n.len(), 2, "{n:?}");
        assert_eq!(l.stats.taken_back_rebind.load(Ordering::Relaxed), 2);
    }

    /// The guest's unbind (mode 0 or 1), and the free of the TSG's last host channel.
    #[test]
    fn a_drop_takes_the_binding_back_and_forgets_the_lease() {
        let host = Fake::default();
        let mut l = Leases::default();
        l.request(&host, Op::Want(req(VA)), &all);
        let n = l.request(&host, Op::Drop { tsg: TSG, why: "at the guest's unbind" }, &all);
        assert!(l.is_empty());
        assert_eq!(host.binds.borrow().last(), Some(&(CH, 0, MODE_NO_CTXSW)));
        assert!(n[0].contains("taken back to NO_CTXSW at the guest's unbind, in "), "{n:?}");
        // Nothing bound: nothing sent (a waiting lease, an unknown TSG).
        l.request(&host, Op::Want(req(VA)), &|_, _| Err(VA));
        assert!(l.request(&host, Op::Drop { tsg: TSG, why: "x" }, &all).is_empty());
        assert!(l.request(&host, Op::Drop { tsg: 0x99, why: "x" }, &all).is_empty());
        assert_eq!(host.binds.borrow().len(), 2);
        // Unbind then bind of the same buffer is a new request, bound again.
        l.request(&host, Op::Want(req(VA)), &all);
        assert_eq!(l.get(TSG).unwrap().state, State::Bound);
    }

    /// Several channels in one TSG: one lease; before the channel it names is freed, the
    /// lease moves to another member without a host call (the context is the TSG's).
    #[test]
    fn the_lease_of_a_tsg_moves_to_another_member_without_a_host_call() {
        let host = Fake::default();
        let mut l = Leases::default();
        l.request(&host, Op::Want(req(VA)), &all);
        let other = Request { channel: 0x8000_0021, chid: 45, ..req(VA) };
        assert!(l.request(&host, Op::Want(other), &all).is_empty());
        assert_eq!(host.binds.borrow().len(), 1);
        assert_eq!(l.get(TSG).unwrap().state, State::Bound);
        // The take-back names the live member.
        l.before_unmap(&host, VA, VA + 0x1000);
        assert_eq!(host.binds.borrow().last(), Some(&(0x8000_0021, 0, MODE_NO_CTXSW)));
        // Another TSG on the same VA space has its own lease.
        let t2 = Request { tsg: 0x8000_0030, channel: 0x8000_0031, chid: 50, ..req(0x40_0000) };
        l.request(&host, Op::Want(t2), &all);
        assert_eq!(l.get(0x8000_0030).unwrap().state, State::Bound);
        assert!(l.before_unmap(&host, 0x40_0000, 0x40_1000)[0].contains("host TSG 0x80000030"));
    }

    /// A refused host BIND: NO_CTXSW as before, one WARN, no retry for that request.
    #[test]
    fn a_refused_bind_falls_back_to_no_ctxsw_and_is_not_retried() {
        let host = Fake { refuse: Some(0x56), ..Fake::default() };
        let mut l = Leases::default();
        let n = l.request(&host, Op::Want(req(VA)), &all);
        assert_eq!(l.get(TSG).unwrap().state, State::Refused(0x56));
        assert!(n[0].starts_with("WARN zcull:") && n[0].contains("REFUSED by the host (BIND 0x56); NO_CTXSW kept, as before"), "{n:?}");
        assert_eq!(n.len(), 1, "nothing to take back");
        assert!(l.settle(&host, &all).is_empty());
        assert!(l.request(&host, Op::Want(req(VA)), &all).is_empty());
        assert!(l.before_unmap(&host, VA, VA + 0x1000).is_empty());
        assert_eq!(host.binds.borrow().len(), 1);
        assert_eq!(l.stats.refused.load(Ordering::Relaxed), 1);
        // The guest's next buffer is tried again.
        l.request(&host, Op::Want(req(0x1e6000)), &all);
        assert_eq!(host.binds.borrow().len(), 2);
    }

    /// A BIND answered NV_OK that the GET does not show is not taken as bound, and no
    /// buffer is left with the context.
    #[test]
    fn an_unconfirmed_bind_is_taken_back() {
        let host = Fake { get: Some((NV_OK, MODE_NO_CTXSW)), ..Fake::default() };
        let mut l = Leases::default();
        let n = l.request(&host, Op::Want(req(VA)), &all);
        assert_eq!(l.get(TSG).unwrap().state, State::Refused(NV_OK));
        assert_eq!(host.binds.borrow().as_slice(), &[(CH, VA, 2), (CH, 0, MODE_NO_CTXSW)]);
        assert!(n[0].contains("GET 0x0 zcull 0x1"), "{n:?}");
        let host = Fake { get: Some((0x1f, 0)), ..Fake::default() };
        let mut l = Leases::default();
        l.request(&host, Op::Want(req(VA)), &all);
        assert_eq!(l.get(TSG).unwrap().state, State::Refused(0x1f));
        assert_eq!(host.binds.borrow().last(), Some(&(CH, 0, MODE_NO_CTXSW)));
    }

    #[test]
    fn a_refused_take_back_is_an_error_line_and_counted() {
        let host = Fake { refuse_take_back: Some(0x28), ..Fake::default() };
        let mut l = Leases::default();
        l.request(&host, Op::Want(req(VA)), &all);
        let n = l.before_unmap(&host, VA, VA + 0x1000);
        assert!(n[0].starts_with("ERROR zcull:") && n[0].contains("REFUSED 0x28; the host context may still save"), "{n:?}");
        assert_eq!(l.get(TSG).unwrap().state, State::TakenBack, "never taken as bound again");
        assert_eq!(l.stats.take_back_failed.load(Ordering::Relaxed), 1);
        // Before its channel's free (a channel stopped after an RC): a warning, the free
        // ends the context.
        l.request(&host, Op::Want(req(0x1e6000)), &all);
        let n = l.request(&host, Op::Drop { tsg: TSG, why: "before the TSG's last host channel is freed" }, &all);
        assert!(n[0].starts_with("WARN zcull:") && n[0].ends_with("REFUSED 0x28 [host]"), "{n:?}");
        assert!(l.is_empty());
    }

    #[test]
    fn an_unaligned_or_sizeless_request_is_refused_locally() {
        let host = Fake::default();
        let mut l = Leases::default();
        let n = l.request(&host, Op::Want(req(VA + 0x100)), &all);
        assert_eq!(l.get(TSG).unwrap().state, State::Refused(NV_ERR_INVALID_ARGUMENT));
        assert!(n[0].contains("does not fit the host's save area (size 0x78600, alignment 0x1000)"), "{n:?}");
        let n = l.request(&host, Op::Want(Request { size: 0, ..req(0x1e6000) }), &all);
        assert!(n[0].contains("not applied"), "{n:?}");
        assert!(host.binds.borrow().is_empty());
        let s = l.stats.summary();
        assert!(s.contains("0 bound SEPARATE_BUFFER") && s.contains("2 REFUSED"), "{s}");
    }

    // ---- The mirror's bookkeeping (mirror.rs `zcull_sync`, `zcull_before_free`) over the
    // pure steps, against the fake host: one guest GR context and its host contexts. ----

    const GUEST: (u32, u32) = (0xc1d0_00c4, 0xff0e_0000);
    const ROOT: u64 = 0x1_0000;
    const PROPS: Option<(u64, u64)> = Some((SIZE, 0x1000));

    struct World {
        ledger: Ledger,
        /// The current host TSG and its live host channels.
        tsg: u32,
        members: Vec<Member>,
        lease: Option<Sent>,
        applied: Option<u64>,
        leases: Leases,
        host: Fake,
        /// Whether the shadow mirrors the guest's buffers.
        mapped: std::cell::Cell<bool>,
        props: Option<(u64, u64)>,
        /// Host channels freed, with the host BINDs seen before each free.
        freed: Vec<(u32, usize)>,
    }

    impl World {
        fn new() -> Self {
            World {
                ledger: Ledger::default(),
                tsg: TSG,
                members: Vec::new(),
                lease: None,
                applied: None,
                leases: Leases::default(),
                host: Fake::default(),
                mapped: std::cell::Cell::new(true),
                props: PROPS,
                freed: Vec::new(),
            }
        }

        fn run(&mut self, op: Op) {
            let mapped = self.mapped.get();
            self.leases.request(&self.host, op, &|lo, _| if mapped { Ok(String::new()) } else { Err(lo) });
        }

        /// mirror.rs `zcull_sync`.
        fn sync(&mut self) -> Step {
            let step = sync_step(self.tsg, self.ledger.get(GUEST), &self.members, self.lease, self.applied, self.props);
            match step {
                Step::Want(req, seq) => {
                    self.run(Op::Want(req));
                    self.applied = Some(seq);
                    self.lease = Some(Sent { seq, req, root: ROOT });
                }
                Step::Drop(why) => {
                    self.lease = None;
                    self.run(Op::Drop { tsg: self.tsg, why });
                }
                Step::Keep | Step::Stale(_) | Step::NoSize => {}
            }
            step
        }

        /// The guest's control (ctrl.rs): recorded, then synced when a host TSG stands.
        fn guest_bind(&mut self, h_channel: u32, va: u64, mode: u32) -> Step {
            self.ledger.record(Some(GUEST), &bind(GUEST.0, h_channel, va, mode));
            self.sync()
        }

        /// A build commit of guest channel `h_channel` (mirror.rs `schedule_build`).
        fn build(&mut self, chid: u32, h_channel: u32, host: u32) -> Step {
            self.members.push(Member { chid, h_channel, host });
            self.sync()
        }

        /// mirror.rs `free_channel`: `zcull_before_free`, then the host free.
        fn free(&mut self, host: u32) -> Option<FreeStep> {
            let others: Vec<Member> = self.members.iter().copied().filter(|m| m.host != host).collect();
            let step = self.lease.map(|l| free_step(&l, host, &others));
            match step {
                Some(FreeStep::Move(req)) => {
                    self.run(Op::Want(req));
                    self.lease = self.lease.map(|l| Sent { req, ..l });
                }
                Some(FreeStep::Drop) => {
                    self.lease = None;
                    self.run(Op::Drop { tsg: self.tsg, why: "before the TSG's last host channel is freed" });
                }
                Some(FreeStep::Keep) | None => {}
            }
            self.members = others;
            self.freed.push((host, self.host.binds.borrow().len()));
            step
        }

        fn state(&self) -> Option<State> {
            self.leases.get(self.tsg).map(|l| l.state)
        }

        fn binds(&self) -> Vec<(u32, u64, u32)> {
            self.host.binds.borrow().clone()
        }
    }

    /// Deferred context creation: the guest binds before its host context exists (the
    /// first doorbell or the Windows KMD's initialization builds it). The record waits; the
    /// build's commit applies it.
    #[test]
    fn a_bind_before_the_host_context_exists_is_applied_at_its_build() {
        let mut w = World::new();
        assert_eq!(w.guest_bind(0xff04_0029, VA, 2), Step::Keep);
        assert!(w.binds().is_empty() && w.leases.is_empty());
        let step = w.build(44, 0xff04_0029, CH);
        assert!(matches!(step, Step::Want(r, 1) if r == req(VA)), "{step:?}");
        assert_eq!(w.binds(), vec![(CH, VA, MODE_SEPARATE_BUFFER)]);
        assert_eq!(w.state(), Some(State::Bound));
        // A context built before the bind: the guest's control applies it at once.
        let mut w = World::new();
        assert_eq!(w.build(44, 0xff04_0029, CH), Step::Keep);
        assert!(matches!(w.guest_bind(0xff04_0029, VA, 2), Step::Want(..)));
        assert_eq!(w.state(), Some(State::Bound));
        // The guest's buffer is mapped later (lazy plans): bound by that plan.
        let mut w = World::new();
        w.mapped.set(false);
        w.build(44, 0xff04_0029, CH);
        w.guest_bind(0xff04_0029, VA, 2);
        assert_eq!((w.state(), w.binds().len()), (Some(State::Waiting), 0));
        w.leases.settle(&w.host, &all);
        assert_eq!(w.state(), Some(State::Bound));
    }

    /// A ring migration (`FIFO_UPDATE_CHANNEL_INFO`) moves a channel's GPFIFO and USERD; the
    /// host channel and its GR context stay, and so does the lease: nothing reaches the host.
    #[test]
    fn a_ring_migration_keeps_the_lease() {
        let mut w = World::new();
        w.build(44, 0xff04_0029, CH);
        w.guest_bind(0xff04_0029, VA, 2);
        let before = w.binds();
        // The same host channel after the migration; the guest repeats its BIND too.
        assert_eq!(w.sync(), Step::Keep);
        assert_eq!(w.guest_bind(0xff04_0029, VA, 2), Step::Keep);
        assert_eq!(w.binds(), before);
        assert_eq!(w.state(), Some(State::Bound));
    }

    /// Several channels in one TSG share the GR context: one lease, through the channel the
    /// guest named; it moves before that channel's free and is taken back before the last.
    #[test]
    fn the_channels_of_a_tsg_share_one_lease_until_the_last_host_channel_goes() {
        let mut w = World::new();
        w.build(44, 0xff04_0029, CH);
        w.build(45, 0xff04_002a, CH + 1);
        // The guest names the second channel.
        assert!(matches!(w.guest_bind(0xff04_002a, VA, 2), Step::Want(r, _) if r.channel == CH + 1 && r.chid == 45));
        // The same buffer through the first channel: the same request, the lease stands.
        assert_eq!(w.guest_bind(0xff04_0029, VA, 2), Step::Keep);
        // A third channel joins: nothing changes.
        assert_eq!(w.build(46, 0xff04_002b, CH + 2), Step::Keep);
        assert_eq!(w.binds(), vec![(CH + 1, VA, 2)]);
        // A member that the lease does not name goes: nothing.
        assert_eq!(w.free(CH + 2), Some(FreeStep::Keep));
        // The named channel goes: the lease moves, without a host call.
        assert!(matches!(w.free(CH + 1), Some(FreeStep::Move(r)) if r.channel == CH && r.chid == 44));
        assert_eq!(w.binds().len(), 1);
        assert_eq!((w.state(), w.leases.get(TSG).unwrap().req.channel), (Some(State::Bound), CH));
        // The last host channel: taken back through it, before its free.
        assert_eq!(w.free(CH), Some(FreeStep::Drop));
        assert_eq!(w.binds().last(), Some(&(CH, 0, MODE_NO_CTXSW)));
        assert_eq!(w.freed.last(), Some(&(CH, 2)), "both BINDs precede the free");
        assert!(w.leases.is_empty() && w.lease.is_none());
    }

    /// The guest binds another buffer, unbinds (mode 1, as both drivers do before they free
    /// the channel; mode 0 the same), and binds again.
    #[test]
    fn a_guest_rebind_and_unbind_reach_the_host_context() {
        let mut w = World::new();
        w.build(44, 0xff04_0029, CH);
        w.guest_bind(0xff04_0029, VA, 2);
        assert!(matches!(w.guest_bind(0xff04_0029, 0x1e6000, 2), Step::Want(r, 2) if r.va == 0x1e6000));
        assert_eq!(w.guest_bind(0xff04_0029, 0, MODE_NO_CTXSW), Step::Drop("at the guest's unbind"));
        assert_eq!(
            w.binds(),
            vec![(CH, VA, 2), (CH, 0, 1), (CH, 0x1e6000, 2), (CH, 0, 1)]
        );
        assert!(w.leases.is_empty());
        // A second unbind, and GLOBAL: nothing is sent (GLOBAL never reaches the host).
        assert_eq!(w.guest_bind(0xff04_0029, 0, MODE_NO_CTXSW), Step::Keep);
        assert_eq!(w.guest_bind(0xff04_0029, 0, MODE_GLOBAL), Step::Keep);
        assert_eq!(w.binds().len(), 4);
        // Unbind then bind of the same buffer is a new request: bound again.
        assert!(matches!(w.guest_bind(0xff04_0029, 0x1e6000, 2), Step::Want(..)));
        assert_eq!(w.state(), Some(State::Bound));
        assert!(w.binds().iter().all(|b| b.2 != MODE_GLOBAL));
        // GLOBAL while bound is an unbind.
        assert!(matches!(w.guest_bind(0xff04_0029, 0, MODE_GLOBAL), Step::Drop(_)));
        assert_eq!(w.binds().last(), Some(&(CH, 0, MODE_NO_CTXSW)));
    }

    /// Teardown without a guest unbind, and a host context built anew for the same guest
    /// context (a deferred eviction, a TSG whose last host channel went): the binding is
    /// taken back before the free, and the new context is not bound to the old request,
    /// whose buffer holds the old context's image. A changed BIND is applied.
    #[test]
    fn a_rebuilt_host_context_is_not_bound_to_the_old_request() {
        let mut w = World::new();
        w.build(44, 0xff04_0029, CH);
        w.guest_bind(0xff04_0029, VA, 2);
        assert_eq!(w.free(CH), Some(FreeStep::Drop));
        assert_eq!(w.freed, vec![(CH, 2)]);
        assert_eq!(w.host.modes.borrow()[&CH], (MODE_NO_CTXSW, 0));
        // The eviction freed the host TSG; the next build makes a new one.
        w.tsg = TSG + 0x100;
        assert_eq!(w.build(44, 0xff04_0029, CH + 0x100), Step::Stale(1));
        // The guest repeats the same BIND: still the old request.
        assert_eq!(w.guest_bind(0xff04_0029, VA, 2), Step::Stale(1));
        assert_eq!(w.binds().len(), 2);
        assert!(w.leases.is_empty());
        // A new buffer is a new request.
        assert!(matches!(w.guest_bind(0xff04_0029, 0x1e6000, 2), Step::Want(r, 2) if r.tsg == TSG + 0x100));
        assert_eq!(w.binds().last(), Some(&(CH + 0x100, 0x1e6000, MODE_SEPARATE_BUFFER)));
        // The same host TSG keeps its lease's request across a second member's build.
        assert_eq!(w.build(45, 0xff04_002a, CH + 0x101), Step::Keep);
    }

    /// A refused host BIND: the guest was answered NV_OK, the host context stays in
    /// NO_CTXSW as before, and the mirror does not send the request again.
    #[test]
    fn a_refused_host_bind_keeps_todays_behaviour() {
        let mut w = World::new();
        w.host.refuse = Some(0x56);
        w.build(44, 0xff04_0029, CH);
        assert!(matches!(w.guest_bind(0xff04_0029, VA, 2), Step::Want(..)));
        assert_eq!(w.state(), Some(State::Refused(0x56)));
        assert_eq!(w.host.zcull_mode(CH), (NV_OK, MODE_NO_CTXSW));
        assert_eq!(w.guest_bind(0xff04_0029, VA, 2), Step::Keep);
        assert_eq!(w.sync(), Step::Keep);
        assert_eq!(w.binds().len(), 1);
        // Its free has nothing to take back.
        assert_eq!(w.free(CH), Some(FreeStep::Drop));
        assert_eq!(w.binds().len(), 1);
    }

    /// Without the host's save size nothing is bound; an unbound guest context and a TSG
    /// without a host channel need no size.
    #[test]
    fn no_binding_without_the_hosts_save_size() {
        let mut w = World::new();
        w.props = None;
        assert_eq!(w.build(44, 0xff04_0029, CH), Step::Keep);
        assert_eq!(w.guest_bind(0xff04_0029, VA, 2), Step::NoSize);
        assert!(w.binds().is_empty() && w.lease.is_none() && w.applied.is_none());
        // The size arrives (a transient refusal): the same request is applied then.
        w.props = PROPS;
        assert!(matches!(w.sync(), Step::Want(..)));
        assert_eq!(w.state(), Some(State::Bound));
    }
}
