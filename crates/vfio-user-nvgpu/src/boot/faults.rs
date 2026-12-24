// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The replayable faults between the host's card (mirror/faults.rs) and the guest's fault buffer,
//! its pointer registers and its interrupt (uvm.rs), with `LEA_UVM=1`.

use std::time::Duration;

use super::*;
use crate::uvm::{FaultQueue, REPLAYABLE};

/// How soon to look again whether the guest read what is in its buffer. It writes GET without a
/// trap where the pointers are in the invalidate page, and may have cleared the interrupt of a
/// fault it has not seen.
const UNREAD: Duration = Duration::from_micros(200);
/// How soon to look again whether the host RM has ended a channel, and to cancel again.
const ENDING: Duration = Duration::from_millis(1);
/// How soon to look again for a fault the guest does not answer.
const OPEN: Duration = Duration::from_millis(100);

/// So long after a fault the next one is looked for with every ring: it comes while the pushes
/// that repair the last one still run, and the thread the host wakes for it would wait for them.
const BUSY: Duration = Duration::from_millis(1);

/// Fault operations done before others get the device.
const ROUNDS: usize = 64;

/// Lives as long as the process: a reset of the device keeps it.
pub(super) struct Port {
    machine: Arc<crate::uvmhost::Machine>,
    page: Option<Arc<crate::inv_page::InvPage>>,
    queue: FaultQueue,
    /// When the host last had faults for the guest.
    last: Option<std::time::Instant>,
}

impl Port {
    pub(super) fn after_reset(self) -> Self {
        Port { queue: FaultQueue::default(), ..self }
    }

    fn busy(&self) -> bool {
        self.last.is_some_and(|t| t.elapsed() < BUSY)
    }
}

/// What the host has reported since the last look goes to the guest.
fn take_faults(
    port: &mut Port,
    mirror: &mut crate::mirror::Mirror,
    reg: &crate::channel::Registry,
    gm: &mut crate::channel::GpuMem,
    notes: &mut Vec<String>,
    dead: &mut Vec<crate::mirror::faults::Dead>,
) {
    let t = mirror.uvm_faults(reg, gm);
    if !t.give.is_empty() {
        port.last = Some(std::time::Instant::now());
    }
    port.queue.extend(t.give);
    notes.extend(t.notes);
    dead.extend(t.dead);
}

impl BootModel {
    /// The guest's nvidia-uvm serves the page faults of its channels, which `m` reports.
    pub fn set_uvm(&mut self, m: Arc<crate::uvmhost::Machine>) {
        self.set_uvm_port(Port { machine: m, page: None, queue: FaultQueue::default(), last: None });
    }

    /// The guest has the fault buffers' pointers in `page`.
    pub fn attach_fault_page(&mut self, page: Arc<crate::inv_page::InvPage>) {
        if let Some(p) = &mut self.uvm {
            p.page = Some(page.clone());
            self.vf.attach_page(page);
        }
    }

    pub(super) fn set_uvm_port(&mut self, p: Port) {
        if let Some(m) = &mut self.ctrl.mirror {
            m.set_uvm(p.machine.clone());
            self.ctrl.channels.fault_stops = m.has_uvm();
        }
        if let Some(page) = &p.page {
            self.vf.attach_page(page.clone());
        }
        self.uvm = Some(p);
    }

    /// After a request of the guest and before its answer. nvidia-uvm registers the fault buffer
    /// anew with every first CUDA program and reads the pointers right after: they start at 0.
    pub(super) fn restart_faults(&mut self) {
        if let Some(port) = self.uvm.as_mut().filter(|_| std::mem::take(&mut self.ctrl.uvm.fault_restart)) {
            self.vf.restart_faults(REPLAYABLE);
            port.queue.restart();
        }
    }

    /// Do what the guest's nvidia-uvm asked for in the pushes that ran since the last call.
    pub(super) fn uvm_answers(&mut self, mem: &GuestMemory) -> Vec<String> {
        if self.ctrl.channels.fault_ops.is_empty() && !self.uvm.as_ref().is_some_and(Port::busy) {
            return Vec::new();
        }
        self.uvm_service(mem, false).0
    }

    /// The same, and the faults the card reports, with `host` for the thread that waits for
    /// them. When to come again without a new one, if at all.
    pub fn uvm_service(&mut self, mem: &GuestMemory, host: bool) -> (Vec<String>, Option<Duration>) {
        let (mut notes, mut dead) = (Vec::new(), Vec::new());
        // A push stops at each operation, and goes on when it is done: the next one may follow.
        for _ in 0..ROUNDS {
            let ops = std::mem::take(&mut self.ctrl.channels.fault_ops);
            let (Some(port), Some(mirror)) = (&mut self.uvm, &mut self.ctrl.mirror) else { break };
            let (reg, buffers, vf) = (&self.ctrl.channels, &mut self.ctrl.uvm, &mut self.vf);
            let mut gm = crate::channel::GpuMem { fb: &mut self.fb, sys: mem };
            let replayed = ops.contains(&crate::uvm::FaultOp::Replay);
            for op in ops {
                let t = mirror.uvm_op(reg, &mut gm, op, port.queue.read(vf, buffers));
                port.queue.extend(t.give);
                notes.extend(t.notes);
                dead.extend(t.dead);
            }
            if replayed {
                // nvidia-uvm looks into its buffer once more when the replay is done, without an
                // interrupt.
                take_faults(port, mirror, reg, &mut gm, &mut notes, &mut dead);
            }
            if port.queue.deliver(vf, buffers, &mut gm) > 0 {
                self.raise_replayable_fault();
            }
            let mut gm = crate::channel::GpuMem { fb: &mut self.fb, sys: mem };
            notes.extend(self.ctrl.continue_after_faults(&mut gm));
            if self.ctrl.channels.fault_ops.is_empty() {
                break;
            }
        }
        let (Some(port), Some(mirror)) = (&mut self.uvm, &mut self.ctrl.mirror) else {
            return (Vec::new(), None);
        };
        let (reg, buffers, vf) = (&self.ctrl.channels, &self.ctrl.uvm, &mut self.vf);
        let mut gm = crate::channel::GpuMem { fb: &mut self.fb, sys: mem };
        if !reg.fault_ops.is_empty() {
            port.machine.wake();
        }
        if host || port.busy() {
            take_faults(port, mirror, reg, &mut gm, &mut notes, &mut dead);
        }
        if host {
            dead.extend(mirror.uvm_overdue());
            dead.extend(mirror.uvm_pursue());
        }
        let new = port.queue.deliver(vf, buffers, &mut gm) > 0;
        let unread = port.queue.unread(vf, buffers) > 0;
        if new || host && unread {
            self.raise_replayable_fault();
        }
        let mut seen = BTreeSet::new();
        dead.retain(|d| seen.insert(d.chid));
        for d in dead.iter().filter(|d| d.cancel.is_none()) {
            let engine_type = self.ctrl.channels.channel(d.chid).map_or(0, |c| c.engine_type);
            let text = d.text.clone();
            self.ctrl.dstate.rc.pending.push(crate::rc::RcRequest::Channel { chid: d.chid, engine_type, xid: 31, text });
        }
        notes.extend(self.post_model_rcs(mem));
        // The guest knows first: what its programs compute from here on is worth nothing.
        let mirror = self.ctrl.mirror.as_mut().expect("seen above");
        for d in dead {
            let line = format!("{}{} [guest channel]", d.text, if d.cancel.is_some() { "; cancelled on the card" } else { "" });
            crate::guest_log!("{line}");
            notes.push(line);
            mirror.uvm_kill(&d);
        }
        let (ending, open) = (mirror.uvm_ending(), mirror.uvm_open() > 0);
        if ending && host {
            // What the host RM wrote to the channels' error notifiers goes to the guest.
            notes.extend(self.scan_channel_errors(mem, true));
        }
        let again = match (unread, ending) {
            (true, _) => Some(UNREAD),
            (_, true) => Some(ENDING),
            _ => open.then_some(OPEN),
        };
        (notes, again)
    }

    /// For the live state dump.
    pub(super) fn uvm_state(&self) -> Vec<String> {
        let (Some(p), Some(m)) = (&self.uvm, &self.ctrl.mirror) else { return Vec::new() };
        let mut out = m.uvm_state();
        out.push(format!(
            "uvm guest buffer: GET, PUT {:?}, {} unread, {} read in all, more waiting: {}",
            self.vf.fault_pointers(REPLAYABLE),
            p.queue.unread(&self.vf, &self.ctrl.uvm),
            p.queue.read(&self.vf, &self.ctrl.uvm),
            !p.queue.is_empty()
        ));
        out
    }

    /// The guest wrote GET: the card raises the interrupt again while faults are left.
    pub(super) fn fault_get_written(&mut self) {
        let Some(port) = &self.uvm else { return };
        if port.queue.unread(&self.vf, &self.ctrl.uvm) > 0 {
            self.raise_replayable_fault();
        }
    }

    fn raise_replayable_fault(&self) {
        let mc = v::lookup(v::MC_ENGINE_IDX, "REPLAYABLE_FAULT");
        let entries = &self.chip.data().interrupts.entries;
        let vector = entries.iter().find(|e| Some(u32::from(e.mc_idx)) == mc).map(|e| e.vector_stall);
        if let (Some(vector), Some((_, intr))) = (vector, &self.exec) {
            intr.raise(vector);
        }
    }
}
