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
/// How soon to look again for a fault the guest does not answer.
const OPEN: Duration = Duration::from_millis(100);

/// Lives as long as the process: a reset of the device keeps it.
pub(super) struct Port {
    machine: Arc<crate::uvmhost::Machine>,
    page: Option<Arc<crate::inv_page::InvPage>>,
    queue: FaultQueue,
}

impl Port {
    pub(super) fn after_reset(self) -> Self {
        Port { queue: FaultQueue::default(), ..self }
    }
}

impl BootModel {
    /// The guest's nvidia-uvm serves the page faults of its channels, which `m` reports.
    pub fn set_uvm(&mut self, m: Arc<crate::uvmhost::Machine>) {
        self.set_uvm_port(Port { machine: m, page: None, queue: FaultQueue::default() });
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
        }
        if let Some(page) = &p.page {
            self.vf.attach_page(page.clone());
        }
        self.uvm = Some(p);
    }

    /// Do what the guest's nvidia-uvm asked for in the pushes that ran since the last call.
    pub(super) fn uvm_answers(&mut self, mem: &GuestMemory) -> Vec<String> {
        if self.ctrl.channels.fault_ops.is_empty() {
            return Vec::new();
        }
        self.uvm_service(mem, false).0
    }

    /// The same, and with `host` the faults the card reports. When to come again without a new
    /// one, if at all.
    pub fn uvm_service(&mut self, mem: &GuestMemory, host: bool) -> (Vec<String>, Option<Duration>) {
        let ops = std::mem::take(&mut self.ctrl.channels.fault_ops);
        let (Some(port), Some(mirror)) = (&mut self.uvm, &mut self.ctrl.mirror) else {
            return (Vec::new(), None);
        };
        let (reg, buffers, vf) = (&self.ctrl.channels, &mut self.ctrl.uvm, &mut self.vf);
        let mut gm = crate::channel::GpuMem { fb: &mut self.fb, sys: mem };
        if std::mem::take(&mut buffers.fault_restart) {
            vf.restart_faults(REPLAYABLE);
            port.queue.restart();
        }
        let (mut notes, mut dead) = (Vec::new(), Vec::new());
        for op in ops {
            let t = mirror.uvm_op(reg, &mut gm, op, port.queue.read(vf, buffers));
            notes.extend(t.notes);
            dead.extend(t.dead);
        }
        if host {
            let t = mirror.uvm_faults(reg, &mut gm);
            port.queue.extend(t.give);
            notes.extend(t.notes);
            dead.extend(t.dead);
            dead.extend(mirror.uvm_overdue());
        }
        let new = port.queue.deliver(vf, buffers, &mut gm) > 0;
        let unread = port.queue.unread(vf, buffers) > 0;
        if new || host && unread {
            self.raise_replayable_fault();
        }
        let mut seen = BTreeSet::new();
        dead.retain(|d| seen.insert(d.chid));
        for d in &dead {
            let engine_type = self.ctrl.channels.channel(d.chid).map_or(0, |c| c.engine_type);
            let text = d.text.clone();
            self.ctrl.dstate.rc.pending.push(crate::rc::RcRequest::Channel { chid: d.chid, engine_type, xid: 31, text });
        }
        notes.extend(self.post_model_rcs(mem));
        // The guest knows first: what its programs compute from here on is worth nothing.
        let mirror = self.ctrl.mirror.as_mut().expect("seen above");
        for d in dead {
            mirror.uvm_kill(d.root);
        }
        let again = if unread { Some(UNREAD) } else { (mirror.uvm_open() > 0).then_some(OPEN) };
        (notes, again)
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
