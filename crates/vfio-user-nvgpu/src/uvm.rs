// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The RM controls `nvidia-uvm` causes while it registers a GPU (experiment E5a,
//! llm/design/vfio/uvm.md; the call list is llm/design/vfio/cuda-path.md §1.2). Each
//! answer carries its provenance label (decision D9). The channel, TSG and VAS
//! allocations themselves are recorded in [`crate::channel::Registry`].

use std::collections::VecDeque;

use crate::channel::{GpuMem, Registry};
use crate::chip::{ChipData, Registers};
use crate::ctrl::{Answer, HostRm};
use crate::fb::Target;
use crate::ver::common::{self as v, NV20_SUBDEVICE_0, NV_ERR_NOT_SUPPORTED, NV_OK};
pub use crate::ver::common::{
    CMD_CE_GET_ALL_CAPS, CMD_CE_GET_ALL_PHYSICAL_CAPS, CMD_CE_GET_CAPS_V2, CMD_CE_GET_CE_PCE_MASK,
    CMD_CE_GET_PHYSICAL_CAPS, CMD_CE_IS_DECOMP_LCE_ENABLED, CMD_CHANNEL_BIND,
    CMD_CHANNEL_GPFIFO_SCHEDULE,
    CMD_DMA_SET_PAGE_DIRECTORY, CMD_DMA_UNSET_PAGE_DIRECTORY,
    CMD_INTERNAL_GMMU_REGISTER_CLIENT_SHADOW_FAULT_BUFFER, CMD_INTERNAL_GMMU_REGISTER_FAULT_BUFFER,
    CMD_INTERNAL_GMMU_UNREGISTER_CLIENT_SHADOW_FAULT_BUFFER,
    CMD_INTERNAL_GMMU_UNREGISTER_FAULT_BUFFER, CMD_INTERNAL_UVM_REGISTER_ACCESS_CNTR_BUFFER,
    CMD_INTERNAL_UVM_UNREGISTER_ACCESS_CNTR_BUFFER, CMD_TSG_GPFIFO_SCHEDULE,
    CMD_TSG_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS, CMD_VASPACE_COPY_SERVER_RESERVED_PDES,
};

/// The fault-buffer and access-counter pointer registers UVM reads and writes
/// directly (the chip's `registers`; on TU106 BAR0 0xB80000 + `tu102/dev_vm.h:74-113`,
/// `:207-222`), and the usermode timer. PUT moves with the faults the device reports
/// ([`deliver`]); GET keeps its PTR field and the write-1-to-clear status bits
/// (GETPTR_CORRUPTED 30, OVERFLOW 31) read as 0.
pub struct VfRegs {
    r: Registers,
    /// The entry count `ACCESS_COUNTER_NOTIFY_BUFFER_SIZE` reports: the same entries
    /// as the fault buffers of the GMMU static info (ctrl.rs, row 19); 0 makes
    /// `nvUvmInterfaceInitAccessCntrInfo` fail registration (`uvm_tu102.c:264-274`).
    access_counter_entries: u32,
    fault_get: [u32; 2],
    fault_put: [u32; 2],
    access_counter_get: u32,
    /// The page the guest reads and writes the pointers in without a trap (inv_page.rs).
    page: Option<std::sync::Arc<crate::inv_page::InvPage>>,
}

/// The usermode `TIME_0` (`hi` false: NSEC 31:5) or `TIME_1` (`hi` true: NSEC 28:0) at `now`
/// ns of the device clock (also answered without the device lock, fastread.rs).
pub fn usermode_time_word(now_ns: u64, hi: bool) -> u32 {
    if hi {
        (now_ns >> 32) as u32 & 0x1FFF_FFFF
    } else {
        now_ns as u32 & !0x1F
    }
}

impl VfRegs {
    pub fn new(chip: &ChipData) -> Self {
        VfRegs {
            r: chip.registers,
            access_counter_entries: chip.gmmu.fault_buffer_entries,
            fault_get: [0; 2],
            fault_put: [0; 2],
            access_counter_get: 0,
            page: None,
        }
    }

    /// The pointers are in `page` from here on.
    pub fn attach_page(&mut self, page: std::sync::Arc<crate::inv_page::InvPage>) {
        self.page = Some(page);
    }

    /// `(GET, PUT)` of fault buffer `i` ([`REPLAYABLE`] or [`NON_REPLAYABLE`]).
    pub fn fault_pointers(&self, i: usize) -> (u32, u32) {
        let get = match &self.page {
            Some(p) => p.read32(self.r.fault_buffer_get[i]) & 0xF_FFFF,
            None => self.fault_get[i],
        };
        (get, self.fault_put[i])
    }

    fn set_put(&mut self, i: usize, v: u32) {
        self.fault_put[i] = v;
        if let Some(p) = &self.page {
            p.set_put(i, v);
        }
    }

    /// The guest registered or dropped its buffer: both pointers start again at 0.
    pub fn restart_faults(&mut self, i: usize) {
        self.fault_get[i] = 0;
        self.set_put(i, 0);
        if let Some(p) = &self.page {
            p.write(self.r.fault_buffer_get[i], &[0; 4]);
        }
    }

    pub fn handles(&self, off: u64) -> bool {
        let r = &self.r;
        r.fault_buffer_get.contains(&off)
            || r.fault_buffer_put.contains(&off)
            || [
                r.access_counter_notify_buffer_size,
                r.access_counter_get,
                r.access_counter_put,
                r.access_counter_info,
                r.usermode_time_0,
                r.usermode_time_1,
            ]
            .contains(&off)
    }

    /// `now_ns` is the device clock (the one the channel emulation stamps
    /// semaphores with): TIME_0 NSEC 31:5, TIME_1 NSEC 28:0. Synthesized.
    pub fn read32(&self, off: u64, now_ns: u64) -> u32 {
        let r = &self.r;
        match off {
            o if o == r.access_counter_notify_buffer_size => self.access_counter_entries,
            o if o == r.access_counter_get => self.access_counter_get,
            o if o == r.usermode_time_0 => usermode_time_word(now_ns, false),
            o if o == r.usermode_time_1 => usermode_time_word(now_ns, true),
            o if o == r.fault_buffer_get[0] => self.fault_get[0],
            o if o == r.fault_buffer_get[1] => self.fault_get[1],
            o if o == r.fault_buffer_put[0] => self.fault_put[0],
            o if o == r.fault_buffer_put[1] => self.fault_put[1],
            _ => 0,
        }
    }

    pub fn write32(&mut self, off: u64, v: u32) -> Option<String> {
        let r = self.r;
        match off {
            o if o == r.access_counter_get => self.access_counter_get = v & 0xF_FFFF,
            o if o == r.fault_buffer_get[0] => self.fault_get[0] = v & 0xF_FFFF,
            o if o == r.fault_buffer_get[1] => self.fault_get[1] = v & 0xF_FFFF,
            o => return Some(format!("write {v:#x} to read-only {o:#x} dropped")),
        }
        None
    }
}

/// The fault buffers' index in the pointer registers.
pub const NON_REPLAYABLE: usize = 0;
pub const REPLAYABLE: usize = 1;

/// A page fault for the guest, in its own terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestFault {
    /// The instance block of the guest's channel.
    pub instance: Target,
    pub va: u64,
    pub timestamp: u64,
    /// `UvmFaultType` and `UvmFaultAccessType`, as the module reports them (uvmhost.rs `Fault`).
    pub kind: u8,
    pub access: u8,
    pub gpc: u8,
    pub client: u16,
    pub hub: bool,
    /// The subcontext, for a fault of the graphics engine.
    pub veid: u16,
    /// Another engine's MMU id, where it is not the graphics engine.
    pub engine: Option<u16>,
    pub replayable: bool,
}

/// `NV_PFAULT_MMU_ENG_ID_GRAPHICS` (turing/tu102/dev_fault.h): VEID 0; the others follow.
const MMU_ENG_ID_GRAPHICS: u16 = 64;
/// Bytes of a fault entry (clc369.h).
pub const FAULT_ENTRY: u64 = 32;

impl GuestFault {
    /// The entry as the card writes it (clc369.h).
    pub fn entry(&self) -> [u32; 8] {
        let (aperture, inst) = match self.instance {
            Target::Fb(pa) => (0, pa),
            Target::Sys(pa) => (2, pa),
            _ => (0, 0),
        };
        // dev_fault.h: PDE 0, PTE 2, RO_VIOLATION 6, WO_VIOLATION 7, ATOMIC_VIOLATION 15.
        let kind = [0u32, 2, 15, 6, 7].get(usize::from(self.kind)).copied().unwrap_or(2);
        // VIRT_READ 0, VIRT_WRITE 1, VIRT_ATOMIC_STRONG 2, VIRT_PREFETCH 3, VIRT_ATOMIC_WEAK 4.
        let access = [3u32, 0, 1, 4, 2].get(usize::from(self.access)).copied().unwrap_or(0);
        [
            aperture << 8 | inst as u32 & !0xFFF,
            (inst >> 32) as u32,
            self.va as u32 & !0xFFF,
            (self.va >> 32) as u32,
            self.timestamp as u32,
            (self.timestamp >> 32) as u32,
            u32::from(self.engine.unwrap_or(MMU_ENG_ID_GRAPHICS + self.veid)) & 0x1FF,
            1 << 31
                | 1 << 30
                | u32::from(self.gpc & 0x1F) << 24
                | u32::from(self.hub) << 20
                | access << 16
                | u32::from(self.client & 0x7F) << 8
                | u32::from(self.replayable) << 7
                | kind,
        ]
    }
}

/// Put faults from the front of `faults` into the guest's replayable buffer while there is room;
/// how many went. The caller raises the interrupt.
pub fn deliver(vf: &mut VfRegs, b: &UvmBuffers, mem: &mut GpuMem, faults: &mut VecDeque<GuestFault>) -> usize {
    let n = b.fault_buffer.map_or(0, |(size, _)| (u64::from(size) / FAULT_ENTRY) as u32);
    let (get, mut put) = vf.fault_pointers(REPLAYABLE);
    if n < 2 || get >= n || put >= n {
        return 0;
    }
    let mut done = 0;
    while let Some(f) = faults.front() {
        let next = (put + 1) % n;
        let at = u64::from(put) * FAULT_ENTRY;
        let Some(page) = b.fault_pages.get((at / 4096) as usize).filter(|_| next != get) else { break };
        let to = page + at % 4096;
        let bytes: Vec<u8> = f.entry().iter().flat_map(|w| w.to_le_bytes()).collect();
        // The word with the VALID bit last: the guest may read the entry before it reads PUT.
        mem.write(Target::Sys(to), &bytes[..28]);
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        mem.write(Target::Sys(to + 28), &bytes[28..]);
        faults.pop_front();
        put = next;
        done += 1;
    }
    if done > 0 {
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        vf.set_put(REPLAYABLE, put);
    }
    done
}

/// The faults on their way to the guest: what does not fit its buffer waits here.
#[derive(Default)]
pub struct FaultQueue {
    waiting: VecDeque<GuestFault>,
    /// How many left the queue since the start.
    delivered: u64,
}

impl FaultQueue {
    pub fn extend(&mut self, faults: Vec<GuestFault>) {
        self.waiting.extend(faults);
    }

    /// [`deliver`]; how many went.
    pub fn deliver(&mut self, vf: &mut VfRegs, b: &UvmBuffers, mem: &mut GpuMem) -> usize {
        let n = deliver(vf, b, mem, &mut self.waiting);
        self.delivered += n as u64;
        n
    }

    /// Faults in the buffer that the guest has not read.
    pub fn unread(&self, vf: &VfRegs, b: &UvmBuffers) -> u64 {
        let n = b.fault_buffer.map_or(0, |(size, _)| (u64::from(size) / FAULT_ENTRY) as u32);
        let (get, put) = vf.fault_pointers(REPLAYABLE);
        if get < n && put < n { u64::from((put + n - get) % n) } else { 0 }
    }

    /// How many of all faults the guest has read: the number of the first one it has not.
    pub fn read(&self, vf: &VfRegs, b: &UvmBuffers) -> u64 {
        self.delivered - self.unread(vf, b).min(self.delivered)
    }

    pub fn is_empty(&self) -> bool {
        self.waiting.is_empty()
    }

    /// The buffer is a new one or gone: nobody reads the old faults any more.
    pub fn restart(&mut self) {
        self.delivered += self.waiting.len() as u64;
        self.waiting.clear();
    }
}

/// What a push of the guest's nvidia-uvm asks of the faults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultOp {
    /// `MEM_OP` with `TLB_INVALIDATE_REPLAY` START or START_ACK_ALL: the accesses that wait try
    /// again.
    Replay,
    /// CANCEL_VA_GLOBAL: accesses to this page of the VA space at `pdb` end with an error; with
    /// `writes` only its writes and atomics.
    CancelVa { pdb: Option<Target>, va: u64, writes: bool },
    /// `GP100_UVM_SW` FAULT_CANCEL, or CANCEL_TARGETED or CANCEL_GLOBAL in `MEM_OP`: every waiting
    /// access ends (`None`), or those of the channel with this instance block.
    Cancel(Option<Target>),
}

/// The fault operation of `MEM_OP_A..D`, whose OPERATION is a TLB invalidate (clc46f.h: MEM_OP_C
/// REPLAY 4:2, ACCESS_TYPE 9:7).
pub fn fault_op(a: u32, b: u32, c: u32, d: u32) -> Option<FaultOp> {
    match c >> 2 & 7 {
        1 | 2 => Some(FaultOp::Replay),
        3 | 4 => Some(FaultOp::Cancel(None)),
        5 => Some(FaultOp::CancelVa {
            pdb: crate::pdbwatch::memop_pdb(c, d),
            // TARGET_ADDR_LO 31:12 of A, TARGET_ADDR_HI of B.
            va: u64::from(b) << 32 | u64::from(a & 0xFFFF_F000),
            writes: c >> 7 & 7 == 6, // VIRT_WRITE_AND_ATOMIC; VIRT_ALL is 7
        }),
        _ => None,
    }
}

/// The UVM buffers the guest registered, as it described them (label `guest`).
#[derive(Default, Debug)]
pub struct UvmBuffers {
    /// Replayable fault buffer: size and the first PTE of its page array.
    pub fault_buffer: Option<(u32, u64)>,
    /// The addresses of its pages.
    pub fault_pages: Vec<u64>,
    /// Client shadow fault buffer (non-replayable): queue PA and size.
    pub shadow_fault_buffer: Option<(u64, u32)>,
    /// The guest registered or dropped the buffer: its pointers start again at 0.
    pub fault_restart: bool,
    /// Access counter buffer: size and the first PTE.
    pub access_counter_buffer: Option<(u32, u64)>,
}

/// `NV2080_CTRL_INTERNAL_GMMU_FAULT_BUFFER_MAX_PAGES` (ctrl2080internal.h).
const FAULT_BUFFER_MAX_PAGES: usize = 256;

fn rd32(b: &[u8], off: usize) -> u32 {
    b.get(off..off + 4)
        .map(|s| u32::from_le_bytes(s.try_into().unwrap()))
        .unwrap_or(0)
}

fn rd64(b: &[u8], off: usize) -> u64 {
    b.get(off..off + 8)
        .map(|s| u64::from_le_bytes(s.try_into().unwrap()))
        .unwrap_or(0)
}

fn forward(
    host: Option<&mut Box<dyn HostRm>>,
    host_cmd: u32,
    params: &[u8],
    what: &str,
    label: &'static str,
) -> Answer {
    match host {
        Some(h) => {
            let mut b = params.to_vec();
            let status = h.control(NV20_SUBDEVICE_0, host_cmd, &mut b);
            Answer {
                status,
                params: b,
                label,
                note: format!("{what}: host {host_cmd:#x} status {status:#x}"),
            }
        }
        None => Answer {
            status: NV_ERR_NOT_SUPPORTED,
            params: params.to_vec(),
            label: "synthesized fallback (no host RM)",
            note: format!("{what}: no host, not supported"),
        },
    }
}

/// Answer a UVM-related control, or `None` when `cmd` is not one of them.
#[allow(clippy::too_many_arguments)]
pub fn answer(
    chip: &'static ChipData,
    cmd: u32,
    h_client: u32,
    h_object: u32,
    params: &[u8],
    channels: &mut Registry,
    buffers: &mut UvmBuffers,
    host: Option<&mut Box<dyn HostRm>>,
) -> Option<Answer> {
    let ok = |label: &'static str, note: String| Answer {
        status: NV_OK,
        params: params.to_vec(),
        label,
        note,
    };
    Some(match cmd {
        // cuda-path.md §1.2 row 6: the PTE array of a guest-sysmem buffer
        // (ctrl2080internal.h:1813-1830: hClient @0, hObject @4, faultBufferSize @8,
        // faultBufferPteArray @16). Real GSP programs the hardware fault buffer
        // from it; nothing here ever writes a fault entry.
        CMD_INTERNAL_GMMU_REGISTER_FAULT_BUFFER => {
            let (size, pte0) = (
                rd32(params, v::FAULT_BUFFER_SIZE),
                rd64(params, v::FAULT_BUFFER_PTE_ARRAY),
            );
            buffers.fault_buffer = Some((size, pte0));
            let pages = (size as usize).div_ceil(4096).min(FAULT_BUFFER_MAX_PAGES);
            buffers.fault_pages = (0..pages).map(|i| rd64(params, v::FAULT_BUFFER_PTE_ARRAY + 8 * i)).collect();
            buffers.fault_restart = true;
            ok(
                "guest (buffer recorded)",
                format!("register replayable fault buffer: size {size:#x} pte[0] {pte0:#x}"),
            )
        }
        CMD_INTERNAL_GMMU_UNREGISTER_FAULT_BUFFER => {
            buffers.fault_buffer = None;
            buffers.fault_pages.clear();
            buffers.fault_restart = true;
            ok("guest", "unregister replayable fault buffer".into())
        }
        // Row 6, second half (ctrl2080internal.h:1863-1880): queue PA @0, size @8.
        CMD_INTERNAL_GMMU_REGISTER_CLIENT_SHADOW_FAULT_BUFFER => {
            let (pa, size) = (
                rd64(params, v::SHADOW_FAULT_BUFFER_QUEUE_PA),
                rd32(params, v::SHADOW_FAULT_BUFFER_SIZE),
            );
            buffers.shadow_fault_buffer = Some((pa, size));
            ok(
                "guest (shadow buffer recorded; MMU_FAULT_QUEUED is never sent)",
                format!("register client shadow fault buffer: queue pa {pa:#x} size {size:#x}"),
            )
        }
        CMD_INTERNAL_GMMU_UNREGISTER_CLIENT_SHADOW_FAULT_BUFFER => {
            buffers.shadow_fault_buffer = None;
            ok("guest", "unregister client shadow fault buffer".into())
        }
        // Row 9 (ctrl2080internal.h:160-176): accessCounterIndex @0, bufferSize @4,
        // bufferPteArray @8. Counters stay disabled on x86 by default
        // (uvm_gpu_access_counters.c:69).
        CMD_INTERNAL_UVM_REGISTER_ACCESS_CNTR_BUFFER => {
            let (size, pte0) = (
                rd32(params, v::ACCESS_CNTR_BUFFER_SIZE),
                rd64(params, v::ACCESS_CNTR_PTE_ARRAY),
            );
            buffers.access_counter_buffer = Some((size, pte0));
            ok(
                "guest (buffer recorded; no notification is ever written)",
                format!(
                    "register access counter buffer {}: size {size:#x} pte[0] {pte0:#x}",
                    rd32(params, v::ACCESS_CNTR_INDEX)
                ),
            )
        }
        CMD_INTERNAL_UVM_UNREGISTER_ACCESS_CNTR_BUFFER => {
            buffers.access_counter_buffer = None;
            ok("guest", "unregister access counter buffer".into())
        }
        // Row 11: CE_GET_PHYSICAL_CAPS has the CE_GET_CAPS_V2 layout
        // {ceEngineType u32, capsTbl[2]} (kernel_ce.c:556-575, ctrl2080ce.h:82-85);
        // the host answers its public twin for the same engine type.
        CMD_CE_GET_PHYSICAL_CAPS => {
            let mut a = forward(
                host,
                CMD_CE_GET_CAPS_V2,
                params,
                &format!(
                    "ce physical caps for engine type {:#x}",
                    rd32(params, v::CE_CAPS_ENGINE_TYPE)
                ),
                "host (CE_GET_CAPS_V2 0x20802a03 of the same engine type, same layout)",
            );
            if a.params.len() >= v::CE_CAPS_TBL + 2 {
                a.note.push_str(&format!(
                    ", caps {:#04x} {:#04x}",
                    a.params[v::CE_CAPS_TBL],
                    a.params[v::CE_CAPS_TBL + 1]
                ));
            }
            a
        }
        // cuInit (2026-09-23): the INTERNAL all-CE twin, answered by the host's public
        // CE_GET_ALL_CAPS (same params type, ctrl2080ce.h:348; host-facts.md H6).
        CMD_CE_GET_ALL_PHYSICAL_CAPS => forward(
            host,
            CMD_CE_GET_ALL_CAPS,
            params,
            "ce all physical caps",
            "host (CE_GET_ALL_CAPS 0x20802a0a, same layout)",
        ),
        // Row 11, routed half (ctrl2080ce.h:171-180; flags 0x30349, public).
        CMD_CE_GET_CE_PCE_MASK => forward(
            host,
            CMD_CE_GET_CE_PCE_MASK,
            params,
            &format!(
                "ce pce mask for engine type {:#x}",
                rd32(params, v::CE_CAPS_ENGINE_TYPE)
            ),
            "host (forwarded as-is, public control)",
        ),
        // kceIsDecompLce (kernel_ce.c:1172-1197) asks once per LCE; privileged
        // (flags 0x154), so not forwardable. {lceIndex u32, bDecompEnabled u8 @4}
        // (ctrl2080ce.h:513-520). Whether the chip has one is chip data.
        CMD_CE_IS_DECOMP_LCE_ENABLED => {
            let mut b = params.to_vec();
            if b.len() > v::DECOMP_ENABLED {
                b[v::DECOMP_ENABLED] = chip.ce.decomp_lce as u8;
            }
            Answer {
                status: NV_OK,
                params: b,
                label: &chip.ce.decomp_label,
                note: format!(
                    "ce lce {} decomp enabled: {}",
                    rd32(params, v::DECOMP_LCE_INDEX),
                    chip.ce.decomp_lce
                ),
            }
        }
        CMD_VASPACE_COPY_SERVER_RESERVED_PDES => ok(
            "guest (VAS root recorded; the server-reserved range stays empty)",
            channels.record_server_reserved_pdes(h_client, h_object, params),
        ),
        CMD_DMA_SET_PAGE_DIRECTORY => ok(
            "guest (VAS root recorded for the channel emulation)",
            channels.record_set_page_directory(h_client, params),
        ),
        CMD_DMA_UNSET_PAGE_DIRECTORY => ok(
            "guest",
            channels.record_unset_page_directory(h_client, params),
        ),
        // cuda-path.md §1.2 row 12: scheduling has no effect here, because the
        // device runs a channel's work on its doorbell.
        CMD_CHANNEL_GPFIFO_SCHEDULE | CMD_TSG_GPFIFO_SCHEDULE => ok(
            "synthesized (the emulated channel runs on its doorbell)",
            format!(
                "gpfifo schedule {h_object:#x}: bEnable {}",
                params.first().copied().unwrap_or(0)
            ),
        ),
        // kernel_channel_api.c `kchannelCtrlCmdBind`: the engine is the TSG's (GR for the
        // GL driver's channels); a host mirror binds at its engine object's allocation (a
        // video channel is built once its object exists, llm/design/vfio/video-engines.md §3).
        CMD_CHANNEL_BIND => {
            let engine = params.get(..4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()));
            let chid = channels.chid_of(h_client, h_object);
            ok(
                "guest (recorded; the host mirror binds with its engine object)",
                format!(
                    "channel bind {h_object:#x}: engineType {engine:#x}{}",
                    chid.map_or(String::new(), |c| format!(" (chid {c})"))
                ),
            )
        }
        // kernel_channel_group_api.c:426-505: guest-sysmem method buffers.
        CMD_TSG_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS => ok(
            "guest (recorded only; no CE fault is ever replayed)",
            format!("promote fault method buffers on tsg {h_object:#x}"),
        ),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::os::fd::FromRawFd;

    fn fault(va: u64) -> GuestFault {
        GuestFault {
            instance: Target::Fb(0x1_2345_6000),
            va,
            timestamp: 0x1_0000_0002,
            kind: 1,
            access: 2,
            gpc: 2,
            client: 0x11,
            hub: false,
            veid: 3,
            engine: None,
            replayable: true,
        }
    }

    /// clc369.h, bit by bit.
    #[test]
    fn a_fault_entry_as_the_card_writes_it() {
        let e = fault(0x7F12_3456_7ABC).entry();
        assert_eq!(e[..6], [0x2345_6000, 1, 0x3456_7000, 0x7F12, 2, 1]);
        assert_eq!(e[6], 64 + 3); // ENGINE_ID
        assert_eq!(e[7] & 0x1F, 2); // FAULT_TYPE PTE
        assert_eq!((e[7] >> 7 & 1, e[7] >> 8 & 0x7F), (1, 0x11)); // REPLAYABLE, CLIENT
        assert_eq!((e[7] >> 16 & 0xF, e[7] >> 20 & 1, e[7] >> 24 & 0x1F), (1, 0, 2)); // write, GPC, 2
        assert_eq!(e[7] >> 30, 3); // REPLAYABLE_FAULT_EN, VALID
        let sys = GuestFault { instance: Target::Sys(0x5000), hub: true, kind: 3, access: 4, ..fault(0) }.entry();
        assert_eq!((sys[0], sys[7] >> 20 & 1, sys[7] & 0x1F, sys[7] >> 16 & 0xF), (2 << 8 | 0x5000, 1, 6, 2));
    }

    #[test]
    fn faults_wait_for_room_in_the_guests_buffer() {
        let chip = crate::fixture::rtx2070().chip.data();
        let mut vf = VfRegs::new(chip);
        // SAFETY: a name for a fresh anonymous file; the result is checked by `set_len`.
        let ram = unsafe { std::fs::File::from_raw_fd(libc::memfd_create(c"uvm-test".as_ptr(), 0)) };
        ram.set_len(0x10000).unwrap();
        let mut sys = crate::guestmem::GuestMemory::new();
        sys.map(0, 0x10000, 0, &ram).unwrap();
        let mut fb = crate::fb::FakeFb::new(1 << 20);
        let mut gm = GpuMem { fb: &mut fb, sys: &sys };
        // Four entries: room for three.
        let b = UvmBuffers { fault_buffer: Some((128, 0x3000)), fault_pages: vec![0x3000], ..Default::default() };
        let mut q = FaultQueue::default();
        q.extend((0..5).map(|i| fault(i << 12)).collect());
        assert_eq!((q.read(&vf, &b), q.deliver(&mut vf, &b, &mut gm)), (0, 3));
        assert_eq!((vf.fault_pointers(REPLAYABLE), q.unread(&vf, &b), q.read(&vf, &b)), ((0, 3), 3, 0));
        assert_eq!(q.deliver(&mut vf, &b, &mut gm), 0);
        let word = |gm: &GpuMem, at: u64| {
            let mut w = [0; 4];
            assert!(gm.read(Target::Sys(0x3000 + at), &mut w));
            u32::from_le_bytes(w)
        };
        assert_eq!((word(&gm, 2 * 32 + 8), word(&gm, 2 * 32 + 28) >> 31), (0x2000, 1));
        // The guest reads two: two more go, around the end.
        vf.write32(chip.registers.fault_buffer_get[REPLAYABLE], 2);
        assert_eq!((q.read(&vf, &b), q.deliver(&mut vf, &b, &mut gm)), (2, 2));
        assert_eq!((vf.fault_pointers(REPLAYABLE), q.unread(&vf, &b), q.read(&vf, &b)), ((2, 1), 3, 2));
        assert_eq!(word(&gm, 8), 0x4000);
        assert!(q.is_empty());
        // A new buffer: the old faults count as read, those still waiting too.
        q.extend(vec![fault(0), fault(0)]);
        q.restart();
        vf.restart_faults(REPLAYABLE);
        assert_eq!((q.read(&vf, &b), vf.fault_pointers(REPLAYABLE)), (7, (0, 0)));
        // Pointers no buffer has.
        vf.write32(chip.registers.fault_buffer_get[REPLAYABLE], 9);
        q.extend(vec![fault(0)]);
        assert_eq!((q.deliver(&mut vf, &b, &mut gm), q.read(&vf, &b)), (0, 7));
    }

    /// clc46f.h MEM_OP_A..D, as nvidia-uvm pushes them (uvm_volta_host.c, uvm_pascal_host.c).
    #[test]
    fn replays_and_cancels_in_a_mem_op() {
        assert_eq!(fault_op(0, 0, 0, 9 << 27), None);
        assert_eq!(fault_op(0, 0, 1 << 2, 9 << 27), Some(FaultOp::Replay));
        assert_eq!(fault_op(0, 0, 2 << 2, 9 << 27), Some(FaultOp::Replay));
        assert_eq!(fault_op(0, 0, 4 << 2, 9 << 27), Some(FaultOp::Cancel(None)));
        for (access, writes) in [(6u32, true), (7, false)] {
            let op = fault_op(0x3456_7001, 0x7F12, access << 7 | 5 << 2, 9 << 27);
            assert!(matches!(op, Some(FaultOp::CancelVa { va: 0x7F12_3456_7000, writes: w, .. }) if w == writes), "{op:?}");
        }
    }

    #[test]
    fn pointer_registers() {
        let chip = crate::fixture::rtx2070().chip.data();
        let (time_0, time_1) = (
            chip.registers.usermode_time_0,
            chip.registers.usermode_time_1,
        );
        let mut r = VfRegs::new(chip);
        assert!(r.handles(0x00B8_3028) && r.handles(time_1));
        assert!(!r.handles(0x00B8_30B0));
        assert_eq!(r.read32(0x00B8_3110, 0), 256);
        // UVM clears the status bits with the pointer (uvm_turing_fault_buffer.c:85-100).
        assert_eq!(r.write32(0x00B8_3028, 0xC000_0000), None);
        assert_eq!(r.read32(0x00B8_3028, 0), 0);
        r.write32(0x00B8_3028, 5);
        assert_eq!(r.read32(0x00B8_3028, 0), 5);
        assert!(r.write32(0x00B8_302C, 7).is_some());
        assert_eq!(r.read32(0x00B8_302C, 0), 0);
        let t = 0x1_2345_6789u64;
        assert_eq!(r.read32(time_0, t), 0x2345_6780);
        assert_eq!(r.read32(time_1, t), 1);
    }

    #[test]
    fn controls_record_and_answer() {
        let chip = crate::fixture::rtx2070().chip.data();
        let mut reg = Registry::new(chip.channel);
        let mut buf = UvmBuffers::default();
        let mut p = vec![0u8; 32];
        p[0..8].copy_from_slice(&0x20_0000u64.to_le_bytes());
        p[12..16].copy_from_slice(&8u32.to_le_bytes());
        p[16..20].copy_from_slice(&0x55u32.to_le_bytes());
        let a = answer(
            chip,
            CMD_DMA_SET_PAGE_DIRECTORY,
            1,
            2,
            &p,
            &mut reg,
            &mut buf,
            None,
        )
        .unwrap();
        assert_eq!(a.status, NV_OK);
        assert_eq!(
            reg.vas_root((1, 0x55)),
            Some(crate::fb::Target::Fb(0x20_0000))
        );
        let mut f = vec![0u8; 2064];
        f[8..12].copy_from_slice(&0x2000u32.to_le_bytes());
        answer(
            chip,
            CMD_INTERNAL_GMMU_REGISTER_FAULT_BUFFER,
            1,
            2,
            &f,
            &mut reg,
            &mut buf,
            None,
        );
        assert_eq!(buf.fault_buffer, Some((0x2000, 0)));
        let a = answer(
            chip,
            CMD_CE_IS_DECOMP_LCE_ENABLED,
            1,
            2,
            &[2, 0, 0, 0, 1, 0, 0, 0],
            &mut reg,
            &mut buf,
            None,
        )
        .unwrap();
        assert_eq!(a.params[4], 0);
        assert_eq!(a.label, "synthesized (no decompression LCE on Turing)");
        let a = answer(
            chip,
            CMD_CE_GET_PHYSICAL_CAPS,
            1,
            2,
            &[9, 0, 0, 0, 0, 0, 0, 0],
            &mut reg,
            &mut buf,
            None,
        )
        .unwrap();
        assert_eq!(a.status, NV_ERR_NOT_SUPPORTED);
        assert!(answer(chip, 0x2080_0BAD, 1, 2, &[], &mut reg, &mut buf, None).is_none());
    }
}
