// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The boot model: everything behind BAR0 once `--boot-model` is on. The chip's
//! firmware-boot model ([`crate::chip::FirmwareBoot`]; Turing: GFW, FWSEC, Booter,
//! the falcons, WPR2) produces the CPU-visible side effects of a boot that never runs
//! firmware; this generic part owns the kernel-RM surface the chip data locates (the
//! PRAMIN window, the BAR blocks, TLB invalidate, the interrupt tree, the VF pointer
//! registers and the usermode doorbell) and, once the firmware boot hands over the
//! WPR meta and rings the command-queue doorbell, the GSP message queues and the RPC
//! service (docs/caraxes/gsp-rpc-protocol.md, docs/caraxes/phase5-rpcs.md). Message
//! layouts are the guest ABI's, chosen by the guest at its GSP boot ([`crate::ver`],
//! [`BootModel::guest_chooses`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use crate::chip::{BootEvent, Chip, ChipData, FirmwareBoot, Registers};
use crate::ctrl::{Dispatcher, HostRm};
use crate::fb::{FakeFb, FbLayout, Target, VramStore};
use crate::guestmem::GuestMemory;
use crate::hostmem::HostMemory;
use crate::intr::{IntrShared, IntrTree};
use crate::latework::{found, Late};
use crate::mirror::Mirror;
use crate::msgq::{QueueMemory, QueueState, ReplyTo, RpcHeader};
use crate::rpc::{self, StaticIdentity, WprLayout};
use crate::ver::common as v;
use crate::ver::GspTransport;

mod faults;

/// A register of the kernel-RM surface this model owns (offsets from the chip).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reg {
    Bar0Window,
    Bar1Block,
    Bar2Block,
    MmuInvalidatePdb,
    MmuInvalidateUpperPdb,
    MmuInvalidate,
    UsermodeDoorbell,
    /// `NV_PTIMER_TIME_0` / `NV_PTIMER_TIME_1` (timer base + 0x400 / + 0x410,
    /// gm107/dev_timer.h:26-27).
    PtimerTime0,
    PtimerTime1,
    /// An L2 cache-operation register (`NV_UFLUSH_*` and the VF-window aliases).
    L2Op(L2Op),
}

/// `NV_PTIMER_TIME_0` / `TIME_1` relative to the PTIMER base (gm107/dev_timer.h:26-27).
const PTIMER_TIME_0: u64 = 0x400;
const PTIMER_TIME_1: u64 = 0x410;

/// One PTIMER word at `now` ns ([`BootModel::ptimer_read`]); `pending` is the high word
/// of the last TIME_1 read not yet followed by a TIME_0 read.
pub(crate) fn ptimer_word(pending: &mut Option<u64>, now: u64, hi: bool) -> u32 {
    if hi {
        *pending = Some(now >> 32);
        return (now >> 32) as u32 & 0x1FFF_FFFF;
    }
    match pending.take() {
        Some(h) if now >> 32 > h => 0xFFFF_FFE0,
        _ => now as u32 & !0x1F,
    }
}

/// The cached answer of `BootModel::bar2_observed` for one channel: the live BAR2 memfd
/// pages its memory holds, as of `stamp` (its generation, VAS root, the walk's leaf and
/// table generations, the set-B stamp) and `live_gen` (the BAR2 live set).
struct ObserveEntry {
    stamp: [u64; 5],
    live_gen: u64,
    pages: Vec<u64>,
    /// The channel's own ring is behind BAR2 (its GPFIFO or USERD), or the device cannot tell:
    /// the guest writes it before every doorbell and need not flush it.
    ring_here: bool,
    /// All of `pages` are the channel's instance structures: the guest hands those over by a
    /// message to the GSP, which syncs, not by a doorbell.
    by_message: bool,
    /// When these pages were last compared at a doorbell.
    compared: Option<std::time::Instant>,
}

/// What an L2 cache-operation register does when the guest starts it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum L2Op {
    /// `L2_FLUSH_DIRTY`: write back every dirty line.
    FlushDirty,
    /// `L2_SYSMEM_INVALIDATE`: invalidate the lines caching system memory.
    SysmemInvalidate,
    /// `NV_UFLUSH_FB_FLUSH`, the sysmembar: a BAR2 memfd sync point (bar2area.rs
    /// `Point::FbFlush`), completed without a host operation.
    FbFlush,
    /// PEERMEM_INVALIDATE, CLEAN_COMPTAGS: completed without a host operation.
    Local,
}

/// `_PENDING` (0:0) and `_OUTSTANDING` (1:1) of every `NV_UFLUSH_*` cache-operation
/// register (gm200/dev_flush.h:26-54): the RM writes `PENDING_BUSY` to start the
/// operation and polls both bits until they read 0 (kmemsysDoCacheOp_GM107).
const L2_OP_BUSY: u32 = 0b11;

/// Bytes of one request, fixed part and parameters, and so of its reply: what the status queue
/// holds back at most (`MAX_HELD` elements). A control or allocation says the size of its
/// parameters in a guest's dword; RM itself takes at most 2 MiB from an unprivileged caller
/// (param_copy.h:65 of 615).
pub(crate) const MAX_REQUEST: usize = crate::msgq::MAX_HELD * crate::msgq::MAX_ELEMENT_SIZE;

/// Requests kept in [`BootModel::unanswered`] at most.
const MAX_UNANSWERED: usize = 1024;

/// The dword at `o` of an RPC payload; 0 past the end of a payload that is short of the
/// function's fixed part.
fn dword(p: &[u8], o: usize) -> u32 {
    p.get(o..o + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))
}

/// The same for a qword.
fn qword(p: &[u8], o: usize) -> u64 {
    p.get(o..o + 8).map_or(0, |b| u64::from_le_bytes(b.try_into().unwrap()))
}

/// `NV_RAMUSERD` is 512 bytes (dev_ram.ref; 8 channels per 4 KiB page): what GSP-RM
/// clears when it takes over a client-provided USERD.
const USERD_SIZE: usize = 512;

struct PendingHostControl {
    request: crate::nvml::DeferredLegacy,
    header: RpcHeader,
    prefix: Vec<u8>,
    frame: crate::ver::RmControlFrame,
    client: u32,
    object: u32,
    size: usize,
    records: Option<Vec<(RpcHeader, Vec<u8>)>>,
    rpc_started: Option<std::time::Instant>,
    control_started: Option<std::time::Instant>,
}

pub struct BootModel {
    chip: &'static dyn Chip,
    regs: Registers,
    /// The chip's firmware-boot model (falcons, fuses, GFW, WPR2 on Turing).
    fw: Box<dyn FirmwareBoot>,
    /// Which FB addresses the guest uses (fb.rs; docs/caraxes/memory-model.md).
    layout: FbLayout,
    /// The layout the device started with; `layout` drops its compression for a guest that
    /// cannot use it (`fit_compression`).
    card_layout: FbLayout,
    identity: StaticIdentity,
    wpr_meta_pa: Option<u64>,
    wpr: Option<WprLayout>,
    libos_args_pa: Option<u64>,
    doorbells: u32,
    /// The queue page table and state once the first doorbell revealed RMARGS.
    pages: Vec<u64>,
    queues: Option<QueueState>,
    /// The `GspSystemInfo` the CPU sent (kept for E4).
    pub system_info: Option<Vec<u8>>,
    /// Requests the device could not answer, for the trace summary (the first
    /// `MAX_UNANSWERED`).
    pub unanswered: Vec<String>,
    /// The RM user shared data page GSP-RM keeps (rusd.rs, `CARAXES_RUSD=1`).
    rusd: crate::rusd::Rusd,
    /// A request split over CONTINUATION_RECORDs that is still being assembled.
    pending: Option<(crate::msgq::Message, usize)>,
    host_control: Option<crate::host_control::Service>,
    pending_host: Option<PendingHostControl>,
    host_fault: Option<String>,
    async_status_pending: bool,
    queue_table: Option<(u64, u64)>,
    /// Memory registered with `ALLOC_MEMORY` and the GSP-side event buffers on it
    /// (gspmem.rs, docs/caraxes/gsp-plan/rpc-functions.md §4.1).
    pub gspmem: crate::gspmem::GspMemory,
    /// Allocation parameters of the Windows KMD's class 0xB297 objects, by (hClient, handle):
    /// engine type and two more words. Kept for the runlist diagnostic only (kmdrunlist.rs).
    kmd_queues: BTreeMap<(u32, u32), [u32; 3]>,
    /// Phase-5 answers (docs/caraxes/phase5-rpcs.md).
    pub ctrl: Dispatcher,
    /// The fake framebuffer (docs/caraxes/fb-model.md).
    pub fb: FakeFb,
    /// `NV_PBUS_BAR0_WINDOW`: BASE[23:0] in 64 KiB units, TARGET[25:24].
    bar0_window: u32,
    mmu_invalidate: (u32, u32, u32),
    /// Last value written to each L2 cache-operation register (busy bits masked on read).
    l2_ops: BTreeMap<u64, u32>,
    /// The BAR2 memfd's doorbell rule: what each channel could observe (`bar2_observed`).
    bar2_observe: std::collections::HashMap<u32, ObserveEntry>,
    /// When a doorbell last compared every live page.
    bar2_compared: Option<std::time::Instant>,
    /// The BAR1 pool's replicas each channel could observe, with the stamp of the channel's
    /// memory and the replica set's generation (`pool_observed`).
    pool_observe: std::collections::HashMap<u32, ([u64; 5], u64, Vec<u64>)>,
    /// L2 cache operations started / forwarded to the host / host failures (trace).
    pub l2_op_counts: (u64, u64, u64),
    #[cfg(test)]
    pub(crate) l2_host_for_test: bool,
    bar2_block: u32,
    pub bar_faults: u32,
    /// The CPU interrupt tree (MSI source).
    pub intr: IntrTree,
    /// Fault-buffer and access-counter pointers, usermode timer (E5a, uvm.rs).
    pub vf: crate::uvm::VfRegs,
    /// Execution on the physical GPU (E5b part 2): the host memory client whose
    /// reservation backs the FB, and the vectors the event thread raises. Kept across
    /// a reset, which rebuilds the store and the mirror.
    exec: Option<(Arc<Mutex<HostMemory>>, Arc<IntrShared>)>,
    /// The page faults of the guest's CUDA channels (boot/faults.rs).
    uvm: Option<faults::Port>,
    /// GSP IRQSTAT.SWGEN0 raised for an event the device posted unasked (display hotplug).
    gsp_swgen0: bool,
    /// The device posted an unsolicited message at least once: SWGEN0 reads routed to the
    /// host in the GSP falcon's IRQMASK/IRQDEST (events.rs).
    events_posted: bool,
    /// The error notifiers of the guest channels on host mirrors (events.rs
    /// `ChannelWatch`), by (hClient, hChannel).
    watch: BTreeMap<(u32, u32), crate::events::ChannelWatch>,
    /// The host RC counter at the last notifier scan, and when that scan ran.
    rc_scan: (u64, Option<std::time::Instant>),
    /// The registry keys the device honours (gspboot.rs, B3).
    registry: crate::gspboot::RegistryPolicy,
    /// What the 615 client opted in to at GSP_INIT (B7); `None` before GSP_INIT and on
    /// the 610 transport, which has no such opt-in.
    unstable: Option<crate::gspboot::Unstable>,
    /// The flags of the last GSP_SUSPEND, until the next boot or resume (B5).
    suspended: Option<u64>,
    /// The argument of the last Booter Unload: 0 or the suspend's GspFwSRMeta (B5).
    sr_meta_pa: Option<u64>,
    /// The CPU-GSP transport this model serves: the guest's, detected at each queue link
    /// ([`BootModel::detect_guest`]) unless `--guest-abi`/`CARAXES_GUEST_ABI` pinned a
    /// guest ABI or [`BootModel::with_transport`] fixed it.
    transport: GspTransport,
    /// Whether the guest chooses its ABI ([`BootModel::detect_guest`]): no pin, no
    /// [`BootModel::with_transport`].
    auto_guest: bool,
    /// The last value the CPU wrote to the command-queue head register. With message
    /// queue v2 it is the CPU's write pointer (`msgqTxCreate` writes 0 before GSP-RM
    /// boots, msgq.c:175-177 of 615); with v0 the register is a plain doorbell.
    cpu_cmd_head: u32,
    /// The command-queue head write as a KVM ioeventfd (`CARAXES_RPC_IOEVENTFD=1`): a
    /// non-blocking duplicate of the eventfd the reactor reads, so the model can take the
    /// count itself (at the queue link, and before a trapped access of the GSP page), and
    /// what came through it.
    rpc_eventfd: Option<std::fs::File>,
    /// The GSP falcon's page the guest reads (gsppage.rs).
    gsp_page: Option<Arc<crate::gsppage::GspPage>>,
    pub rpc_eventfd_stats: RpcEventfdStats,
    /// What the trapped TRIGGER and flush-page reads are answered from without the device
    /// lock (fastread.rs); the FB holds it too, and a reset carries it.
    fast: std::sync::Arc<crate::fastread::FastReads>,
}

/// What the command-queue head ioeventfd delivered (`BootModel::cmd_head_from_ring`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RpcEventfdStats {
    /// Guest head writes counted.
    pub writes: u64,
    /// Writes that published an element, served as the trapped write would have been.
    pub elements: u64,
    /// Writes before the queues were linked (`msgqTxCreate`'s 0).
    pub before_link: u64,
    /// Writes that published nothing while linked: a queue created anew (the link drops).
    pub recreated: u64,
    /// Writes taken at the link or before a trapped access instead of by the reactor.
    pub taken_inline: u64,
}

// The GSP falcon's interrupt registers (turing/tu102/dev_falcon_v4.h at NV_PGSP 0x110000,
// dev_riscv_pri.h at NV_FALCON2_GSP_BASE 0x111000) and the SWGEN0 bit.
const GSP_IRQSCLR: u64 = 0x0011_0004;
const GSP_IRQSTAT: u64 = 0x0011_0008;
const GSP_IRQMASK: u64 = 0x0011_0018;
const GSP_IRQDEST: u64 = 0x0011_001C;
const GSP_RISCV_IRQMASK: u64 = 0x0011_12B4;
const GSP_RISCV_IRQDEST: u64 = 0x0011_12B8;
const GSP_SWGEN0: u32 = 1 << 6;
/// `NV_VGPU_MSG_EVENT_POST_EVENT` (rpc_global_enums.h).
const POST_EVENT: u32 = 0x1003;

/// The first guest access refused at the device's private pages leaves one line in the device
/// log; the exit summary counts them all (`exec_summary`).
fn private_refused_line(n: u64, pa: u64) {
    if n == 1 {
        eprintln!(
            "vfio-user-nvgpu: guest BAR/PRAMIN access at FB {pa:#x} refused: the device's private pages (devce.rs PRIVATE_AT); later ones are counted in the exit summary"
        );
    }
}

/// The trace's words for a GPPut store the barrier held (device.rs makes it an event).
pub const GP_PUT_HELD: &str = "GPPut of a mirrored channel held";

/// Whether a store of `len` bytes at FB `pa` writes the GPPut dword (USERD + 0x8C,
/// `clc46f.h:61-62`) of one of the channels whose USERD is at `userds`.
pub(crate) fn stores_gp_put(userds: &[u64], pa: u64, len: usize) -> bool {
    const GP_PUT: u64 = 0x8C;
    userds
        .iter()
        .any(|&u| pa < u + GP_PUT + 4 && u + GP_PUT < pa + len as u64)
}

impl BootModel {
    /// The model for `layout`: the firmware boot reports its address space as the FB
    /// size (`LOCAL_MEMORY_RANGE`), the fake FB spans it, and the static info takes the
    /// region table and the BAR roots from it.
    pub fn new(chip: &'static dyn Chip, layout: FbLayout, identity: StaticIdentity) -> Self {
        let d: &'static ChipData = chip.data();
        let r = d.registers;
        let fb_bytes = layout.addr_space;
        let fast = std::sync::Arc::new(crate::fastread::FastReads::default());
        {
            let tb = d.chip_info.timer_base as u64;
            fast.set_time_regs(
                [tb + PTIMER_TIME_0, tb + PTIMER_TIME_1],
                [r.usermode_time_0, r.usermode_time_1],
            );
        }
        BootModel {
            chip,
            regs: r,
            fw: chip.firmware_boot(fb_bytes),
            layout,
            card_layout: layout,
            ctrl: Dispatcher::new(d, &identity, None).with_layout(layout),
            identity,
            wpr_meta_pa: None,
            wpr: None,
            libos_args_pa: None,
            doorbells: 0,
            pages: Vec::new(),
            queues: None,
            system_info: None,
            unanswered: Vec::new(),
            rusd: Default::default(),
            pending: None,
            host_control: None,
            pending_host: None,
            host_fault: None,
            async_status_pending: false,
            queue_table: None,
            gspmem: crate::gspmem::GspMemory::new(),
            kmd_queues: BTreeMap::new(),
            fb: {
                let mut fb = FakeFb::for_layout(&layout).with_mmu_format(&d.gmmu.mmu_format);
                fb.set_fast(fast.clone());
                fb
            },
            // Reset value as the VBIOS leaves it: the last MiB of FB (fb-model.md §4c).
            bar0_window: ((fb_bytes - (1 << 20)) >> 16) as u32,
            mmu_invalidate: (0, 0, 0),
            l2_ops: BTreeMap::new(),
            bar2_observe: Default::default(),
            bar2_compared: None,
            pool_observe: Default::default(),
            l2_op_counts: (0, 0, 0),
            #[cfg(test)]
            l2_host_for_test: false,
            bar2_block: 0,
            bar_faults: 0,
            // The display raises its vector from its clock thread (display/engine.rs).
            intr: match crate::display::intr_shared() {
                Some(s) => IntrTree::new(r.intr_tree, r.intr_tree_size).with_shared(s),
                None => IntrTree::new(r.intr_tree, r.intr_tree_size),
            },
            vf: crate::uvm::VfRegs::new(d),
            exec: None,
            uvm: None,
            gsp_swgen0: false,
            events_posted: false,
            watch: BTreeMap::new(),
            rc_scan: (0, None),
            registry: crate::gspboot::RegistryPolicy::default(),
            unstable: None,
            suspended: None,
            sr_meta_pa: None,
            transport: crate::ver::pinned().map_or(GspTransport::MsgqV1, |g| g.transport()),
            auto_guest: crate::ver::pinned().is_none(),
            cpu_cmd_head: 0,
            rpc_eventfd: None,
            gsp_page: None,
            rpc_eventfd_stats: RpcEventfdStats::default(),
            fast,
        }
    }

    /// The state the trapped TRIGGER and flush-page reads are answered from without the
    /// device lock (fastread.rs; device.rs `SharedDevice::region_read`).
    pub fn fast(&self) -> std::sync::Arc<crate::fastread::FastReads> {
        self.fast.clone()
    }

    pub fn set_gpu_clock(&mut self, clock: crate::gpuclock::GpuClock) {
        self.ctrl.channels.set_gpu_clock(clock.clone());
        self.fast.set_gpu_clock(clock.clone());
        self.ctrl.display.eng().set_gpu_clock(clock.clone());
        self.rusd.set_gpu_clock(clock);
    }

    fn set_fast(&mut self, f: std::sync::Arc<crate::fastread::FastReads>) {
        f.set_gpu_clock(self.ctrl.channels.gpu_clock());
        self.fb.set_fast(f.clone());
        self.fast = f;
    }

    /// Execute on the physical GPU (E5b part 2): the FB is backed by the reserved VRAM
    /// through BAR1 windows ([`VramStore`]), the host mirrors of the guest's channels
    /// live in the dispatcher ([`Mirror`]), and the vectors of the host's non-stall
    /// events reach the interrupt tree through `shared`.
    pub fn with_exec(
        mut self,
        hm: Arc<Mutex<HostMemory>>,
        shared: Arc<IntrShared>,
    ) -> Result<Self, String> {
        let (base, end) = self
            .layout
            .reservation
            .ok_or("--host-exec needs the VRAM reservation")?;
        let mapper = hm
            .lock()
            .unwrap()
            .reservation_mapper()
            .map_err(|st| format!("reservation window mapper: status {st:#x}"))?;
        eprintln!(
            "vfio-user-nvgpu: {} (every BAR1 window of the VRAM store is admitted against the host's free BAR1 minus the window; docs/caraxes/host-resources.md)",
            mapper.bar1_guard().line()
        );
        self.fb = FakeFb::for_layout(&self.layout).with_store(Box::new(VramStore::new(
            Box::new(mapper),
            base,
            end,
        )));
        // The device's private pages (the owned-GFXP slots and devce.rs `PRIVATE_AT`) are no
        // guest memory for BAR accesses either, as for the software CE and the shadow.
        self.fb.set_private(self.layout.private_ranges());
        self.fb.set_carve_out(self.layout.carve_out());
        let r = self.regs;
        self.intr = IntrTree::new(r.intr_tree, r.intr_tree_size).with_shared(shared.clone());
        let clock = hm.lock().unwrap().gpu_clock().map_err(|e| format!("physical GPU clock: {e}"))?;
        self.set_gpu_clock(clock);
        self.ctrl.mirror = Some(Mirror::new(hm.clone(), shared.clone(), self.chip.data(), &self.layout)?);
        self.exec = Some((hm, shared));
        Ok(self)
    }

    /// A BAR0 read of the display (display/mod.rs), which may advance its clock and
    /// write notifiers into the FB or guest memory. A pending connector command is acted
    /// on first: its POST_EVENTs go on the status queue and GSP IRQSTAT.SWGEN0 rises, as
    /// the GSP raises it for any message it sends unasked (kgspService_TU102).
    pub fn display_read32(&mut self, off: u64, mem: &GuestMemory) -> Option<u32> {
        if !self.ctrl.display.enabled {
            // Headless: the display model still answers the fuse (display absent).
            return self.ctrl.display.read32_io(off, &mut self.fb, mem);
        }
        if crate::display::engine::ticker().command_pending() {
            self.post_display_command(mem);
        }
        // GSP falcon IRQSTAT / IRQMASK / IRQDEST and the RISC-V IRQMASK / IRQDEST: SWGEN0
        // (bit 6) is routed to the host; IRQSTAT carries it while an event is unread.
        match off {
            GSP_IRQSTAT => {
                let v = self.read32(off).unwrap_or(0);
                return Some(v | if self.gsp_swgen0 { GSP_SWGEN0 } else { 0 });
            }
            GSP_IRQMASK | GSP_IRQDEST | GSP_RISCV_IRQMASK | GSP_RISCV_IRQDEST => {
                return Some(self.read32(off).unwrap_or(0) | GSP_SWGEN0);
            }
            _ => {}
        }
        self.ctrl.display.read32_io(off, &mut self.fb, mem)
    }

    /// The display clock's tick with the display page (display/mod.rs `Display::tick`):
    /// a waiting connector command first, as a trapped display read would do.
    pub fn display_tick(&mut self, mem: &GuestMemory) -> (bool, Vec<String>) {
        if crate::display::engine::ticker().command_pending() {
            self.post_display_command(mem);
        }
        let (raise, mut notes) = self.ctrl.display.tick(&mut self.fb, mem);
        notes.extend(self.scan_channel_errors(mem, true));
        (raise, notes)
    }

    /// The next slice of every sliced software CE transfer: the channels it holds are
    /// replayed (ctrl.rs `replay_held`), each continuing at its LAUNCH_DMA.
    pub fn continue_ce_slices(&mut self, mem: &GuestMemory) -> Vec<String> {
        if self.ctrl.dstate.rc.held.is_empty() {
            return Vec::new();
        }
        let mut gm = crate::channel::GpuMem {
            fb: &mut self.fb,
            sys: mem,
        };
        let mut notes = self.ctrl.replay_held(&mut gm);
        notes.extend(self.uvm_answers(mem));
        notes
    }

    /// The live state dump (ctrl.rs `state_lines`).
    pub fn state_lines(&mut self, mem: &GuestMemory) -> Vec<String> {
        let gm = crate::channel::GpuMem {
            fb: &mut self.fb,
            sys: mem,
        };
        let mut out = self.ctrl.state_lines(&gm);
        out.extend(self.uvm_state());
        out
    }

    /// The software channels whose blocked acquire is satisfied now continue (ctrl.rs
    /// `recheck_acquires`).
    pub fn recheck_acquires(&mut self, mem: &GuestMemory) -> Vec<String> {
        let mut gm = crate::channel::GpuMem {
            fb: &mut self.fb,
            sys: mem,
        };
        let mut notes = self.ctrl.recheck_acquires(&mut gm);
        notes.extend(self.uvm_answers(mem));
        notes
    }

    /// The USERD poller's rings under the device lock (ctrl.rs `ring_userd_pending`).
    pub fn ring_userd_pending(&mut self, mem: &GuestMemory, chids: &[u32]) -> Vec<String> {
        if self.fb.bar2_area().is_none() {
            crate::latework::begin();
            return self.ctrl.ring_userd_pending(
                &mut crate::channel::GpuMem {
                    fb: &mut self.fb,
                    sys: mem,
                },
                chids,
            );
        }
        // The off-lock poller's candidates are checked under D before any BAR2 scan.
        let pending = {
            let mut gm = crate::channel::GpuMem {
                fb: &mut self.fb,
                sys: mem,
            };
            chids
                .iter()
                .copied()
                .filter(|&chid| {
                    self.ctrl
                        .mirror
                        .as_mut()
                        .is_some_and(|m| m.userd_pending(&self.ctrl.channels, &mut gm, chid))
                })
                .collect::<Vec<_>>()
        };
        self.ring_private_userds(mem, &pending, |ctrl, gm, chids| {
            ctrl.ring_userd_pending(gm, chids)
        })
    }

    pub fn poll_shadow_userds(&mut self, mem: &GuestMemory) -> Vec<String> {
        if self.fb.bar2_area().is_none() {
            crate::latework::begin();
            return self.ctrl.poll_shadow_userds(&mut crate::channel::GpuMem {
                fb: &mut self.fb,
                sys: mem,
            });
        }
        let pending = {
            let mut gm = crate::channel::GpuMem {
                fb: &mut self.fb,
                sys: mem,
            };
            self.ctrl
                .mirror
                .as_mut()
                .map(|m| m.poll_userds(&self.ctrl.channels, &mut gm))
                .unwrap_or_default()
        };
        self.ring_private_userds(mem, &pending, |ctrl, gm, chids| {
            ctrl.ring_userd_pending(gm, chids)
        })
    }

    /// A private USERD's GPPut publication starts the engine even without a trapped
    /// doorbell. Complete the normal BAR2 hand-over before submission can publish it.
    /// Empty polls leave owed flushes to the clock and do not scan live BAR2 pages.
    fn ring_private_userds(
        &mut self,
        mem: &GuestMemory,
        chids: &[u32],
        ring: impl FnOnce(&mut Dispatcher, &mut crate::channel::GpuMem, &[u32]) -> Vec<String>,
    ) -> Vec<String> {
        if chids.is_empty() {
            return Vec::new();
        }
        self.bar2_before_ring_chids(mem, chids);
        ring(
            &mut self.ctrl,
            &mut crate::channel::GpuMem {
                fb: &mut self.fb,
                sys: mem,
            },
            chids,
        )
    }

    /// Send unsolicited messages (events.rs) on the status queue and raise GSP
    /// IRQSTAT.SWGEN0 with the GSP stall vector, as the GSP does for any message it
    /// posts unasked (kgspService_TU102). Without linked queues nothing is sent.
    pub fn post_unsolicited(
        &mut self,
        mem: &GuestMemory,
        items: &[crate::events::Unsolicited],
    ) -> Vec<String> {
        use crate::events::Unsolicited;
        let mut notes = Vec::new();
        let Some(mut queues) = self.queues.take() else {
            notes.push(format!(
                "events: {} message(s) before the GSP queues exist; not sent",
                items.len()
            ));
            return notes;
        };
        let mut sent = 0;
        {
            let qm = QueueMemory::new(mem, &self.pages);
            for u in items {
                // B7: RM events only to a client that opted in to them.
                if let (Unsolicited::Event(..), Some(o)) = (u, self.unstable) {
                    if !o.events {
                        notes.push(format!("{}: not sent, the client did not opt in to events", u.name()));
                        continue;
                    }
                }
                let (r, len) = match u {
                    Unsolicited::Event(f, p) => {
                        (queues.send(&qm, &RpcHeader::event(*f, p.len()), p), p.len())
                    }
                    Unsolicited::Gmcapi(id, p) => (queues.send_gmcapi_request(&qm, *id, p), p.len()),
                };
                match r {
                    Ok(seq) => {
                        sent += 1;
                        if crate::profile::on() {
                            let (id, label) = match u {
                                Unsolicited::Event(f, _) => (*f, "rpc event"),
                                Unsolicited::Gmcapi(id, _) => (*id, "gmcapi request"),
                            };
                            crate::profile::record(
                                crate::profile::Key::Event(id),
                                std::time::Duration::ZERO,
                                len as u64,
                                None,
                                label,
                            );
                        }
                        notes.push(format!("tx seq {seq} {} ({len} bytes) [unsolicited]", u.name()));
                    }
                    Err(e) => notes.push(format!("{}: {e}", u.name())),
                }
            }
        }
        self.queues = Some(queues);
        if sent > 0 {
            self.gsp_swgen0 = true;
            self.events_posted = true;
            self.publish_gsp();
            let raised = if self.ctrl.display.enabled {
                crate::display::engine::ticker().raise_gsp()
            } else {
                let d = self.chip.data();
                let gsp = v::MC_ENGINE_IDX
                    .iter()
                    .find(|(n, _)| *n == "GSP")
                    .map(|&(_, i)| i);
                match d
                    .interrupts
                    .entries
                    .iter()
                    .find(|e| Some(e.mc_idx as u32) == gsp)
                {
                    Some(e) => {
                        self.intr.trigger(e.vector_stall);
                        true
                    }
                    None => false,
                }
            };
            notes.push(format!("events: {sent} sent, SWGEN0 set, GSP vector raised {raised}"));
        }
        notes
    }

    /// A Booter Load that resumes a PM suspend (B5, boot-exchange.md §5): the last
    /// GSP_SUSPEND carried PM_TRANSITION, the queues are kept, and the RMARGS the libos
    /// arguments name say IN_PM_TRANSITION (kernel_gsp.c:6192-6197).
    fn resuming(&self, mem: &GuestMemory) -> bool {
        let pm = self
            .suspended
            .is_some_and(|f| f & crate::gspboot::SUSPEND_PM_TRANSITION != 0);
        if !pm || self.queues.is_none() || self.transport != GspTransport::MsgqV2 {
            return false;
        }
        let Some(pa) = self.fw.libos_args_pa() else {
            return false;
        };
        let mut probe = Vec::new();
        Self::find_rmargs(mem, pa, &mut probe)
            .ok()
            .and_then(|r| crate::gspboot::resume_args(mem, r))
            .is_some_and(|(in_pm, _, _)| in_pm)
    }

    /// The resume: no relink (the kernel does not link again, "GSP-RM will restore queue
    /// state", kernel_gsp_tu102.c:464-466), the processor-suspended bit cleared, and
    /// GSP_RESUME_DONE (flags 0: no D3hot) as a GMCAPI request, which
    /// `kgspWaitForRmResumeDone` waits for (kernel_gsp.c:7135-7160) in place of GSP_INIT.
    fn resume(&mut self, mem: &GuestMemory, pa: u64) -> Vec<String> {
        let mut notes = Vec::new();
        let flags = self.suspended.take().unwrap_or(0);
        let m0 = self.fw.read32(GSP_MAILBOX0).unwrap_or(0);
        self.fw.write32(GSP_MAILBOX0, m0 & !GSP_PROCESSOR_SUSPENDED, mem);
        let args = self
            .fw
            .libos_args_pa()
            .and_then(|l| Self::find_rmargs(mem, l, &mut Vec::new()).ok())
            .and_then(|r| crate::gspboot::resume_args(mem, r));
        notes.push(format!(
            "resume: booter load argument {pa:#x}, suspend flags {flags:#x}, RMARGS IN_PM_TRANSITION/oldLevel/flags {args:?}; queues kept, no relink"
        ));
        notes.extend(self.post_unsolicited(
            mem,
            &[crate::events::Unsolicited::Gmcapi(
                crate::events::GMCAPI_GSP_RESUME_DONE,
                crate::events::resume_done(false),
            )],
        ));
        notes
    }

    /// The 615 operational-event import for an RC the device raised: one GOE record
    /// (gspmem.rs) and its wake-up into `items`. Nothing while the guest has no ring bound.
    /// Every RC the device raises passes here once, next to its one journal record (rc.rs).
    fn goe_rc(
        &mut self,
        mem: &GuestMemory,
        xid: u32,
        text: &str,
        items: &mut Vec<crate::events::Unsolicited>,
    ) -> Vec<String> {
        if !self.gspmem.has_goe_bind() {
            return Vec::new();
        }
        let ev = crate::gspmem::OpEvent::rc(xid, self.ctrl.channels.now_ns() / 1000, text.to_string());
        let (wake, notes) = self.gspmem.produce(mem, &ev);
        for (c, e) in wake {
            items.push(crate::events::Unsolicited::Event(
                crate::events::EV_POST_EVENT,
                crate::events::post_event(c, e),
            ));
        }
        notes
    }

    /// `CARAXES_RC_SELFTEST=<seconds>` (rc.rs `RcState::selftest`): a SIMULATED RC record of
    /// no channel every so often, once the guest can take it (the GSP queues exist and, on
    /// a 615 guest, the operational-event import is bound). It goes where a device RC goes:
    /// one journal record, OS_ERROR_LOG when the guest logs RCs (chid invalid, so no
    /// channel is touched and no RC_TRIGGERED is sent), and on 615 one operational-event
    /// record.
    fn rc_selftest(&mut self, mem: &GuestMemory) -> Vec<String> {
        let ready = self.queues.is_some()
            && (self.transport.guest_abi() != 615 || self.gspmem.has_goe_bind());
        if !ready {
            return Vec::new();
        }
        let Some(i) = self.ctrl.dstate.rc.selftest.as_mut().and_then(|s| s.due()) else {
            return Vec::new();
        };
        let mut items = Vec::new();
        let mut notes = Vec::new();
        {
            let text = format!("Caraxes: SIMULATED RC {i} (CARAXES_RC_SELFTEST, no channel)");
            self.ctrl.dstate.rc.record(None, 0, text.clone());
            notes.push(format!("rc self-test: {text} journalled [synthesized]"));
            if self.registry.log_on_rc {
                items.push(crate::events::Unsolicited::Event(
                    crate::events::EV_OS_ERROR_LOG,
                    crate::events::os_error_log(0, 0, u32::MAX, &text),
                ));
            }
            let n = self.goe_rc(mem, 0, &text, &mut items);
            notes.extend(n);
        }
        if !items.is_empty() {
            notes.extend(self.post_unsolicited(mem, &items));
        }
        notes
    }

    /// The RCs the category D models raised (rc.rs: a fault UVM reported, the RC watchdog;
    /// journalled there) go to the guest on the same path as a host mirror's error:
    /// OS_ERROR_LOG when the guest logs RCs, then RC_TRIGGERED in the guest ABI's layout,
    /// and on 615 an operational-event record.
    fn post_model_rcs(&mut self, mem: &GuestMemory) -> Vec<String> {
        if self.ctrl.dstate.rc.pending.is_empty() {
            return Vec::new();
        }
        let gm = crate::channel::GpuMem { fb: &mut self.fb, sys: mem };
        let rcs = crate::rc::take(&mut self.ctrl, &gm);
        let layout = crate::events::rc_layout(self.guest_abi());
        let mut items = Vec::new();
        let mut notes = Vec::new();
        for r in rcs {
            notes.push(format!("chid {}: RC Xid {} from the D models: {} [guest channel]", r.chid, r.xid, r.text));
            if self.registry.log_on_rc {
                items.push(crate::events::Unsolicited::Event(
                    crate::events::EV_OS_ERROR_LOG,
                    crate::events::os_error_log(r.xid, 0, r.chid, &r.text),
                ));
            }
            items.push(crate::events::Unsolicited::Event(
                crate::events::EV_RC_TRIGGERED,
                crate::events::rc_triggered(layout, r.engine_type, r.chid, r.xid),
            ));
            let n = self.goe_rc(mem, r.xid, &r.text, &mut items);
            notes.extend(n);
        }
        if !items.is_empty() {
            notes.extend(self.post_unsolicited(mem, &items));
        }
        notes
    }

    /// Look at the error notifiers of the guest's channels that run on host mirrors
    /// (events.rs): a write the host RM made there (it is the guest's own page, the
    /// mirror channel's `hObjectError`) becomes OS_ERROR_LOG and RC_TRIGGERED for that
    /// guest channel, once per channel. Runs when the host RC counter moved (a wake-up
    /// only: that subscription is host-global and never a source, events.rs) and at most
    /// every 100 ms otherwise when `periodic`.
    fn scan_channel_errors(&mut self, mem: &GuestMemory, periodic: bool) -> Vec<String> {
        // `CARAXES_GOE_SELFTEST`: a SIMULATED operational event for the guest probe
        // (gspmem.rs `SelfTest`, caraxes/tools/goe-probe.sh).
        let mut goe_notes = Vec::new();
        if let Some(n) = self.gspmem.selftest_due() {
            let ev = crate::gspmem::OpEvent::selftest(n, self.ctrl.channels.now_ns() / 1000);
            let (wake, n) = self.gspmem.produce(mem, &ev);
            goe_notes.extend(n);
            let items: Vec<_> = wake
                .into_iter()
                .map(|(c, e)| {
                    crate::events::Unsolicited::Event(
                        crate::events::EV_POST_EVENT,
                        crate::events::post_event(c, e),
                    )
                })
                .collect();
            if !items.is_empty() {
                goe_notes.extend(self.post_unsolicited(mem, &items));
            }
        }
        goe_notes.extend(self.rc_selftest(mem));
        let mut notes = self.scan_channel_errors_inner(mem, periodic);
        goe_notes.append(&mut notes);
        // Software channels the guest enabled again run their held doorbells (rc.rs, the
        // scheduling flags; ctrl.rs `replay_held`).
        if !self.ctrl.dstate.rc.held.is_empty() {
            let mut gm = crate::channel::GpuMem { fb: &mut self.fb, sys: mem };
            goe_notes.extend(self.ctrl.replay_held_beside_clock(&mut gm));
        }
        goe_notes
    }

    /// Hung graphics work of the guest (mirror.rs `guard_graphics`), and the errors the host
    /// wrote into the device's own notifier pages: the guest gets both without a trapped
    /// access or a display tick. On its own clock (main.rs).
    pub fn guard_graphics(&mut self, mem: &GuestMemory) -> Vec<String> {
        let mut notes = self.ctrl.guard_graphics();
        notes.extend(self.scan_channel_errors(mem, true));
        notes
    }

    fn scan_channel_errors_inner(&mut self, mem: &GuestMemory, periodic: bool) -> Vec<String> {
        // The category D models' RCs (rc.rs: watchdog timeout, non-replayable fault reports)
        // go out first; the channel scan runs when there are none.
        let model_rcs = self.post_model_rcs(mem);
        if !model_rcs.is_empty() {
            return model_rcs;
        }
        let rc = self
            .exec
            .as_ref()
            .map_or(0, |(_, s)| s.rc_events.load(std::sync::atomic::Ordering::Relaxed));
        let due = periodic
            && self
                .rc_scan
                .1
                .is_none_or(|t| t.elapsed() >= std::time::Duration::from_millis(100));
        if rc == self.rc_scan.0 && !due {
            return Vec::new();
        }
        self.rc_scan = (rc, Some(std::time::Instant::now()));
        let layout = crate::events::rc_layout(self.guest_abi());
        let mut items = Vec::new();
        let mut notes = Vec::new();
        let mut live = std::collections::BTreeSet::new();
        // Where each mirrored channel's RC shows: the device's own host notifier page (every
        // graphics channel, and where the guest's could not be mirrored, mirror.rs
        // `rc_notifier`), else the guest's notifier.
        let mirror = self.ctrl.mirror.as_ref();
        let chans: Vec<_> = self
            .ctrl
            .channels
            .channels()
            .filter(|c| c.mirrored)
            .filter_map(|c| {
                let host = mirror.and_then(|m| m.rc_notifier(c.chid));
                (host.is_some() || c.error_notifier.is_some()).then_some((
                    c.h_client,
                    c.h_object,
                    c.chid,
                    c.engine_type,
                    c.error_notifier,
                    host,
                    c.stopped,
                ))
            })
            .collect();
        for (hc, ho, chid, eng, t, host, stopped) in chans {
            live.insert((hc, ho));
            let mut now = [0u8; crate::events::NOTIFIER_SIZE];
            let mut gm = crate::channel::GpuMem {
                fb: &mut self.fb,
                sys: mem,
            };
            match (host, t) {
                (Some(h), _) => now = h,
                (None, Some(t)) if gm.read(t, &mut now) => {}
                _ => continue,
            }
            let w = self
                .watch
                .entry((hc, ho))
                .or_insert(crate::events::ChannelWatch {
                    // The device's own page starts empty.
                    baseline: if host.is_some() { Default::default() } else { now },
                    raised: false,
                });
            if let Some((xid, info16)) = crate::events::notifier_error(w, &now) {
                if stopped && xid == crate::gspmem::XID_PREEMPTIVE_REMOVAL {
                    // The guest kernel's own notice after its STOP_CHANNEL: the new baseline.
                    w.raised = false;
                    w.baseline = now;
                    notes.push(format!(
                        "chid {chid}: PREEMPTIVE_REMOVAL after the guest's STOP_CHANNEL, the kernel's own stop notice: no RC [guest channel]"
                    ));
                    continue;
                }
                // The guest's application reads the error in its own notifier.
                if let (Some(_), Some(t)) = (host, t) {
                    crate::events::write_notifier(&mut gm, t, &now);
                }
                let text = format!(
                    "Caraxes: channel {chid} (engine type {eng:#x}) error, info16 {info16:#x} (host mirror)"
                );
                notes.push(format!(
                    "chid {chid}: error notifier written (exceptType {xid}, info16 {info16:#x}){}: OS_ERROR_LOG and RC_TRIGGERED to the guest [guest channel, host mirror]",
                    if host.is_some() { " on the device's host notifier page" } else { "" }
                ));
                if xid == crate::gspmem::XID_GR_EXCEPTION {
                    notes.extend(self.ctrl.gr_exception_postmortem(&gm, chid));
                }
                // Any RC of a GR channel (the Xid 109 CTX SWITCH TIMEOUT above all): the push
                // the host fetched last, in the device log (preempt.rs step 0).
                let gr0 = crate::ver::common::lookup(crate::ver::common::NV2080_ENGINE_TYPES, "GR0")
                    .unwrap_or(1);
                if eng == gr0 {
                    if let Some(line) = self.ctrl.gr_rc_push_note(&gm, chid, xid) {
                        crate::guest_log!("{line}");
                        notes.push(line);
                    }
                    // GPGet-1 is often the trailing semaphore rather than the work that
                    // faulted.  On an MMU fault, retain a bounded history of graphics state
                    // and MME draws; this runs only after the host has already RC'd the TSG.
                    if xid == crate::gspmem::XID_MMU_FAULT {
                        for line in self.ctrl.gr_rc_history_notes(&gm, chid, xid) {
                            crate::guest_log!("{line}");
                            notes.push(line);
                        }
                        if let Some(mirror) = self.ctrl.mirror.as_ref() {
                            for line in mirror.gr_capture_notes(&gm, chid) {
                                crate::guest_log!("{line}");
                                notes.push(line);
                            }
                        }
                    }
                }
                // RmLogonRC = 0: no Xid line (gspboot.rs, B3).
                if self.registry.log_on_rc {
                    items.push(crate::events::Unsolicited::Event(
                        crate::events::EV_OS_ERROR_LOG,
                        crate::events::os_error_log(xid, 0, chid, &text),
                    ));
                }
                items.push(crate::events::Unsolicited::Event(
                    crate::events::EV_RC_TRIGGERED,
                    crate::events::rc_triggered(layout, eng, chid, xid),
                ));
                // The device's RC journal (rc.rs) and the channel's fault record
                // (public.rs): an MMU fault's details are the host's record of the
                // channel's own mirror (a read of the device's own host channel, NV906F
                // GET_MMU_FAULT_INFO). The host keeps the record on the TSG member that
                // faulted: an empty one is looked up on the other members of the TSG.
                let fault = (xid == crate::gspmem::XID_MMU_FAULT)
                    .then(|| self.ctrl.mirror.as_ref().and_then(|m| m.mmu_fault_info_in_tsg(chid)))
                    .flatten();
                if let Some(f) = &fault {
                    notes.push(if f.from == chid {
                        format!(
                            "chid {chid}: GET_MMU_FAULT_INFO on its own host mirror channel: status {:#x} [host read]",
                            f.status
                        )
                    } else {
                        format!(
                            "chid {chid}: GET_MMU_FAULT_INFO on its own host mirror channel: status {:#x}, no fault recorded; the record of TSG member chid {} is used (status {:#x}) [host read]",
                            f.own_status, f.from, f.status
                        )
                    });
                }
                // The fault page against the guest's tables and the shadow (run P18: was the
                // page unmapped by the guest, refused, or held by the host?).
                if let (Some(f), Some(m)) = (&fault, self.ctrl.mirror.as_mut()) {
                    if f.status == 0 {
                        let line = m.fault_diagnostic(&*gm.fb, chid, &f.record);
                        // The members of a TSG without a record of their own say nothing.
                        if let Some(l) = line.as_ref().filter(|_| f.record.iter().any(|b| *b != 0)) {
                            crate::guest_log!("mirror: {l}");
                        }
                        notes.extend(line);
                    }
                }
                if let Some(f) = fault.filter(|f| f.status == 0) {
                    self.ctrl.guest_attrs.set_fault((hc, ho), f.record);
                }
                self.ctrl.dstate.rc.record(Some(chid), xid, text.clone());
                // The 615 operational-event import: a GOE record and its wake-up.
                let n = self.goe_rc(mem, xid, &text, &mut items);
                notes.extend(n);
            }
        }
        self.watch.retain(|k, _| live.contains(k));
        if !items.is_empty() {
            notes.extend(self.post_unsolicited(mem, &items));
        }
        notes
    }

    /// A kick the display kick page's reactor found (display/chan_page.rs): what the
    /// trapped `PUT` write did (the walk reads the pushbuffer through the BAR2 memfd, so no
    /// owed flush needs settling first, bar2area.rs `DeferredFlush`).
    pub fn display_kick_from_page(
        &mut self,
        mem: &GuestMemory,
        base: u64,
        put: u32,
    ) -> (Option<u32>, Vec<String>) {
        match self.ctrl.display.page_kick(base, put, mem, &mut self.fb) {
            Some((get, notes)) => (Some(get), notes),
            None => (None, Vec::new()),
        }
    }

    /// A BAR0 write to the display (display/mod.rs).
    pub fn display_write32(&mut self, off: u64, v: u32, mem: &GuestMemory) -> Option<Vec<String>> {
        if off == GSP_IRQSCLR && v & GSP_SWGEN0 != 0 {
            // The kernel clears SWGEN0 before it reads the queue; the falcon model sees
            // the write too.
            self.gsp_swgen0 = false;
            return None;
        }
        self.ctrl.display.write32(off, v, mem, &mut self.fb)
    }

    /// Act on a host-side connector command (display/mod.rs `connector_command`): post
    /// one `POST_EVENT` (0x1003, `rpc_post_event_v17_00`) per registered hotplug event.
    fn post_display_command(&mut self, mem: &GuestMemory) {
        let Some(cmd) = crate::display::engine::ticker().take_command() else {
            return;
        };
        // `channels`: every channel whose USERD shows GPGet behind GPPut, for a stall seen
        // from outside (what the guest's work waits on); the guest is not involved.
        if cmd.trim() == "channels" {
            let gm = crate::channel::GpuMem {
                fb: &mut self.fb,
                sys: mem,
            };
            let mut lines = Vec::new();
            for c in self.ctrl.channels.channels() {
                let Some(u) = c.userd else { continue };
                let at = |o: u64| match u {
                    crate::fb::Target::Fb(pa) => Some(crate::fb::Target::Fb(pa + o)),
                    crate::fb::Target::Sys(pa) => Some(crate::fb::Target::Sys(pa + o)),
                    _ => None,
                };
                let get = at(0x88).and_then(|t| gm.read_u32(t));
                let put = at(0x8C).and_then(|t| gm.read_u32(t));
                if get != put {
                    lines.push(format!(
                        "chid {} engine {:#x} {}: GPGet {} GPPut {}",
                        c.chid,
                        c.engine_type,
                        if c.mirrored { "mirrored" } else { "software" },
                        get.map_or("?".into(), |v| v.to_string()),
                        put.map_or("?".into(), |v| v.to_string())
                    ));
                }
            }
            self.ctrl.display.notes.push(format!(
                "channels: {} with GPGet behind GPPut (USERD 0x88/0x8C){}{}",
                lines.len(),
                if lines.is_empty() { "" } else { ": " },
                lines.join("; ")
            ));
            return;
        }
        // `dump [path]`: window 0's scanout as a PNG (display/dump.rs), no event; `dump auto`
        // and `dump off`: after new latches, at most one per 3 s (display/mod.rs).
        if let Some(rest) = cmd.trim().strip_prefix("dump") {
            let dir = crate::display::engine::ticker().control_dir().unwrap_or_default();
            match rest.trim() {
                "auto" => {
                    self.ctrl.display.auto_dump = Some(crate::display::AutoDump::new(dir.clone()));
                    self.ctrl.display.notes.push(format!(
                        "display: auto dump on: window 0's scanout after new latches, at most one per 3 s, {}/scanout-auto-<0..9>.png",
                        dir.display()
                    ));
                    return;
                }
                "off" => {
                    if let Some(mut a) = self.ctrl.display.auto_dump.take() {
                        a.join();
                    }
                    self.ctrl.display.notes.push("display: auto dump off".into());
                    return;
                }
                _ => {}
            }
            let path = match rest.trim() {
                "" => crate::display::engine::ticker()
                    .control_dir()
                    .unwrap_or_default()
                    .join(format!("scanout-{}.png", self.ctrl.channels.now_ns() / 1_000_000)),
                p => std::path::PathBuf::from(p),
            };
            let note = match self.ctrl.display.dump_window(0, &self.fb, mem, &path) {
                Ok(n) => n,
                Err(e) => format!("display: dump refused: {e}"),
            };
            self.ctrl.display.notes.push(note);
            return;
        }
        let events = self.ctrl.display.connector_command(&cmd);
        let Some(mut queues) = self.queues.take() else {
            self.ctrl
                .display
                .notes
                .push("display: connector command before the GSP queues exist; no event".into());
            return;
        };
        let mut sent = 0;
        {
            let qm = QueueMemory::new(mem, &self.pages);
            for p in &events {
                match queues.send(&qm, &RpcHeader::event(POST_EVENT, p.len()), p) {
                    Ok(seq) => {
                        sent += 1;
                        self.ctrl
                            .display
                            .notes
                            .push(format!("display: tx seq {seq} event POST_EVENT HOTPLUG"));
                    }
                    Err(e) => self
                        .ctrl
                        .display
                        .notes
                        .push(format!("display: POST_EVENT: {e}")),
                }
            }
        }
        self.queues = Some(queues);
        if sent > 0 {
            self.gsp_swgen0 = true;
            self.publish_gsp();
            crate::display::engine::ticker().raise_gsp();
        }
    }

    /// True once when the interrupt tree asserted; the device then signals MSI.
    pub fn take_msi(&mut self) -> bool {
        self.intr.take_msi()
    }

    /// What the FB store and the mirror did, for the exit summary.
    pub fn exec_summary(&self) -> Vec<String> {
        let mut s = Vec::new();
        if let Some(st) = self.fb.vram_stats() {
            s.push(format!(
                "vram store: {} window map(s), {} refused, {} eviction(s), {} stall(s) without any window, {} access(es) failed closed, {} window(s) held; {} read(s) of {} bytes, {} write(s) of {} bytes; BAR2 windows: {} map(s), {} eviction(s), {} refused by the host (BAR1 floor), {} access(es) in the back-off after a refusal, {} access(es) served, {} held",
                st.maps, st.map_failures, st.evictions, st.stalls, st.failed, st.held, st.reads, st.bytes_read, st.writes, st.bytes_written,
                st.bar2_maps, st.bar2_evictions, st.bar2_refused, st.bar2_backoff, st.bar2_served, st.bar2_held
            ));
            s.push(format!(
                "vram store reads by caller: {}",
                crate::fb::vram_reads_by_why()
                    .iter()
                    .map(|(n, c, b)| format!("{n} {c} read(s) of {b} bytes"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            s.push(format!(
                "vram store window maps by caller: {}",
                crate::fb::vram_maps_by_why()
                    .iter()
                    .map(|(n, c)| format!("{n} {c}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if self.fb.private_refused() > 0 {
            s.push(format!(
                "guest BAR/PRAMIN accesses refused at the device's private pages: {}",
                self.fb.private_refused()
            ));
        }
        let (h, m, f) = self.fb.bar_tlb_stats.get();
        s.push(format!(
            "bar tlb: {h} hit(s), {m} walk(s), {f} flush(es) by a table write (docs/caraxes/mapping.md §3)"
        ));
        let (h, m, f) = self.fb.exec_tlb_stats();
        s.push(format!(
            "executor tlb: {h} page hit(s), {m} unit walk(s), {f} page directory flush(es) by a table write or an invalidate (docs/caraxes/execution.md §9.7)"
        ));
        if let Some(a) = self.fb.bar2_area() {
            s.push(a.summary());
        }
        if let Some(m) = &self.ctrl.mirror {
            s.push(m.summary());
            s.extend(m.uvm_line());
            s.extend(self.ctrl.late_work_line());
            s.push(m.preemption_summary());
            s.push(m.zcull_summary());
        }
        if let Some(p) = self.ctrl.channels.preemption_summary() {
            s.push(p);
        }
        s.extend(self.fb.store_summary());
        if let Some(z) = self.ctrl.channels.zcull_summary() {
            s.push(z);
        }
        if let Some(p) = &self.ctrl.channels.tokens {
            s.push(p.summary());
        }
        if self.ctrl.mirror.is_some() || self.ctrl.channels.tokens.is_some() {
            s.push(self.ctrl.routing.summary());
        }
        if self.ctrl.display.enabled {
            let e = self.ctrl.display.eng();
            s.push(e.summary());
            s.extend(e.recent_lines());
        }
        s
    }

    /// Root page directory for a trapped BAR access: BAR3 is the BAR2 aperture
    /// rooted at `bar2PdeBase`, BAR1 at `bar1PdeBase`: in the reservation's carve-out
    /// when there is one, else in the non-WPR heap.
    fn bar_root(&self, bar: u32) -> Option<u64> {
        if let Some((bar2, bar1)) = self.layout.bar_roots() {
            return match bar {
                3 => Some(bar2),
                1 => Some(bar1),
                _ => None,
            };
        }
        let heap = self.wpr.as_ref()?.non_wpr_heap_offset;
        match bar {
            3 => Some(heap),
            1 => Some(heap + 0x1000),
            _ => None,
        }
    }

    /// A new GSP-RM hands out empty page directories for BAR1 and BAR2: what the previous
    /// driver left there points to page tables it has freed. nova-core takes a valid entry as
    /// its own (Linux 7.4 nova-core/mm/vmm.rs), so its BAR1 mappings after a re-probe would
    /// go through those.
    fn clear_bar_roots(&mut self) {
        for bar in [1, 3] {
            if let Some(root) = self.bar_root(bar) {
                self.fb.write(root, &[0; 0x1000]);
            }
        }
    }

    /// The work of a flush point (bar2area.rs `Point`: a flush, the MMU invalidate, the GSP
    /// command-queue doorbell, a doorbell or the clock settling an owed flush): the BAR2
    /// memfd sync, then the BAR1 pool's untracked pages. It settles an owed flush.
    fn flush_point(&mut self, mem: &GuestMemory, point: crate::bar2area::Point) {
        let root = self.bar_root(3);
        let t0 = std::time::Instant::now();
        self.fb.bar2_flush_begins();
        if self.fb.bar2_sync(root, Some(mem)) {
            let ns = t0.elapsed().as_nanos() as u64;
            if let Some(a) = self.fb.bar2_area_mut() {
                a.count_point(point, ns);
            }
        }
        crate::dlock::work("flush point", "BAR2 full sync".into(), t0.elapsed());
        let t1 = std::time::Instant::now();
        // The GSP command queue and an invalidate start no engine of the host card, unless
        // its MMU walks the guest's own tables; an RPC that does start one merges before it
        // runs (`service_queues`; docs/vfio/bar1-pool.md §18).
        let paced = match point {
            crate::bar2area::Point::GspQueueHead => true,
            crate::bar2area::Point::MmuInvalidate => {
                !self.ctrl.mirror.as_ref().is_some_and(|m| m.walks_guest_tables())
            }
            _ => false,
        };
        if paced {
            crate::bar1pool::sync_untracked_paced(&mut self.fb);
        } else {
            crate::bar1pool::sync_untracked(&mut self.fb);
        }
        crate::dlock::work("flush point", "BAR1 replica merges".into(), t1.elapsed());
        self.fb.bar2_flush_settled(point.settle());
    }

    /// Settle a deferred flush if its sync is owed (a doorbell, the flush clock); returns
    /// whether one was.
    pub fn settle_deferred_flush(
        &mut self,
        mem: &GuestMemory,
        cause: crate::bar2area::Settle,
    ) -> bool {
        let owed = match cause {
            crate::bar2area::Settle::Doorbell => self.fb.bar2_flush_told(),
            _ => self.fb.bar2_flush_pending(),
        };
        if !owed {
            return false;
        }
        self.flush_point(mem, crate::bar2area::Point::of(cause));
        true
    }

    /// A write of `NV_UFLUSH_FB_FLUSH` with PENDING (bar2area.rs `Point::FbFlush`): with the
    /// BAR2 memfd, what the guest wrote through BAR2 must reach the GPU. As a flush read, it
    /// marks the sync owed when flushes defer (the next hand-over or the flush clock settles
    /// it), else syncs now.
    fn fb_flush(&mut self, mem: &GuestMemory) -> Option<String> {
        if self.fb.bar2_area_mut()?.defer_fb_flush() {
            return Some("fb flush: BAR2 memfd sync owed (settled at the next hand-over)".into());
        }
        self.flush_point(mem, crate::bar2area::Point::FbFlush);
        Some("fb flush: BAR2 memfd synced".into())
    }

    /// A trapped BAR1/BAR3 access: walk the guest's page tables in the fake FB.
    pub fn bar_access(
        &mut self,
        mem: &GuestMemory,
        bar: u32,
        offset: u64,
        data: &mut [u8],
        write: bool,
    ) -> String {
        let Some(root) = self.bar_root(bar) else {
            if !write {
                data.fill(0);
            }
            return "no root yet".into();
        };
        if bar == 3 && self.fb.bar2_area().is_some() {
            // With the BAR2 memfd only the trapped pages reach here: the guest RM's flush
            // read (kbusFlushSingle_GV100), its point for "BAR2 writes visible to the GPU".
            // By default it only marks the sync owed; the next hand-over settles it
            // (bar2area.rs `DeferredFlush`, docs/caraxes/display-pacing.md).
            self.fb.bar2_note_trapped();
            if !self.fb.bar2_defer_flush() {
                self.flush_point(mem, crate::bar2area::Point::FlushRead);
            }
        }
        let held = if write && bar == 1 {
            self.gp_put_barrier(mem, root, offset, data.len())
        } else {
            String::new()
        };
        let refused = self.fb.private_refused();
        let t = self.fb.bar_access(mem, root, offset, data, write);
        if let (Target::Fb(pa), true) = (t, self.fb.private_refused() != refused) {
            private_refused_line(refused + 1, pa);
            return format!("fb {pa:#x} REFUSED: the device's private pages");
        }
        if bar == 3 {
            if let Some(a) = self.fb.bar2_area_mut() {
                a.note_trapped_access(offset, data.len(), write);
            }
            if !write {
                self.publish_flush_page(offset, t);
            }
        }
        match t {
            Target::Fb(pa) => format!("fb {pa:#x}{held}"),
            Target::Sys(pa) => format!("sys {pa:#x}"),
            Target::Sparse => "sparse".into(),
            Target::Unmapped { level } => {
                self.bar_faults += 1;
                format!("UNMAPPED (level {level})")
            }
        }
    }

    /// A locked read of a trapped BAR2 page (the flush page, with the BAR2 memfd and deferred
    /// flush reads): its bytes are published so the next reads are answered without the
    /// device lock (fastread.rs). Nothing when the page is published already, the flush reads
    /// sync at once, or the page is not in the FB.
    fn publish_flush_page(&mut self, offset: u64, t: Target) {
        let Some(defer) = self.fb.bar2_area().and_then(|a| a.deferred_flush()) else {
            return;
        };
        self.fast.note_locked_flush();
        let Target::Fb(pa) = t else { return };
        let page = offset & !0xFFF;
        if self.fast.flush_published(page) {
            return;
        }
        let mut bytes = vec![0u8; 4096];
        self.fb.read(pa & !0xFFF, &mut bytes);
        self.fast.publish_flush(page, pa >> 12, bytes, defer);
    }

    /// The ordering rule of the doorbell (mirror.rs `gr_shadow_doorbell`) for the store
    /// that really starts the work: a guest GPPut store into a mirrored channel's USERD
    /// reaches the host channel's USERD at once, and a loaded host channel may fetch it
    /// before the doorbell. So the store waits until the shadow worker applied every plan
    /// submitted so far (display-e.md §9). With `CARAXES_ALLOC_LAZY=1` the invalidates
    /// before the store may not even be planned yet, so the store plans them first
    /// (docs/caraxes/bar1-pool.md §9). Returns the trace's note, empty when it did not wait.
    /// One `[diagnostic]` line for a KMD runlist update (control 0x20801111, kmdrunlist.rs):
    /// what the request names and lists, and which enabled mirror TSGs of the queue's engine
    /// the list leaves out, with their unfetched work as the guest's USERD shows it. Read
    /// only: the control stays an acknowledgement and nothing reaches the host.
    fn kmd_runlist_note(&mut self, mem: &GuestMemory, h_client: u32, params: &[u8]) -> String {
        use crate::kmdrunlist::{self as k, Listed};
        /// TSGs named per line beyond the list itself.
        const MAX_ABSENT: usize = 16;
        let Some(r) = k::Request::decode(params) else {
            return format!(
                "kmd runlist: {} parameter bytes, expected {} [diagnostic]",
                params.len(),
                k::PARAMS_SIZE
            );
        };
        let queue = self.kmd_queues.get(&(h_client, r.h_queue)).copied();
        let engine = queue.map(|q| q[0]);
        let mut s = format!(
            "kmd runlist: queue {:#x} ({}) number {} flags {:?} value {:#x}; memory {:#x}, {} entries, list of {} at {:#x}",
            r.h_queue,
            queue.map_or("allocation not seen".to_string(), |q| format!(
                "engine {:#x}, alloc words {:#x} {:#x}",
                q[0], q[1], q[2]
            )),
            r.number,
            r.flags,
            r.value,
            r.h_memory,
            r.entry_count,
            r.list_len,
            r.list_offset
        );
        let Some(m) = self.gspmem.memories.get(&(h_client, r.h_memory)) else {
            s.push_str(": the memory is not registered [diagnostic]");
            return s;
        };
        let d = k::decode_list(&r, m.length, |off, buf| {
            crate::gspmem::read_registered(mem, m, off, buf)
        });
        if let Some(e) = d.error {
            s.push_str(&format!(": {e} ({:#x} bytes) [diagnostic]", m.length));
            return s;
        }
        if d.capped {
            s.push_str(&format!(" (capped at {})", k::MAX_LIST));
        }
        if d.truncated {
            s.push_str(&format!(" (truncated: the list leaves the {:#x}-byte memory)", m.length));
        }
        let reg = &self.ctrl.channels;
        let mirror = self.ctrl.mirror.as_ref();
        let chids_of = |key: (u32, u32)| -> Vec<u32> {
            reg.channels()
                .filter(|c| (c.h_client, c.h_parent) == key)
                .map(|c| c.chid)
                .collect()
        };
        let mut listed_tsgs: BTreeSet<(u32, u32)> = BTreeSet::new();
        s.push_str(": [");
        for (i, l) in d.listed.iter().enumerate() {
            if i > 0 {
                s.push_str("; ");
            }
            let e = match l {
                Listed::Entry(e) => e,
                Listed::OutOfTable(index) => {
                    s.push_str(&format!("#{index} outside the table"));
                    continue;
                }
            };
            let key = (e.h_client, e.handle);
            let (what, tsg) = if let Some((_, eng)) = reg.tsg(key) {
                (format!("tsg engine {eng:#x} chids {:?}", chids_of(key)), Some(key))
            } else if let Some(c) = reg.channels().find(|c| (c.h_client, c.h_object) == key) {
                (format!("channel chid {} of tsg {:#x}", c.chid, c.h_parent), Some((c.h_client, c.h_parent)))
            } else {
                ("unknown handle".to_string(), None)
            };
            let host = tsg
                .and_then(|t| mirror.and_then(|m| m.host_tsg_of(reg, t)))
                .map_or("no host TSG".to_string(), |h| format!("host TSG {h:#x}"));
            if let Some(t) = tsg {
                listed_tsgs.insert(t);
            }
            s.push_str(&format!(
                "#{} {:#x}/{:#x} {what}, {host}{}{} raw {:02x?}",
                e.index,
                e.h_client,
                e.handle,
                e.timeslice_us.map_or(String::new(), |t| format!(", timeslice {t} us")),
                e.ctx_value.map_or(String::new(), |v| format!(", ctx value {v}")),
                e.raw
            ));
        }
        s.push(']');
        // Enabled mirror TSGs of the queue's engine the list leaves out.
        let rc = &self.ctrl.dstate.rc;
        #[allow(clippy::type_complexity)]
        let mut absent: BTreeMap<(u32, u32), Vec<(u32, Option<Target>)>> = BTreeMap::new();
        for c in reg.channels().filter(|c| c.mirrored && !c.stopped) {
            let key = (c.h_client, c.h_parent);
            let Some((_, eng)) = reg.tsg(key) else { continue };
            if engine.is_some_and(|e| e != eng) || listed_tsgs.contains(&key) || !rc.channel_enabled(reg, c) {
                continue;
            }
            absent.entry(key).or_default().push((c.chid, c.userd));
        }
        let gm = crate::channel::GpuMem { fb: &mut self.fb, sys: mem };
        let (mut pending, mut named) = (0usize, 0usize);
        s.push_str(&format!(
            "; enabled mirror TSGs of {} not in the list: {}",
            engine.map_or("any engine (queue engine unknown)".to_string(), |e| format!("engine {e:#x}")),
            absent.len()
        ));
        for (key, chans) in &absent {
            let mut work = Vec::new();
            for (chid, userd) in chans {
                let word = |o: u64| match userd {
                    Some(Target::Fb(pa)) => gm.read_u32(Target::Fb(pa + o)),
                    Some(Target::Sys(pa)) => gm.read_u32(Target::Sys(pa + o)),
                    _ => None,
                };
                // USERD GPGet 0x88 and GPPut 0x8C (clc46f.h:61-62), the guest's page.
                if let (Some(g), Some(p)) = (word(0x88), word(0x8C)) {
                    if g != p {
                        work.push(format!("chid {chid} GPGet {g} GPPut {p}"));
                    }
                }
            }
            if !work.is_empty() {
                pending += 1;
            }
            if named < MAX_ABSENT {
                named += 1;
                s.push_str(&format!(
                    " {:#x}/{:#x}{}",
                    key.0,
                    key.1,
                    if work.is_empty() { " (idle)".to_string() } else { format!(" (PENDING: {})", work.join(", ")) }
                ));
            }
        }
        if absent.len() > named {
            s.push_str(&format!(" and {} more", absent.len() - named));
        }
        s.push_str(&format!("; {pending} of them with unfetched work [diagnostic]"));
        s
    }

    fn gp_put_barrier(&mut self, mem: &GuestMemory, root: u64, va: u64, len: usize) -> String {
        let Some(m) = self.ctrl.mirror.as_ref() else {
            return String::new();
        };
        if !m.plans_pending() {
            return String::new();
        }
        let Target::Fb(pa) = self.fb.bar_translate(root, va) else {
            return String::new();
        };
        if !stores_gp_put(&m.mirrored_userds(&self.ctrl.channels), pa, len) {
            return String::new();
        }
        let t0 = std::time::Instant::now();
        let reg = &self.ctrl.channels;
        if let Some(m) = self.ctrl.mirror.as_mut() {
            // Only the plans of the store's own shadow root (invgate.rs): another root's
            // walk in the worker does not hold this store.
            let root = m.gp_put_root(reg, pa, len);
            let mut gm = crate::channel::GpuMem {
                fb: &mut self.fb,
                sys: mem,
            };
            m.plans_barrier(reg, &mut gm, root);
        }
        format!(
            " ({GP_PUT_HELD} {} us until the shadow worker applied its plans)",
            t0.elapsed().as_micros()
        )
    }

    /// Match normal RPC diagnostics to the device's trace sink. This is a construction-time
    /// choice: a trace stopped later by the disk-space guard may still format diagnostics.
    pub(crate) fn set_rpc_diagnostics(&mut self, on: bool) {
        self.ctrl.rpc_diagnostics = on;
        // The event thread's lines go to the trace only.
        if let Some((_, shared)) = &self.exec {
            shared.notes_off.store(!on, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Give the device a host RM connection for the forwardable RPCs.
    pub fn with_host(mut self, host: Box<dyn HostRm>) -> Self {
        let diagnostics = self.ctrl.rpc_diagnostics;
        self.ctrl = Dispatcher::new(self.chip.data(), &self.identity, Some(host))
            .with_layout(self.layout);
        self.set_rpc_diagnostics(diagnostics);
        self
    }

    /// The doorbell token pool of `n` tokens (`CARAXES_DOORBELL_TOKENS`, tokens.rs). Call
    /// after `with_host` and `with_exec`, which build the dispatcher.
    pub fn with_doorbell_tokens(mut self, n: usize) -> Self {
        self.ctrl.channels.tokens = Some(crate::tokens::TokenPool::new(n));
        self
    }

    /// Forward the held rings that are ready (ringgate.rs; the completer thread).
    pub fn complete_held_rings(&mut self, mem: &GuestMemory) -> Vec<String> {
        let mut gm = crate::channel::GpuMem {
            fb: &mut self.fb,
            sys: mem,
        };
        let mut notes = self.ctrl.complete_held_rings(&mut gm);
        notes.extend(self.uvm_answers(mem));
        notes
    }

    /// The mirror's ring gate, when there is a mirror.
    pub fn ring_gate(&self) -> Option<std::sync::Arc<crate::ringgate::RingGate>> {
        self.ctrl.ring_gate()
    }

    /// A ring of pool token `token` through its ioeventfd (device.rs `doorbell_tokens`).
    pub fn doorbell_token(&mut self, mem: &GuestMemory, token: u32) -> Vec<String> {
        self.bar2_before_ring(mem, Some(token));
        let mut gm = crate::channel::GpuMem {
            fb: &mut self.fb,
            sys: mem,
        };
        let mut notes = self.ctrl.doorbell_pool(&mut gm, token, false);
        notes.extend(self.uvm_answers(mem));
        notes.extend(self.scan_channel_errors(mem, false));
        notes
    }

    /// A write of `value` to the usermode doorbell that arrived through its guest-token
    /// ioeventfd (device.rs `doorbell_guest_tokens`): the same steps as the trapped write
    /// (`Reg::UsermodeDoorbell` in `write32`), then the channel-error scan the pool's
    /// eventfd path runs after a ring.
    pub fn doorbell_value(&mut self, mem: &GuestMemory, value: u32) -> Vec<String> {
        self.bar2_before_ring(mem, Some(value));
        let mut gm = crate::channel::GpuMem {
            fb: &mut self.fb,
            sys: mem,
        };
        let mut notes = self.ctrl.doorbell(&mut gm, value);
        notes.extend(self.uvm_answers(mem));
        notes.extend(self.scan_channel_errors(mem, false));
        notes
    }

    /// Whether nothing is pending that a doorbell would have to wait for (early.rs).
    pub fn early_quiet(&self) -> bool {
        self.ctrl.mirror.as_ref().is_some_and(|m| m.early_quiet()) && !self.fb.bar2_flush_told()
    }

    /// What pool token slot `slot` needs to ring the card before the device lock (early.rs),
    /// right after a full ring of it with [`Self::early_quiet`]: its channel's host token, and
    /// until when the full ring's checks stand. `None` when a ring of this channel has work of
    /// its own.
    pub fn early_token(&mut self, slot: usize) -> Option<crate::early::Armed> {
        let chid = self.ctrl.channels.tokens.as_ref()?.chid(crate::tokens::TokenPool::token(slot))?;
        let token = self.ctrl.mirror.as_ref()?.early_token(chid)?;
        Some(crate::early::Armed { token, until: self.early_until(chid)? })
    }

    /// Until when a ring of channel `chid` finds no memory to write back: `None` while its
    /// BAR2 pages are compared at every doorbell ([`Self::bar2_doorbell_sync`]) or it sees
    /// replicas of the BAR1 pool.
    fn early_until(&mut self, chid: u32) -> Option<std::time::Instant> {
        let mut until = std::time::Instant::now() + crate::early::ARMED_FOR;
        if self.fb.bar2_area().is_some() {
            let (seen, memory) = self.fb.bar2_area().map(|a| (a.flush_is_seen(), a.flush_is_memory()))?;
            let e = self.bar2_observed(chid)?;
            if !(seen || memory && e.by_message) {
                return None;
            }
            until = until.min(e.compared.filter(|_| !e.ring_here)? + crate::bar2area::DOORBELL_RECHECK);
        }
        if self.fb.pool_mut().as_ref().is_some_and(|p| p.has_replicas()) && !self.pool_observed(chid)?.is_empty() {
            return None;
        }
        Some(until)
    }

    /// The card's doorbell page for early rings, once the mirror mapped it.
    pub fn early_page(&self) -> Option<crate::early::Page> {
        Some(crate::early::Page {
            page: self.ctrl.mirror.as_ref()?.doorbell_page()?,
            flush: self.fb.bar2_area().and_then(|a| a.deferred_flush()),
            posted: self.ctrl.mirror.as_ref()?.ring_gate(),
        })
    }

    /// Whether the card still has entries of slot `slot`'s channel to fetch; `None` without one.
    pub fn early_unfetched(&mut self, mem: &GuestMemory, slot: usize) -> Option<bool> {
        let chid = self.ctrl.channels.tokens.as_ref()?.chid(crate::tokens::TokenPool::token(slot))?;
        let gm = crate::channel::GpuMem { fb: &mut self.fb, sys: mem };
        self.ctrl.channels.unfetched(&gm, chid)
    }

    /// The channels rung lately, other than those of `slots`, with a doorbell unrung.
    pub fn early_others_pending(&mut self, mem: &GuestMemory, slots: &[usize]) -> Vec<u32> {
        let reg = &self.ctrl.channels;
        let skip: Vec<u32> = slots.iter()
            .filter_map(|s| reg.tokens.as_ref()?.chid(crate::tokens::TokenPool::token(*s)))
            .collect();
        let gm = crate::channel::GpuMem { fb: &mut self.fb, sys: mem };
        reg.pending_within(&gm, crate::um_page::IN_USE, &skip)
    }

    /// `n` early rings of slot `slot` since its last full ring.
    pub fn note_early(&mut self, slot: usize, n: u64) {
        if n == 0 {
            return;
        }
        let token = crate::tokens::TokenPool::token(slot);
        let chid = self.ctrl.channels.tokens.as_mut().and_then(|p| {
            p.stats.eventfd_rings += n;
            p.stats.eventfd_writes += n;
            p.chid(token)
        });
        if let (Some(chid), Some(m)) = (chid, self.ctrl.mirror.as_mut()) {
            m.note_early(chid, n);
            self.ctrl.channels.forget_rung(chid);
        }
    }

    /// BAR0 offset of the usermode doorbell (`NOTIFY_CHANNEL_PENDING`).
    pub fn usermode_doorbell(&self) -> u64 {
        self.regs.usermode_doorbell
    }

    /// The first host doorbell write since the last call (ctrl.rs `host_doorbell_at`).
    pub fn take_host_doorbell(&mut self) -> Option<std::time::Instant> {
        self.ctrl.host_doorbell_at.take()
    }

    /// The doorbell token pool's counters, for the eventfd reader.
    pub fn token_pool_mut(&mut self) -> Option<&mut crate::tokens::TokenPool> {
        self.ctrl.channels.tokens.as_mut()
    }

    pub fn chip(&self) -> &'static dyn Chip {
        self.chip
    }

    /// Retained graphics capture on request; no RC or GPU-state change is needed.
    pub fn gr_capture_lines(&mut self, mem: &GuestMemory, chid: u32) -> Vec<String> {
        let gm = crate::channel::GpuMem { fb: &mut self.fb, sys: mem };
        self.ctrl.mirror.as_ref().map_or_else(Vec::new, |m| m.gr_capture_notes(&gm, chid))
    }

    /// The FB address space the guest is told (the profile size without a reservation).
    pub fn fb_bytes(&self) -> u64 {
        self.layout.addr_space
    }

    pub fn layout(&self) -> &FbLayout {
        &self.layout
    }

    pub fn identity(&self) -> &StaticIdentity {
        &self.identity
    }

    pub fn wpr(&self) -> Option<&WprLayout> {
        self.wpr.as_ref()
    }

    /// Back to the post-GFW state, as a function-level reset would leave the card.
    /// The host RM connection survives.
    pub fn reset(&mut self) {
        if let Err(error) = self.retire_host_control() {
            self.host_fault = Some(error);
            return;
        }
        let gpu_clock = self.ctrl.channels.gpu_clock();
        let host_control = self.host_control.clone();
        let host = self.ctrl.take_host();
        let exec = self.exec.take();
        // The pool's size and counters survive; every assignment goes with the channels.
        let tokens = self.ctrl.channels.tokens.take().map(|p| {
            let mut fresh = crate::tokens::TokenPool::new(p.len());
            fresh.stats = p.stats;
            fresh
        });
        self.layout = self.card_layout;
        // The old mirror frees its host objects when the old model drops (Mirror::drop).
        let mut fresh = BootModel::new(self.chip, self.layout, self.identity.clone());
        if let Some(h) = host {
            fresh.ctrl = Dispatcher::new(self.chip.data(), &self.identity, Some(h))
                .with_layout(self.layout);
        }
        fresh.set_gpu_clock(gpu_clock.clone());
        if let Some((hm, shared)) = exec {
            // Cannot fail once it succeeded (the layout's reservation is unchanged).
            fresh = match fresh.with_exec(hm, shared) {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("vfio-user-nvgpu: reset: host execution not re-attached: {e}");
                    let mut failed = BootModel::new(self.chip, self.layout, self.identity.clone());
                    failed.set_gpu_clock(gpu_clock.clone());
                    failed.host_fault = Some(format!("reset: host execution not re-attached: {e}"));
                    failed
                }
            };
        }
        if let Some(p) = self.uvm.take() {
            fresh.set_uvm_port(p.after_reset());
        }
        self.fb.carry_bar1_pool(&fresh.fb);
        self.fb.carry_bar2_area(&mut fresh.fb);
        self.fb.carry_store(&mut fresh.fb);
        fresh.host_control = host_control;
        fresh.set_rpc_diagnostics(self.ctrl.rpc_diagnostics);
        fresh.ctrl.channels.tokens = tokens;
        fresh.ctrl.channels.scanned = self.ctrl.channels.scanned;
        // The persistent settings (ECC and MIG mode) survive, and what was pending applies.
        fresh.ctrl.families.after_reset(&self.ctrl.families);
        fresh.transport = self.transport;
        fresh.auto_guest = self.auto_guest;
        fresh.rpc_eventfd = self.rpc_eventfd.take();
        fresh.gsp_page = self.gsp_page.take();
        fresh.rpc_eventfd_stats = self.rpc_eventfd_stats;
        // The reads without the lock keep their state object (the server found it once);
        // nothing is in flight after the reset.
        self.fast.reset();
        fresh.set_fast(self.fast.clone());
        *self = fresh;
    }

    /// After [`Self::reset`], before another client is served: what the old client's guest left
    /// in the VRAM slot and in the BAR2 memfd goes. The reset freed every host channel, so
    /// nothing runs on the slot. Returns the log line of the slot's clear, with one.
    pub fn wipe_for_next_client(&mut self) -> Result<Option<String>, String> {
        self.fb.wipe_bar2_area();
        self.fb.wipe_store();
        let Some((hm, _)) = &self.exec else {
            return Ok(None);
        };
        let mut hm = hm.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // A channel the host refused to free could still write to the slot.
        let left = hm.soak_held().objects.get("channel").copied().unwrap_or(0);
        if left > 0 {
            return Err(format!("{left} host channel(s) of the old client are still there"));
        }
        hm.clear_slice("for the next client")
            .map(Some)
            .map_err(|e| format!("the VRAM slot could not be cleared for the next client: {e}"))
    }

    pub fn with_host_control(mut self, service: crate::host_control::Service) -> Self {
        self.host_control = Some(service);
        self
    }

    pub fn host_control(&self) -> Option<crate::host_control::Service> {
        self.host_control.clone()
    }

    /// Prepare the changing memory view only for the opt-in RUSD publisher.
    pub fn prepare_rusd_memory(&self, mem: &mut GuestMemory) {
        if self.rusd.enabled() { mem.view(); }
    }

    pub fn retire_rusd_unmap(&mut self, mem: &GuestMemory, address: u64, size: u64) {
        self.rusd.retire_unmap(mem, address, size);
    }

    pub fn host_control_error(&self) -> Option<String> {
        self.host_fault
            .clone()
            .or_else(|| self.host_control.as_ref().and_then(|s| s.check().err()))
            .or_else(|| {
                self.host_control
                    .as_ref()
                    .and_then(|_| self.queues.as_ref()?.v2()?.failed.clone())
            })
    }

    /// Device serialization excludes the completion pump during this worker-only drain.
    pub fn retire_host_control(&mut self) -> Result<(), String> {
        let result = self
            .host_control
            .as_ref()
            .map_or(Ok(()), |service| service.retire());
        if self.pending_host.is_some() {
            crate::profile::window("host control: retired RPC", 1);
        }
        self.pending_host = None;
        self.async_status_pending = false;
        result
    }

    pub fn queue_backing_overlaps(&self, mem: &GuestMemory, address: u64, size: u64) -> bool {
        let overlaps = |at: u64, len: u64| {
            mem.translate(at, len).is_none_or(|gpa| {
                gpa < address.saturating_add(size) && address < gpa.saturating_add(len)
            })
        };
        self.host_control.is_some()
            && (self.pages.iter().any(|p| overlaps(*p, 4096))
                || self.queue_table.is_some_and(|(at, len)| overlaps(at, len)))
    }

    pub fn retire_queue(&mut self) -> Result<(), String> {
        self.retire_host_control()?;
        self.pending = None;
        self.queues = None;
        self.pages.clear();
        self.queue_table = None;
        Ok(())
    }

    /// A real worker result is committed under Device; the worker never uses guest RAM.
    pub fn complete_host_control(&mut self, mem: &GuestMemory) -> Result<Vec<String>, String> {
        if let Some(error) = self.host_control_error() {
            return Err(error);
        }
        let Some(service) = self.host_control.clone() else {
            return Ok(Vec::new());
        };
        let Some(mut pending) = self.pending_host.take() else {
            return Ok(Vec::new());
        };
        let mut notes = Vec::new();
        let finish_started = crate::profile::on().then(std::time::Instant::now);
        let lock_started = crate::dlock::stats_enabled().then(std::time::Instant::now);
        if pending.records.is_none() {
            let Some(result) = service.take(pending.request.ticket)? else {
                self.pending_host = Some(pending);
                return Ok(notes);
            };
            if let Some(ready) = result.ready_at {
                crate::profile::record(
                    crate::profile::Key::Window("host control: ready to Device"),
                    ready.elapsed(),
                    1,
                    None,
                    "",
                );
            }
            let a = self.ctrl.finish_host_control(
                pending.client,
                pending.object,
                &pending.request,
                result,
            );
            if let Some(t) = pending.control_started {
                crate::profile::record(
                    crate::profile::Key::Control(pending.request.cmd),
                    t.elapsed(),
                    0,
                    Some(a.status),
                    a.label,
                );
            }
            if self.ctrl.rpc_diagnostics || a.status != rpc::NV_OK {
                notes.push(format!(
                    "ctrl {:#x}: {} -> status {:#x} [{}]",
                    pending.request.cmd, a.note, a.status, a.label
                ));
            }
            let payload = Self::control_reply(
                pending.prefix.clone(),
                pending.frame,
                pending.request.cmd,
                pending.size,
                a,
            );
            let max = crate::msgq::v2::MAX_RPC_SIZE - v::RPC_HEADER_SIZE;
            let mut records = Vec::with_capacity(2);
            for (i, chunk) in payload.chunks(max).enumerate() {
                let mut header = RpcHeader::reply(&pending.header, rpc::NV_OK, chunk.len());
                if i != 0 {
                    header.function = rpc::FN_CONTINUATION_RECORD;
                    header.sequence = header.sequence.wrapping_add(i as u32);
                }
                records.push((header, chunk.to_vec()));
            }
            pending.records = Some(records);
        }
        let queues = self
            .queues
            .as_mut()
            .ok_or("host-control completion lost its queue epoch")?;
        let before = queues
            .v2()
            .ok_or("host-control completion requires MsgqV2")?
            .write_ptr;
        let qm = QueueMemory::new(mem, &self.pages);
        let admission = queues.send_batch(&qm, pending.records.as_ref().expect("prepared reply"));
        if let Some(t) = finish_started {
            crate::profile::record(
                crate::profile::Key::Window("host control: finish and serialize"),
                t.elapsed(),
                1,
                None,
                "",
            );
        }
        if let Some(t) = lock_started {
            crate::dlock::work(
                "rpc finish",
                format!("ctrl {:#x}", pending.request.cmd).into(),
                t.elapsed(),
            );
        }
        let accepted = admission?;
        if !accepted {
            self.pending_host = Some(pending);
            return Ok(notes);
        }
        self.async_status_pending = true;
        let visible = queues.v2().expect("v2").write_ptr != before;
        let held = queues.held() != 0;
        service.committed(pending.request.ticket)?;
        if let Some(t) = pending.rpc_started {
            crate::profile::record(
                crate::profile::Key::Rpc(pending.header.function),
                t.elapsed(),
                0,
                None,
                "",
            );
        }
        if visible {
            self.status_available();
        }
        self.async_status_pending = held;
        if let Some(pa) = self.libos_args_pa {
            notes.extend(self.service_queues(mem, pa));
        }
        Ok(notes)
    }

    fn control_reply(
        mut prefix: Vec<u8>,
        frame: crate::ver::RmControlFrame,
        cmd: u32,
        size: usize,
        a: crate::ctrl::Answer,
    ) -> Vec<u8> {
        prefix.resize(frame.params, 0);
        prefix[v::RM_CONTROL_STATUS..v::RM_CONTROL_STATUS + 4]
            .copy_from_slice(&a.status.to_le_bytes());
        if let (true, Some(f)) = (cmd & v::CMD_GSS_LEGACY_BIT != 0, frame.rmctrl_flags) {
            let flags = crate::nvml::legacy_reply_flags(cmd, a.status);
            prefix[f..f + 4].copy_from_slice(&flags.to_le_bytes());
            if let (true, Some(r)) = (flags != 0, frame.access_right) {
                prefix[r..r + 4].copy_from_slice(&0u32.to_le_bytes());
            }
        }
        let mut out = a.params;
        out.resize(size, 0);
        prefix.extend_from_slice(&out);
        prefix
    }

    fn status_available(&mut self) {
        self.gsp_swgen0 = true;
        self.events_posted = true;
        self.publish_gsp();
        if self.ctrl.display.enabled {
            crate::display::engine::ticker().raise_gsp();
        } else {
            let gsp = v::MC_ENGINE_IDX
                .iter()
                .find(|(name, _)| *name == "GSP")
                .map(|(_, i)| *i);
            if let Some(entry) = self
                .chip
                .data()
                .interrupts
                .entries
                .iter()
                .find(|e| Some(e.mc_idx as u32) == gsp)
            {
                self.intr.trigger(entry.vector_stall);
            }
        }
    }

    pub fn libos_args_pa(&self) -> Option<u64> {
        self.libos_args_pa
    }

    pub fn wpr_meta_pa(&self) -> Option<u64> {
        self.wpr_meta_pa
    }

    pub fn doorbells(&self) -> u32 {
        self.doorbells
    }

    /// The kernel-RM surface register at `off`, if it is one.
    /// The PTIMER's BAR0 base (`INTERNAL_GPU_GET_CHIP_INFO` `timer_base`, 0x9000).
    fn ptimer_base(&self) -> u64 {
        self.chip.data().chip_info.timer_base as u64
    }

    /// `NV_PTIMER_TIME_0` (`hi` false: NSEC 31:5) or `NV_PTIMER_TIME_1` (`hi` true: NSEC
    /// 28:0) from the device clock, the base of the usermode TIME_0/1 (uvm.rs) and of the
    /// semaphore timestamps, so the option ROM's GOP, the VBIOS scripts and a CPU-RM see
    /// time pass in pure emulation. Torn-read guard: the RM reads TIME_1, TIME_0, TIME_1
    /// and retries on a change (tmrGetTimeEx), but a reader that takes TIME_1 then TIME_0
    /// once would see its value go back by 2^32 ns when the low word wraps in between. So a
    /// TIME_0 read that follows a TIME_1 read whose high word has since moved on answers
    /// the last low value of that high word (0xFFFF_FFE0): the pair is then a time that
    /// already passed but never older than one read before, and the next pair catches up.
    /// The pending high word is shared with the reads without the device lock
    /// (fastread.rs), so both paths keep one guard.
    pub fn ptimer_read(&mut self, hi: bool) -> u32 {
        self.fast.note_locked_time();
        self.fast.ptimer_read(self.ctrl.channels.gpu_now_ns(), hi)
    }

    /// The time registers' BAR0 offsets: PTIMER TIME_0, TIME_1, usermode TIME_0, TIME_1.
    pub fn time_registers(&self) -> [u64; 4] {
        let tb = self.ptimer_base();
        [
            tb + PTIMER_TIME_0,
            tb + PTIMER_TIME_1,
            self.regs.usermode_time_0,
            self.regs.usermode_time_1,
        ]
    }

    /// The BAR0 offset of `_INVALIDATE` (the invalidate page's trigger word, inv_page.rs).
    pub fn mmu_invalidate_register(&self) -> u64 {
        self.regs.mmu_invalidate
    }

    /// Whether `off` is one of the MMU invalidate registers (the two PDB words and the
    /// trigger): a write there is part of an invalidate whose trigger the guest polls.
    pub fn is_mmu_invalidate_register(&self, off: u64) -> bool {
        matches!(
            self.reg(off),
            Some(Reg::MmuInvalidatePdb | Reg::MmuInvalidateUpperPdb | Reg::MmuInvalidate)
        )
    }

    fn reg(&self, off: u64) -> Option<Reg> {
        let r = &self.regs;
        Some(match off {
            o if o == r.bar0_window => Reg::Bar0Window,
            o if o == r.bar1_block => Reg::Bar1Block,
            o if o == r.bar2_block => Reg::Bar2Block,
            o if o == r.mmu_invalidate_pdb => Reg::MmuInvalidatePdb,
            o if o == r.mmu_invalidate_upper_pdb => Reg::MmuInvalidateUpperPdb,
            o if o == r.mmu_invalidate => Reg::MmuInvalidate,
            o if o == r.usermode_doorbell => Reg::UsermodeDoorbell,
            o if o == self.ptimer_base() + PTIMER_TIME_0 => Reg::PtimerTime0,
            o if o == self.ptimer_base() + PTIMER_TIME_1 => Reg::PtimerTime1,
            o if o == r.fb_flush => Reg::L2Op(L2Op::FbFlush),
            o if o == r.l2_flush_dirty => Reg::L2Op(L2Op::FlushDirty),
            o if r.l2_sysmem_invalidate.contains(&o) => Reg::L2Op(L2Op::SysmemInvalidate),
            o if r.l2_ops_local.contains(&o) => Reg::L2Op(L2Op::Local),
            _ => return None,
        })
    }

    /// The GSP queue pointer registers of this chip's firmware model, when it has them.
    pub fn gsp_queue_registers(&self) -> Option<crate::chip::QueueRegisters> {
        self.fw.queue_registers()
    }

    /// Whether the BAR1 pool's poll after a trapped BAR0 write at `off` merges the
    /// replicas (bar1pool.rs `poll_at`; docs/caraxes/bar1-pool.md §16). A replica is merged
    /// before an engine starts to consume, as BAR2 data is (bar2-memfd.md §3 rule 3): at the
    /// hand-overs that settle an owed flush (a channel doorbell, the GSP command queue, a BAR2
    /// bind, the flush clock; boot.rs `flush_point`) and at an MMU invalidate for the table
    /// replicas (`sync_untracked_tables`). Among the trapped BAR0 writes only a display
    /// channel's `PUT` starts an engine the device models itself (the display engine reads its
    /// pushbuffer's surfaces, notifiers and semaphores from the FB): the channels' USERD
    /// pages [`crate::display::CORE_USERD`, `USERD_END`). Every other write (the display's
    /// interrupt acks, the interrupt tree, L2 and FB flushes (the FB flush marks the owed
    /// flush), the GSP falcon, PRAMIN, PTIMER, doorbells with their own path) merges nothing:
    /// SotTR run E merged 8 replicas (600 us) after each of 54700 display interrupt acks.
    pub fn pool_merge_after(&self, off: u64) -> bool {
        (crate::display::CORE_USERD..crate::display::USERD_END).contains(&off)
    }

    /// Start the L2 cache operation `op` (the guest wrote `PENDING_BUSY`). With host
    /// execution on, the guest's work runs on the physical GPU and its sysmem lines sit
    /// in the physical L2, so FLUSH_DIRTY and SYSMEM_INVALIDATE are honoured there with
    /// `FB_FLUSH_GPU_CACHE` before the register reports completion. Without host
    /// execution there is no cache behind the model and the operation completes at once.
    /// A host failure is logged and still reported complete: the guest RM cannot act on
    /// a timeout either (it logs and continues), and a wedged poll costs 30 s per op.
    fn l2_op(&mut self, op: L2Op) -> String {
        use crate::hostabi::L2Flush;
        self.l2_op_counts.0 += 1;
        crate::channel::note_l2_register_op();
        let flush = match op {
            L2Op::FlushDirty => L2Flush::WriteBack,
            // The host RM promotes a sysmem invalidate to an evict (kmemsysCacheOp_GM200).
            L2Op::SysmemInvalidate => L2Flush::Invalidate,
            L2Op::FbFlush | L2Op::Local => {
                return format!("l2 {op:?}: complete (no host operation)")
            }
        };
        let executing = self.exec.is_some();
        // Tests inject only host-execution presence; the actual BAR and HostRm routes run.
        #[cfg(test)]
        let executing = executing || self.l2_host_for_test;
        if !executing {
            return format!("l2 {op:?}: complete (no host execution, no cache behind the model)");
        }
        crate::limits::host_time().pause();
        let t = std::time::Instant::now();
        match self.ctrl.host_flush_gpu_cache(flush) {
            Some((flags, 0)) => {
                self.l2_op_counts.1 += 1;
                format!(
                    "l2 {op:?}: FB_FLUSH_GPU_CACHE flags {:#x} NV_OK in {} us [host GPU]",
                    flags,
                    t.elapsed().as_micros()
                )
            }
            Some((flags, st)) => {
                self.l2_op_counts.2 += 1;
                let m = format!(
                    "l2 {op:?}: FB_FLUSH_GPU_CACHE flags {flags:#x} failed: status {st:#x}; reported complete"
                );
                crate::guest_log!("{m}");
                m
            }
            None => format!("l2 {op:?}: complete (no host RM connection)"),
        }
    }

    fn in_pramin(&self, off: u64) -> bool {
        (self.regs.pramin..self.regs.pramin + self.regs.pramin_size).contains(&off)
    }

    /// Whether the model answers the BAR0 dword `off` (the interrupt page's start-up
    /// check, intr_page.rs).
    pub fn owns_register(&self, off: u64) -> bool {
        self.handles(off)
    }

    fn handles(&self, off: u64) -> bool {
        self.reg(off).is_some()
            || self.vf.handles(off)
            || self.in_pramin(off)
            || self.intr.handles(off)
            || self.fw.handles(off)
    }

    fn pramin_pa(&self, off: u64) -> u64 {
        (((self.bar0_window & 0xFF_FFFF) as u64) << 16) + (off - self.regs.pramin)
    }

    /// Value of the dword-aligned register `off`, or `None` when the model does not own it.
    pub fn read32(&mut self, off: u64) -> Option<u32> {
        if !self.handles(off) {
            return None;
        }
        if let Some(v) = self.queue_register_read(off) {
            return Some(v);
        }
        if self.intr.handles(off) {
            return Some(self.intr.read32(off));
        }
        if self.in_pramin(off) {
            let mut b = [0u8; 4];
            if (self.bar0_window >> 24) & 3 == 0 {
                let pa = self.pramin_pa(off);
                if self.fb.bar_private_overlaps(pa, 4) {
                    private_refused_line(self.fb.note_private_refused(), pa);
                } else {
                    self.fb.read(pa, &mut b);
                }
            }
            return Some(u32::from_le_bytes(b));
        }
        if self.vf.handles(off) {
            if off == self.regs.usermode_time_0 || off == self.regs.usermode_time_1 {
                self.fast.note_locked_time();
            }
            return Some(self.vf.read32(off, self.ctrl.channels.gpu_now_ns()));
        }
        Some(match self.reg(off) {
            Some(Reg::Bar0Window) => self.bar0_window,
            Some(Reg::Bar1Block) => 0,
            Some(Reg::Bar2Block) => self.bar2_block,
            Some(Reg::MmuInvalidatePdb) => self.mmu_invalidate.0,
            Some(Reg::MmuInvalidateUpperPdb) => self.mmu_invalidate.1,
            // TRIGGER (bit 31) reads back as done (fb-model.md §4d), except while a held
            // invalidate's shadow plan is still being applied (invgate.rs, execution.md §8):
            // the guest polls it before its map call returns.
            // The BAR1 pool's moves left from the invalidate count as well (bar1pool.rs
            // `poll_sliced`, bar1-pool.md §14; device.rs ran the next slice before this).
            // The hold the trigger write handed off (fastread.rs) counts as well; reads without
            // the device lock answer the same state when no pool batch runs.
            Some(Reg::MmuInvalidate) => {
                let held = self.ctrl.mirror.as_mut().is_some_and(|m| m.invalidate_busy());
                let handed = self.fast.trigger_busy(true);
                let pool = self.fb.pool_mut().as_ref().is_some_and(|p| p.batch_pending());
                self.fast.note_locked_trigger();
                (self.mmu_invalidate.2 & !(1 << 31)) | if held || handed || pool { 1 << 31 } else { 0 }
            }
            // Write-only doorbell (`clc361.h:33`); reads return 0.
            Some(Reg::UsermodeDoorbell) => 0,
            Some(Reg::PtimerTime0) => self.ptimer_read(false),
            Some(Reg::PtimerTime1) => self.ptimer_read(true),
            // The operation completed when the write started it: PENDING and
            // OUTSTANDING read EMPTY/FALSE (execution.md §6, "L2 cache operations").
            Some(Reg::L2Op(_)) => self.l2_ops.get(&off).copied().unwrap_or(0) & !L2_OP_BUSY,
            None => {
                // SWGEN0 of an unsolicited message (events.rs), as display_read32 shows
                // it for the display's events.
                let v = self.fw.read32(off)?;
                return Some(match off {
                    GSP_IRQSTAT if self.gsp_swgen0 => v | GSP_SWGEN0,
                    GSP_IRQMASK | GSP_IRQDEST | GSP_RISCV_IRQMASK | GSP_RISCV_IRQDEST
                        if self.events_posted =>
                    {
                        v | GSP_SWGEN0
                    }
                    _ => v,
                });
            }
        })
    }

    /// A latched write to a register the firmware model watches (`NV_PMC_ENABLE`):
    /// `old` and `new` are what it read before and after. Notes for the trace.
    pub fn observe_write(&mut self, off: u64, old: u32, new: u32) -> Vec<String> {
        self.fw.observe_write(off, old, new)
    }

    /// Write the dword-aligned register `off`. Returns `None` when the model does not
    /// own it, otherwise the notes the trace should carry (empty for plain writes).
    pub fn write32(&mut self, off: u64, v: u32, mem: &GuestMemory) -> Option<Vec<String>> {
        if !self.handles(off) {
            return None;
        }
        let mut notes = Vec::new();
        if let Some((_, shared)) = &self.exec {
            notes.extend(shared.take_notes());
        }
        if off == GSP_IRQSCLR && v & GSP_SWGEN0 != 0 {
            self.gsp_swgen0 = false;
        }
        notes.extend(self.scan_channel_errors(mem, false));
        if self.intr.handles(off) {
            notes.extend(self.intr.write32(off, v));
            return Some(notes);
        }
        if self.in_pramin(off) {
            if (self.bar0_window >> 24) & 3 == 0 {
                let pa = self.pramin_pa(off);
                if self.fb.bar_private_overlaps(pa, 4) {
                    private_refused_line(self.fb.note_private_refused(), pa);
                    notes.push(format!(
                        "pramin write at {pa:#x} REFUSED: the device's private pages"
                    ));
                } else if !self.fb.write(pa, &v.to_le_bytes()) {
                    notes.push(format!("pramin write beyond FB: {pa:#x}"));
                }
            } else {
                notes.push(format!(
                    "pramin write with TARGET {} dropped",
                    (self.bar0_window >> 24) & 3
                ));
            }
            return Some(notes);
        }
        if self.vf.handles(off) {
            notes.extend(self.vf.write32(off, v));
            self.fault_get_written();
            return Some(notes);
        }
        match self.reg(off) {
            Some(Reg::Bar0Window) => self.bar0_window = v,
            Some(Reg::Bar2Block) => {
                self.bar2_block = v;
                // BAR2 (re)bound: its tables are live from here on.
                let root = self.bar_root(3);
                let t0 = std::time::Instant::now();
                if self.fb.bar2_sync(root, Some(mem)) {
                    let ns = t0.elapsed().as_nanos() as u64;
                    if let Some(a) = self.fb.bar2_area_mut() {
                        a.count_point(crate::bar2area::Point::Bar2Bind, ns);
                    }
                }
            }
            Some(Reg::MmuInvalidatePdb) => self.mmu_invalidate.0 = v,
            Some(Reg::MmuInvalidateUpperPdb) => self.mmu_invalidate.1 = v,
            Some(Reg::Bar1Block) => notes.push("read-only".into()),
            // One time base with the usermode TIME_0/1 and the GSP OS time (public.rs):
            // setting it would move the one and not the others.
            Some(Reg::PtimerTime0 | Reg::PtimerTime1) => {
                notes.push("PTIMER time is the device clock: write dropped".into())
            }
            Some(Reg::L2Op(op)) => {
                self.l2_ops.insert(off, v);
                if v & 1 != 0 {
                    if op == L2Op::FbFlush {
                        notes.extend(self.fb_flush(mem));
                    }
                    notes.push(self.l2_op(op));
                }
            }
            Some(Reg::UsermodeDoorbell) => {
                let t0 = std::time::Instant::now();
                self.bar2_before_ring(mem, Some(v));
                crate::dlock::work("trapped doorbell", "BAR2 before the ring".into(), t0.elapsed());
                // A channel's work submit token (kernel_fifo_tu102.c:75-130): a mirrored
                // channel rings the host doorbell (E5b part 2), the others run their
                // pending GPFIFO entries against the FB store and guest RAM (E5a).
                let mut gm = crate::channel::GpuMem {
                    fb: &mut self.fb,
                    sys: mem,
                };
                notes.extend(self.ctrl.doorbell(&mut gm, v));
                notes.extend(self.uvm_answers(mem));
            }
            Some(Reg::MmuInvalidate) => {
                notes.extend(self.mmu_invalidate_write(v, mem));
                // The held invalidate leaves the lock: its TRIGGER reads are answered without
                // it until the worker applied its roots (fastread.rs, execution.md §9.10).
                if let Some(h) = self.ctrl.mirror.as_mut().and_then(|m| m.hand_off_invalidate()) {
                    self.fast.push_hold(h);
                }
            }
            None => {
                notes.extend(self.queue_register_write(off, v, mem));
                let w = self.fw.write32(off, v, mem)?;
                notes.extend(w.notes);
                match w.event {
                    Some(BootEvent::BooterUnload { arg }) => {
                        if let Err(error) = self.retire_host_control() { self.host_fault = Some(error); return Some(notes); }
                        // B5: nothing to save; the device's state lives in its process.
                        self.sr_meta_pa = Some(arg);
                        notes.push(format!(
                            "booter unload: argument {arg:#x}{}",
                            if arg != 0 { " (GspFwSRMeta of a suspend: recorded, nothing to save)" } else { "" }
                        ));
                    }
                    Some(BootEvent::WprMeta { pa }) if self.resuming(mem) => {
                        notes.extend(self.resume(mem, pa));
                    }
                    Some(BootEvent::WprMeta { pa }) => {
                        if let Err(error) = self.retire_host_control() { self.host_fault = Some(error); return Some(notes); }
                        self.suspended = None;
                        self.wpr_meta_pa = Some(pa);
                        // A Booter Load that is not a resume starts a new GSP-RM: the CPU
                        // built fresh libos arguments and queues (a driver re-probe without a
                        // function-level reset, as nova-core does, Linux 7.2.7 gsp.rs
                        // `Gsp::new`, gsp/cmdq.rs `Cmdq::new`), so the old link goes and the
                        // first doorbell links again. Message queue v2 relinks in
                        // `gsp_started` anyway.
                        if self.transport != GspTransport::MsgqV2 && self.queues.is_some() {
                            self.queues = None;
                            self.pending = None;
                            notes.push("queues: the previous boot's link dropped (new Booter Load); the next doorbell links again".into());
                        }
                        match WprLayout::read(mem, pa) {
                            Ok(w) => {
                                notes.push(format!(
                                    "wpr meta: fbSize {:#x} gspFwRsvdStart {:#x} nonWprHeap {:#x}+{:#x} wprStart {:#x} frtsOffset {:#x} wprEnd {:#x} vgaWorkspace {:#x}",
                                    w.fb_size, w.gsp_fw_rsvd_start, w.non_wpr_heap_offset, w.non_wpr_heap_size, w.gsp_fw_wpr_start, w.frts_offset, w.gsp_fw_wpr_end, w.vga_workspace_offset
                                ));
                                if let Some((base, end)) = self.layout.reservation {
                                    // The fake GSP's WPR must lie above the reservation:
                                    // the guest never hands those addresses to an engine,
                                    // and the host card keeps its own WPR there.
                                    notes.push(if w.gsp_fw_rsvd_start >= end && w.fb_size == self.layout.addr_space {
                                        format!("fb layout: guest WPR [{:#x}, {:#x}) above the reservation [{base:#x}, {end:#x}): ok", w.gsp_fw_rsvd_start, w.fb_size)
                                    } else {
                                        format!("fb layout: ERROR guest WPR [{:#x}, {:#x}) overlaps the reservation [{base:#x}, {end:#x}) or fbSize differs from {:#x}", w.gsp_fw_rsvd_start, w.fb_size, self.layout.addr_space)
                                    });
                                }
                                self.wpr = Some(w);
                            }
                            Err(e) => notes.push(format!("wpr meta: {e}")),
                        }
                        self.clear_bar_roots();
                        notes.extend(self.gsp_started(mem));
                    }
                    Some(BootEvent::CmdQueueDoorbell { libos_args_pa: pa }) => {
                        // An RPC may name memory the guest filled through BAR2, and on a
                        // GSP system the runlist submits are RPCs (bar2area.rs
                        // `Point::GspQueueHead`).
                        if self.fb.bar2_area_mut().is_some_and(|a| a.spares_message()) {
                            crate::bar1pool::sync_untracked_paced(&mut self.fb);
                        } else {
                            self.flush_point(mem, crate::bar2area::Point::GspQueueHead);
                        }
                        self.doorbells += 1;
                        self.libos_args_pa = Some(pa);
                        notes.push(format!(
                            "doorbell {}: libos args PA {pa:#x} ({}), wpr meta PA {}",
                            self.doorbells,
                            if mem.covers(pa, 4096) {
                                "mapped"
                            } else {
                                "NOT MAPPED"
                            },
                            self.wpr_meta_pa
                                .map_or("unknown".to_string(), |p| format!("{p:#x}")),
                        ));
                        notes.extend(self.service_queues(mem, pa));
                    }
                    None => {}
                }
            }
        }
        Some(notes)
    }

    /// A write of `_INVALIDATE` (trapped, or found by the invalidate page's reactor,
    /// inv_page.rs): with TRIGGER (bit 31) the device runs the invalidate now.
    fn mmu_invalidate_write(&mut self, v: u32, mem: &GuestMemory) -> Vec<String> {
        let mut notes = Vec::new();
        self.mmu_invalidate.2 = v;
        self.fast.set_trigger(self.regs.mmu_invalidate, v);
        if v & (1 << 31) != 0 {
            // The executor's cached translations of what it names end here (fb.rs `ExecTlb`).
            let named = (v & 2 == 0).then(|| {
                crate::pdbwatch::register_pdb(self.mmu_invalidate.0, self.mmu_invalidate.1)
            });
            self.fb.exec_tlb_invalidate(named);
            // NV_PFB_PRI_MMU_INVALIDATE_PDB: ADDR 31:4 in 4 KiB units, APERTURE
            // 1:0; UPPER_PDB adds bits 51:32 (fb-model.md §4d).
            let pdb = ((self.mmu_invalidate.0 as u64 >> 4) << 12)
                | ((self.mmu_invalidate.1 as u64 & 0xF_FFFF) << 32);
            // With the BAR2 memfd: take in what the guest wrote through BAR2 (write
            // it back to VRAM, mark the changed table pages dirty) and follow the
            // BAR2 tables; the RM flushes and invalidates after every BAR2 PTE
            // update (kbusUpdateRmAperture_GM107, kern_bus_gm107.c:2757-2785).
            // The BAR1 area's untracked pages (bar1pool.rs `sync_untracked`): the
            // replicas' guest writes reach their pages as tracked writes, and a
            // table page still in the pool is re-read by the walks below. With the memfd,
            // the table pages only (`FakeFb::bar2_sync_tables`, bar2-memfd.md §3 rules 2
            // and 3): the MMU re-reads tables from here on, and the invalidate starts no
            // engine, so data (and an owed flush) waits for the next engine start. A host
            // VA space on the guest's own tables (a mirror VAS) makes it a full sync.
            // The parts of an invalidate in the device lock's work table (dlock.rs).
            let mut t = std::time::Instant::now();
            let mut part = |name: &str| {
                crate::dlock::work("invalidate", name.to_string().into(), t.elapsed());
                t = std::time::Instant::now();
            };
            let host_walks = self.ctrl.mirror.as_ref().is_some_and(|m| m.walks_guest_tables());
            if self.fb.bar2_area().is_some() && !host_walks {
                let root = self.bar_root(3);
                self.fb.bar2_sync_tables(root, Some(mem));
                part("BAR2 table sync");
                crate::bar1pool::sync_untracked_tables(&mut self.fb);
                part("BAR1 table replicas");
            } else {
                self.flush_point(mem, crate::bar2area::Point::MmuInvalidate);
                part("BAR2 full sync");
            }
            // The guest changed page tables in VRAM through BAR1; drain the WC
            // buffers before the host TLB invalidate so RM re-walks fresh tables.
            self.fb.flush();
            part("FB flush");
            // The root watch (pdbwatch.rs, fix 2 of run P17): the guest names the root it uses.
            self.ctrl.channels.note_guest_invalidate(named);
            let forwarded = self.ctrl.mirror_invalidate(&mut self.fb, Some(pdb));
            part("host invalidates");
            // Shadow VA spaces (every channel's with the pool) are not host VA spaces
            // the invalidate is forwarded to: the re-sync below brings them in line.
            let shadowed = self.ctrl.mirror.as_ref().is_some_and(|m| {
                let roots = m.shadow_roots();
                if v & 2 != 0 {
                    !roots.is_empty()
                } else {
                    roots.contains(&pdb)
                }
            });
            // Re-sync the GR shadow VAS from the guest root: the guest maps set-A
            // pages (e.g. the kernel's I2M upload targets) and then invalidates
            // before the GR push touches them, so a page mapped since the last
            // walk must be mirrored now or the GR engine MMU-faults (Xid 31).
            {
                let mut gm = crate::channel::GpuMem {
                    fb: &mut self.fb,
                    sys: mem,
                };
                // ALL_PDB (bit 1) invalidates every VAS: resync every shadow.
                let which = if v & 2 != 0 { None } else { Some(pdb) };
                notes.extend(self.ctrl.mirror_shadow_resync(&mut gm, which));
            }
            part("shadow walk and plan");
            notes.push(format!(
                "mmu invalidate: pdb {pdb:#x} flags {:#x}{}",
                v & 0x7FFF_FFFF,
                if forwarded > 0 {
                    format!(" -> invalidated on {forwarded} mirror VA space(s) [host]")
                } else if shadowed {
                    " -> the shadow VA space(s) re-synced from the guest's tables".into()
                } else {
                    " (no mirror or shadow VA space rooted there; nothing cached here)".into()
                }
            ));
        }
        notes
    }

    /// The invalidate page's trigger (`CARAXES_INVALIDATE_PAGE=1`, inv_page.rs): the three
    /// words as the guest stored them in memory, applied as the trapped writes are.
    pub fn mmu_invalidate_from_page(
        &mut self,
        mem: &GuestMemory,
        pdb: u32,
        upper: u32,
        v: u32,
    ) -> (Vec<String>, Option<crate::invgate::Hold>) {
        self.mmu_invalidate.0 = pdb;
        self.mmu_invalidate.1 = upper;
        let notes = self.mmu_invalidate_write(v, mem);
        // A held invalidate completes through the trigger's busy bit (invgate.rs,
        // execution.md §8): TRIGGER stays busy until the shadow worker applied the plans of
        // the roots it names. With the page the hold leaves the device lock: the page's
        // completion thread waits for the worker and only then clears TRIGGER
        // (inv_page.rs, execution.md §9.8). Before, it was waited out here, under the lock.
        let hold = self.ctrl.mirror.as_mut().and_then(|m| m.hand_off_invalidate());
        (notes, hold)
    }

    /// The BAR2 memfd before a doorbell of the channels `chids` (docs/caraxes/bar2-memfd.md
    /// §3, rule 4): a channel doorbell (`NV_VIRTUAL_FUNCTION_DOORBELL`, turing/tu102/
    /// dev_vm.h:229) is where an engine starts to consume, so everything the rung channels
    /// could observe must be in VRAM first, flushed or not (the card orders a doorbell after
    /// the BAR writes posted before it; a driver that flushes by a read the device does not
    /// trap, nouveau's FB-address-0 read, is covered as well).
    ///
    /// - A flush whose sync is still owed is settled first, in full (rule 3).
    /// - Otherwise only the live pages the channels could observe are compared and written
    ///   back ([`Self::bar2_observed`]); none, no sync.
    fn bar2_doorbell_sync(&mut self, mem: &GuestMemory, chids: &[u32]) {
        if self.settle_deferred_flush(mem, crate::bar2area::Settle::Doorbell) {
            found(Late::Flush, 1);
            return;
        }
        let now = std::time::Instant::now();
        // A compare stands for a while when the guest's flush is seen; with the flush page as
        // memory, when all the channel could observe is handed over by a message anyway.
        let (seen, memory) = self.fb.bar2_area().map_or((false, false), |a| (a.flush_is_seen(), a.flush_is_memory()));
        let mut known: Vec<u32> = Vec::new();
        let mut unknown = false;
        let mut fresh = (seen || memory) && !chids.is_empty();
        for &chid in chids {
            match self.bar2_observed(chid) {
                Some(e) => {
                    fresh &= !e.ring_here
                        && (seen || e.by_message)
                        && e.compared.is_some_and(|t| now.saturating_duration_since(t) < crate::bar2area::DOORBELL_RECHECK);
                    known.push(chid);
                }
                None => {
                    // The software executor reads what BAR2 holds: a channel that stays there
                    // needs no compare of its own.
                    fresh &= self.ctrl.stays_software(chid)
                        && self.bar2_compared.is_some_and(|t| now.saturating_duration_since(t) < crate::bar2area::DOORBELL_RECHECK);
                    unknown = true;
                }
            }
        }
        if fresh {
            if let Some(a) = self.fb.bar2_area_mut() {
                a.note_doorbell_spared();
            }
            return;
        }
        let mut keys: Vec<u64> = Vec::new();
        if unknown {
            keys = self.fb.bar2_area().map(|a| a.live_keys()).unwrap_or_default();
        } else {
            for chid in &known {
                if let Some(e) = self.bar2_observe.get(chid) {
                    keys.extend_from_slice(&e.pages);
                }
            }
            keys.sort_unstable();
            keys.dedup();
        }
        if let Some(a) = self.fb.bar2_area_mut() {
            a.note_doorbell(keys.len(), unknown);
        }
        if !keys.is_empty() {
            self.fb.bar2_sync_pages(Some(mem), &keys);
        }
        if unknown {
            self.bar2_compared = Some(now);
        }
        for chid in &known {
            if let Some(e) = self.bar2_observe.get_mut(chid) {
                e.compared = Some(now);
            }
        }
    }

    /// [`Self::bar2_doorbell_sync`] for a doorbell write of `token` (the channels it rings,
    /// `Dispatcher::doorbell_targets`), or for the token-less doorbell (`None`: the channels
    /// with newly published GPFIFO entries). Nothing without the BAR2 memfd.
    fn bar2_before_ring(&mut self, mem: &GuestMemory, token: Option<u32>) {
        crate::latework::begin();
        let replicas = self.fb.pool_mut().as_ref().is_some_and(|p| p.has_replicas());
        if self.fb.bar2_area().is_none() && !replicas {
            return;
        }
        let chids = match token {
            Some(t) => self.ctrl.doorbell_targets(t),
            None => {
                let gm = crate::channel::GpuMem {
                    fb: &mut self.fb,
                    sys: mem,
                };
                self.ctrl.pending_channels(&gm)
            }
        };
        self.bar2_before_ring_chids(mem, &chids);
    }

    /// The same hand-over for channels identified by private USERD polling, rather than
    /// by a doorbell token. The caller has already checked which channels are pending.
    fn bar2_before_ring_chids(&mut self, mem: &GuestMemory, chids: &[u32]) {
        crate::latework::begin();
        let replicas = self
            .fb
            .pool_mut()
            .as_ref()
            .is_some_and(|p| p.has_replicas());
        // A flush owed is settled by the BAR2 sync below with every replica merged.
        let owed = self.fb.bar2_flush_told();
        if self.fb.bar2_area().is_some() {
            self.bar2_doorbell_sync(mem, chids);
        }
        if replicas && !owed {
            self.pool_before_ring(chids);
        }
    }

    /// The BAR1 pool's replicas before a doorbell of the channels `chids`
    /// (docs/caraxes/bar1-pool.md §16): on the card both BAR1 mappings of a page reach the
    /// same VRAM, so a guest write through a replica's area must reach the home before the
    /// rung channels' engines can see it. The replicas whose home the channels could observe
    /// (the doorbell rule's set, [`Self::pool_observed`]) are merged home; none, no read.
    fn pool_before_ring(&mut self, chids: &[u32]) {
        let t0 = std::time::Instant::now();
        let mut gs: BTreeSet<u64> = BTreeSet::new();
        for &chid in chids {
            match self.pool_observed(chid) {
                Some(v) => gs.extend(v),
                None => {
                    // A channel whose memory the device cannot name could observe anything.
                    if let Some(p) = self.fb.pool_mut().as_ref() {
                        gs.extend(p.replica_set().1.into_iter().map(|(g, _)| g));
                    }
                    break;
                }
            }
        }
        crate::dlock::work("doorbell", "find the BAR1 replicas the channel sees".into(), t0.elapsed());
        if gs.is_empty() {
            return;
        }
        let gs: Vec<u64> = gs.into_iter().collect();
        let t0 = std::time::Instant::now();
        crate::bar1pool::merge_to_home(&mut self.fb, &gs);
        crate::dlock::work("doorbell", "read the BAR1 replicas the channel sees".into(), t0.elapsed());
    }

    /// The area pages of the BAR1 pool's replicas whose home channel `chid` could observe:
    /// the doorbell rule's pieces (its VAS's leaves less set B, its instance structures, its
    /// USERD; [`Self::bar2_observed`]) against the replicas' homes. Cached per channel with
    /// the stamp of its memory and the replica set's generation. `None` when the device
    /// cannot name the channel's memory.
    fn pool_observed(&mut self, chid: u32) -> Option<Vec<u64>> {
        let (gen, replicas) = self.fb.pool_mut().as_ref().map(|p| p.replica_set())?;
        let reg = &self.ctrl.channels;
        let ch = reg.channel(chid)?;
        let Some(Target::Fb(root)) = reg.vas_key_of(ch).and_then(|k| reg.vas_root(k)) else {
            return None;
        };
        let (walk_gen, tables_gen) = self
            .fb
            .with_walk(Target::Fb(root), |c| (c.generation(), c.tables_generation()))?;
        let excl = self.ctrl.mirror.as_ref().and_then(|m| m.shadow_exclusions(root));
        let stamp = [ch.generation, root, walk_gen, tables_gen, excl.map_or(0, |(g, _)| g)];
        if let Some((st, g, v)) = self.pool_observe.get(&chid) {
            if *st == stamp && *g == gen {
                return Some(v.clone());
            }
        }
        // The replicas' home pages (page-aligned FB addresses) as page keys, against the
        // doorbell rule's pieces ([`Self::channel_keys`]).
        let mut homes: Vec<u64> = replicas.iter().map(|&(_, x)| x >> 12).collect();
        homes.sort_unstable();
        homes.dedup();
        let exclude = excl.map_or(Vec::new(), |(_, r)| r.to_vec());
        let hit = self.channel_keys(chid, root, &exclude, &homes)?;
        let seen: Vec<u64> = replicas
            .into_iter()
            .filter(|(_, x)| hit.binary_search(&(x >> 12)).is_ok())
            .map(|(g, _)| g)
            .collect();
        self.pool_observe.insert(chid, (stamp, gen, seen.clone()));
        Some(seen)
    }

    /// The live BAR2 memfd pages channel `chid` could observe (the doorbell rule,
    /// docs/caraxes/bar2-memfd.md §3, rule 4), ascending; `None` when the device cannot name
    /// the channel's memory (no such channel, no VAS root, no cached walk of it): then every
    /// live page counts. Its memory is
    ///
    /// - what the channel reads through its VAS: every leaf of the guest's tables under its
    ///   root (ptcache.rs `WalkCache::observable`), less the shadow's set-B ranges (the
    ///   promoted context buffers the host builds itself; mirror.rs `shadow_exclusions`).
    ///   The GPFIFO is among them wherever it lives: `NV_RAMFC_GP_BASE` is a VA
    ///   (maxwell/gm107/dev_ram.h:72-73), and so are the pushbuffers;
    /// - what the card reads by physical address at a doorbell: USERD (`NV_RAMFC_USERD`,
    ///   turing/tu102/dev_ram.h:29-30, GP_PUT at :62), the instance block with RAMFC and the
    ///   method buffer (channel.rs `Channel::structures`). The runlist names the instance
    ///   block and USERD by physical address (`NV_RAMRL_ENTRY_CHAN_USERD_TARGET`, :46-50);
    ///   the runlist memory itself is GSP-RM's, which no guest writes.
    /// - The page tables (`NV_RAMIN_PAGE_DIR_BASE`, gm107/dev_ram.h:58-66, and every
    ///   directory below it) are read by physical address too, but the card is bound to a
    ///   changed entry only after an MMU invalidate (rule 2), and every invalidate syncs the
    ///   live table pages (`FakeFb::bar2_sync_tables`). The walk's table pages are kept
    ///   here for the count of what the invalidate covers (`note_observe_set`).
    ///
    /// The ranges are cached per channel while the channel, its root, the walk's leaves and
    /// table pages and the set-B ranges stay; the pages while the live set stays as well.
    fn bar2_observed(&mut self, chid: u32) -> Option<&ObserveEntry> {
        let reg = &self.ctrl.channels;
        let ch = reg.channel(chid)?;
        let Some(Target::Fb(root)) = reg.vas_key_of(ch).and_then(|k| reg.vas_root(k)) else {
            return None;
        };
        let (walk_gen, tables_gen) = self
            .fb
            .with_walk(Target::Fb(root), |c| (c.generation(), c.tables_generation()))?;
        let excl = self.ctrl.mirror.as_ref().and_then(|m| m.shadow_exclusions(root));
        let stamp = [
            ch.generation,
            root,
            walk_gen,
            tables_gen,
            excl.map_or(0, |(g, _)| g),
        ];
        let live_gen = self.fb.bar2_area()?.live_generation();
        if self
            .bar2_observe
            .get(&chid)
            .is_some_and(|e| e.stamp == stamp && e.live_gen == live_gen)
        {
            return self.bar2_observe.get(&chid);
        }
        let live = self.fb.bar2_area()?.live_keys();
        let exclude = excl.map_or(Vec::new(), |(_, r)| r.to_vec());
        // Page tables are not in the doorbell's set: the card re-reads them only after an
        // MMU invalidate (rule 2), which syncs every live table page itself. They are
        // counted: the live pages the walk reads its tables from.
        let pages = self.channel_keys(chid, root, &exclude, &live)?;
        let tables = self
            .fb
            .with_walk(Target::Fb(root), |c| live.iter().filter(|&&k| c.watches(k)).count())
            .unwrap_or(0);
        let ring_here = self.ring_behind_bar2(chid, root, &live);
        let own = crate::ptcache::keys_in(&self.ctrl.channels.channel(chid)?.structures, &pages);
        let mapped = self.fb.with_walk(Target::Fb(root), |c| c.observed_keys(&exclude, &pages)).flatten();
        let by_message = own.len() == pages.len() && mapped.is_some_and(|m| m.is_empty());
        self.fb.bar2_area_mut()?.note_observe_set(pages.len(), tables);
        self.bar2_observe.insert(
            chid,
            ObserveEntry {
                stamp,
                live_gen,
                pages,
                ring_here,
                by_message,
                compared: None,
            },
        );
        self.bar2_observe.get(&chid)
    }

    /// Whether channel `chid`'s GPFIFO (a VA of the tree at `root`) or its USERD is among the
    /// live BAR2 pages `live`; true as well when the device cannot tell where one of them is.
    fn ring_behind_bar2(&self, chid: u32, root: u64, live: &[u64]) -> bool {
        let Some(ch) = self.ctrl.channels.channel(chid) else {
            return true;
        };
        let Some(userd) = ch.userd else {
            return true;
        };
        let (lo, hi) = (ch.gpfifo_va, ch.gpfifo_va.saturating_add(ch.gpfifo_entries as u64 * 8));
        let ring = self.fb.with_walk(Target::Fb(root), |c| {
            let mapped = c.unit_leaves(lo & !((2 << 20) - 1)).iter().any(|&(va, _, size, _)| va <= lo && lo < va + size);
            mapped.then(|| c.observed_keys(&[(0, lo), (hi, u64::MAX)], live)).flatten()
        });
        ring.flatten().is_none_or(|k| !k.is_empty())
            || !crate::ptcache::keys_in(&[(userd, USERD_SIZE as u64)], live).is_empty()
    }

    /// The keys among `keys` (ascending page keys, FB page numbers and guest-RAM pages with
    /// `ptcache::SYS_KEY`) that channel `chid`'s memory touches, ascending: the doorbell
    /// rule's pieces ([`Self::bar2_observed`]), i.e. its VAS leaves under `root` less the
    /// set-B ranges `exclude` (`WalkCache::observed_keys`), its instance structures and its
    /// USERD. `None` when the channel or the walk of its root is unknown.
    fn channel_keys(&self, chid: u32, root: u64, exclude: &[(u64, u64)], keys: &[u64]) -> Option<Vec<u64>> {
        let ch = self.ctrl.channels.channel(chid)?;
        let mut out = self
            .fb
            .with_walk(Target::Fb(root), |c| c.observed_keys(exclude, keys))
            .flatten()?;
        let mut pieces: Vec<(Target, u64)> = ch.structures.to_vec();
        if let Some(u) = ch.userd {
            pieces.push((u, USERD_SIZE as u64));
        }
        out.extend(crate::ptcache::keys_in(&pieces, keys));
        out.sort_unstable();
        out.dedup();
        Some(out)
    }

    /// A doorbell the usermode page's reactor took (um_page.rs): the channel its value names
    /// is rung, as a trapped write of the value would ring it. `hint` None is the reactor's
    /// follow-up or watchdog scan: every channel whose GPPut advanced is rung, as the
    /// token-less ioeventfd path rings them; it first checks without the BAR2 sync that a
    /// doorbell pays, and does nothing when no channel is pending. Returns the channels
    /// rung and the notes.
    pub fn doorbell_from_page(&mut self, mem: &GuestMemory, hint: Option<u32>) -> (usize, Vec<String>) {
        if let Some(v) = hint {
            self.bar2_before_ring(mem, Some(v));
            let mut gm = crate::channel::GpuMem {
                fb: &mut self.fb,
                sys: mem,
            };
            let mut notes = self.ctrl.doorbell(&mut gm, v);
            notes.extend(self.uvm_answers(mem));
            notes.extend(self.scan_channel_errors(mem, false));
            return (1, notes);
        }
        let pending = self.pending_channels(mem);
        if pending.is_empty() {
            return (0, Vec::new());
        }
        (pending.len(), self.ring_pending(mem, &pending))
    }

    fn pending_channels(&mut self, mem: &GuestMemory) -> Vec<u32> {
        self.ctrl.pending_channels(&crate::channel::GpuMem {
            fb: &mut self.fb,
            sys: mem,
        })
    }

    /// The channels rung within `age` that have a doorbell unrung.
    pub fn pending_within(&mut self, mem: &GuestMemory, age: std::time::Duration) -> Vec<u32> {
        let gm = crate::channel::GpuMem { fb: &mut self.fb, sys: mem };
        self.ctrl.channels.pending_within(&gm, age, &[])
    }

    /// Whether the device ran a channel itself within `age`.
    pub fn ran_within(&self, age: std::time::Duration) -> bool {
        self.ctrl.channels.ran_within(age)
    }

    /// A token-less doorbell from the ioeventfd path (device.rs): ring every channel with
    /// newly published GPFIFO entries (`Dispatcher::doorbell_pending`).
    pub fn doorbell_pending(&mut self, mem: &GuestMemory) -> Vec<String> {
        crate::latework::begin();
        let pending = self.pending_channels(mem);
        self.ring_pending(mem, &pending)
    }

    /// Ring the channels `pending`. Finding them reads each channel's GPPut in VRAM, a bus
    /// round trip, so the callers do it once.
    pub(crate) fn ring_pending(&mut self, mem: &GuestMemory, pending: &[u32]) -> Vec<String> {
        self.bar2_before_ring_chids(mem, pending);
        let mut gm = crate::channel::GpuMem {
            fb: &mut self.fb,
            sys: mem,
        };
        let mut notes = self.ctrl.ring_pending(&mut gm, pending);
        notes.extend(self.uvm_answers(mem));
        notes.extend(self.scan_channel_errors(mem, false));
        notes
    }

    /// Find RMARGS through the libos init arguments, link the queues on the first
    /// doorbell, then answer everything in the command queue.
    fn service_queues(&mut self, mem: &GuestMemory, libos_args_pa: u64) -> Vec<String> {
        let mut notes = Vec::new();
        if self.host_control_error().is_some() || self.pending_host.is_some() {
            return notes;
        }
        if self.queues.is_none() && self.auto_guest && !self.detect_guest(mem, libos_args_pa, &mut notes) {
            notes.push("queues: not linked (the guest's ABI is not known yet)".into());
            return notes;
        }
        if self.transport == GspTransport::MsgqV2 && self.queues.is_none() {
            // Message queue v2 links when GSP-RM starts (`gsp_started`); a doorbell before
            // that is the CPU's msgqTxCreate at construction (msgq.c:175-177 of 615).
            notes.push("queues: not linked yet (615 transport: they link when GSP-RM starts)".into());
            return notes;
        }
        if self.queues.is_none() {
            match self.link_queues(mem, libos_args_pa) {
                Ok(n) => notes.extend(n),
                Err(e) => {
                    notes.push(format!("queues: {e}"));
                    return notes;
                }
            }
        }
        let pages = std::mem::take(&mut self.pages);
        let mut queues = self.queues.take().expect("linked");
        let before = queues.v2().map(|q| q.write_ptr);
        {
            let qm = QueueMemory::new(mem, &pages);
            notes.extend(queues.retry_held(&qm));
            if self.host_control.is_some() {
                if let Some(error) = queues.v2().and_then(|q| q.failed.clone()) {
                    self.host_fault = Some(error);
                }
            }
            loop {
                if self.host_control_error().is_some() {
                    break;
                }
                let mut msg = match queues.receive(&qm) {
                    Ok(Some(m)) => m,
                    Ok(None) => break,
                    Err(e) => {
                        notes.push(format!("receive: {e}"));
                        break;
                    }
                };
                // A rejected element (msgq.rs `Rejection`) is never dispatched. Its
                // error reply goes to the request it belongs to: a torn continuation
                // record ends the request being assembled.
                if let Some(to) = msg.reply_to() {
                    let rej = msg.rejected.take().expect("rejected");
                    notes.push(format!("rx seq {} rejected: {}", msg.seq_num, rej.reason));
                    let target = match to {
                        ReplyTo::Itself => Some((msg.header, msg.gmcapi)),
                        ReplyTo::PendingRequest => {
                            self.pending.take().map(|(p, _)| (p.header, p.gmcapi))
                        }
                        ReplyTo::Nobody => None,
                    };
                    if let Some((h, gmcapi)) = target {
                        let reply_sequence = gmcapi
                            .as_ref()
                            .map_or(u64::from(h.sequence), |g| g.sequence);
                        let sent = match gmcapi {
                            Some(g) => queues.send_gmcapi_response(&qm, &g, rej.status, &[]),
                            None => queues.send(&qm, &RpcHeader::reply(&h, rej.status, 0), &[]),
                        };
                        match sent {
                            Ok(seq) => notes.push(format!(
                                "tx seq {seq} reply {} sequence {} result {:#x} (rejected request)",
                                rpc::function_name(h.function),
                                reply_sequence,
                                rej.status
                            )),
                            Err(e) => notes.push(format!("send: {e}")),
                        }
                    }
                    continue;
                }
                // Large RPCs arrive as a first record plus CONTINUATION_RECORDs whose
                // payloads continue the buffer (rpc.c:2058-2244); reassemble them.
                if msg.header.function == rpc::FN_CONTINUATION_RECORD {
                    if let Some((mut first, needed)) = self.pending.take() {
                        first.payload.extend_from_slice(&msg.payload);
                        if first.payload.len() < needed {
                            notes.push(format!(
                                "continuation: {}/{} bytes",
                                first.payload.len(),
                                needed
                            ));
                            self.pending = Some((first, needed));
                            continue;
                        }
                        notes.push(format!(
                            "continuation: request complete, {} bytes",
                            first.payload.len()
                        ));
                        msg = first;
                    } else {
                        notes.push("continuation record without a pending request".into());
                        continue;
                    }
                } else {
                    let size_at = |o: usize| {
                        u32::from_le_bytes(msg.payload[o..o + 4].try_into().unwrap()) as usize
                    };
                    let needed = match msg.header.function {
                        rpc::FN_GSP_RM_CONTROL
                            if msg.payload.len() >= v::RM_CONTROL_PARAMS_SIZE + 4 =>
                        {
                            crate::ver::rm_control().params + size_at(v::RM_CONTROL_PARAMS_SIZE)
                        }
                        rpc::FN_GSP_RM_ALLOC
                            if msg.payload.len() >= v::RM_ALLOC_PARAMS_SIZE + 4 =>
                        {
                            v::RM_ALLOC_PARAMS + size_at(v::RM_ALLOC_PARAMS_SIZE)
                        }
                        // A page list above maxRpcSize arrives split too (_issuePteDescRpc,
                        // rpc.c:2334-2347 of 615): the fixed part plus pteDesc.length PFNs.
                        crate::gspmem::FN_ALLOC_MEMORY => {
                            crate::gspmem::alloc_memory_size(&msg.payload).unwrap_or(0)
                        }
                        _ => 0,
                    };
                    // The parameters' size sizes the reply too: a size no reply can carry is
                    // refused before anything is allocated for it.
                    if needed > MAX_REQUEST {
                        notes.push(format!(
                            "{}: {needed} bytes, more than a reply can carry ({MAX_REQUEST}): refused",
                            rpc::function_name(msg.header.function)
                        ));
                        let refused = RpcHeader::reply(&msg.header, crate::msgq::NV_ERR_INVALID_PARAM_STRUCT, 0);
                        if let Err(e) = queues.send(&qm, &refused, &[]) {
                            notes.push(format!("send: {e}"));
                        }
                        continue;
                    }
                    // Only a first record at the maxRpcSize cap can be split (rpc.c:2082-2092);
                    // client allocations legitimately carry fewer bytes than paramsSize.
                    if msg.header.length as usize >= crate::ver::element_layout().max_rpc_size()
                        && needed > msg.payload.len()
                    {
                        notes.push(format!(
                            "large request {}: {} of {needed} bytes, waiting for continuation records",
                            rpc::function_name(msg.header.function),
                            msg.payload.len()
                        ));
                        self.pending = Some((msg, needed));
                        continue;
                    }
                }
                // A VM that keeps the host driver busy waits here (limits.rs).
                if self.exec.is_some() {
                    crate::limits::host_time().pause();
                }
                let h = msg.header;
                let sequence = msg
                    .gmcapi
                    .as_ref()
                    .map_or(u64::from(h.sequence), |g| g.sequence);
                let integrity = if self.transport == GspTransport::MsgqV2 {
                    "framing"
                } else {
                    "checksum"
                };
                let t_rpc = crate::profile::on().then(std::time::Instant::now);
                // The device lock's work table and the hold's tags (dlock.rs).
                let work = crate::dlock::stats_enabled().then(|| {
                    (
                        std::time::Instant::now(),
                        rpc::work_key(h.function, &msg.payload),
                    )
                });
                if self.ctrl.rpc_diagnostics || !msg.checksum_ok {
                    notes.push(format!(
                        "rx seq {} {} ({}) sequence {} length {} {integrity} {}: {}",
                        msg.seq_num,
                        rpc::function_name(h.function),
                        h.function,
                        sequence,
                        h.length,
                        if msg.checksum_ok { "ok" } else { "BAD" },
                        rpc::describe(h.function, &msg.payload)
                    ));
                }
                // B7: a 615 client that did not opt in to the unstable RPC interface
                // speaks GMCAPI only (gmcapi_system_info.h:200-203; boot-exchange.md
                // §3.4): its RM RPCs are refused.
                if msg.gmcapi.is_none() && self.unstable.is_some_and(|o| !o.rpc) {
                    notes.push(format!(
                        "{}: refused, the client did not opt in to RM RPCs (NVGMC_SI_UNSTABLE_INTERFACE_SUPPORT)",
                        rpc::function_name(h.function)
                    ));
                    match queues.send(&qm, &RpcHeader::reply(&h, rpc::NV_ERR_NOT_SUPPORTED, 0), &[]) {
                        Ok(seq) => notes.push(format!("tx seq {seq} reply result {:#x}", rpc::NV_ERR_NOT_SUPPORTED)),
                        Err(e) => notes.push(format!("send: {e}")),
                    }
                    continue;
                }
                if rpc::may_start_an_engine(h.function, &msg.payload) {
                    let t = std::time::Instant::now();
                    crate::bar1pool::sync_untracked(&mut self.fb);
                    crate::dlock::work("rpc", "BAR1 replica merges".into(), t.elapsed());
                }
                let reply: Option<(u32, Vec<u8>)> = match h.function {
                    rpc::FN_GSP_SET_SYSTEM_INFO => {
                        // BAR addresses for BUS_GET_PCI_BAR_INFO come from here.
                        if let Some(bars) = rpc::system_info_bar_addresses(&msg.payload) {
                            self.ctrl.bar_offsets = bars;
                        }
                        self.system_info = Some(msg.payload.clone());
                        None
                    }
                    rpc::FN_SET_REGISTRY => {
                        let entries = rpc::packed_registry(&msg.payload);
                        for (name, value) in &entries {
                            notes.push(format!("registry {name} = {value:?}"));
                        }
                        self.guest_key_warnings(&entries, &mut notes);
                        None
                    }
                    // 615 on: one GMCAPI request in place of the four init RPCs
                    // (docs/caraxes/gsp-transport-615.md §4-5); its id lies above the RPC
                    // function numbers, so a 610 guest never reaches these arms.
                    crate::gmcapi::CMD_GSP_INIT if msg.gmcapi.is_some() => {
                        Some(self.gsp_init(&msg, &mut notes))
                    }
                    crate::gmcapi::CMD_GSP_SUSPEND if msg.gmcapi.is_some() => {
                        // Fire and forget (gmcapi_table.h:109-116 of 615): no response. The
                        // kernel then waits for the processor-suspended bit that libos
                        // sets in the GSP's MAILBOX0 (kernel_gsp.c:5889-5907,
                        // kernel_gsp_tu102.c:218-255 of 615); without it the unload
                        // waits out its timeout.
                        let flags = crate::gspboot::suspend_flags(&msg.payload);
                        self.suspended = Some(flags);
                        let m0 = self.fw.read32(GSP_MAILBOX0).unwrap_or(0);
                        self.fw.write32(GSP_MAILBOX0, m0 | GSP_PROCESSOR_SUSPENDED, mem);
                        notes.push(format!(
                            "gmcapi GSP_SUSPEND flags {}: no response (fire and forget); MAILBOX0 {m0:#x} -> {:#x} (processor suspended)",
                            crate::gspboot::describe_suspend(flags),
                            m0 | GSP_PROCESSOR_SUSPENDED
                        ));
                        None
                    }
                    rpc::FN_SET_GUEST_SYSTEM_INFO => {
                        // The device serves one guest ABI at a time (gsp-abi-610.md (e)); a
                        // guest that announces another version is noted, not refused, so
                        // its failure shows up where its layouts first differ.
                        let guest = rpc::guest_driver_version(&msg.payload);
                        let served = crate::ver::layouts().driver;
                        if guest != served {
                            notes.push(format!(
                                "guest driver {guest:?} is not the served {served} (guest ABI {})",
                                crate::ver::guest()
                            ));
                        }
                        Some((rpc::NV_OK, msg.payload.clone()))
                    }
                    rpc::FN_GET_GSP_STATIC_INFO => {
                        let (info, labels) = rpc::build_static_info(
                            self.chip.data(),
                            &self.identity,
                            self.wpr.as_ref(),
                            &self.layout,
                        );
                        for l in labels {
                            notes.push(format!(
                                "static-info {} = {} [{}]",
                                l.field, l.value, l.source
                            ));
                        }
                        Some((rpc::NV_OK, crate::ver::static_info_for_guest(info)))
                    }
                    rpc::FN_GSP_RM_CONTROL => {
                        // rpc_gsp_rm_control_v03_00 (docs/caraxes/gsp-abi-610.md) in the
                        // guest's frame: the params at 40, or at 24 for 570.144
                        // (crate::ver::RmControlFrame).
                        let p = &msg.payload;
                        let w = |o: usize| dword(p, o);
                        let (h_object, cmd, size) = (
                            w(v::RM_CONTROL_H_OBJECT),
                            w(v::RM_CONTROL_CMD),
                            w(v::RM_CONTROL_PARAMS_SIZE) as usize,
                        );
                        let frame = crate::ver::rm_control();
                        let at = frame.params;
                        let params = p.get(at..at + size).unwrap_or(&[]);
                        let t_ctl = crate::profile::on().then(std::time::Instant::now);
                        // Controls only newer chips' kernels send come from the chip first
                        // (chip/physical.rs), the rest from the dispatcher.
                        // The event-buffer controls on GSP-side event buffers (gspmem.rs).
                        let gm = self
                            .gspmem
                            .control(w(v::RM_CONTROL_H_CLIENT), h_object, cmd, params)
                            .map(|r| crate::ctrl::Answer {
                                status: r.status,
                                params: r.params,
                                label: "guest (GSP-side event buffer, gspmem.rs)",
                                note: r.note,
                            });
                        // The new USERD of a channel migration (a direct or deferred
                        // UpdateChannelInfo): the memory the kernel registered with GSP first
                        // (deferred_api.c:345-378), with the GPGet the guest left in it.
                        self.ctrl.migration_userd = crate::deferred::migration_bundle(cmd, params).map(|info| {
                            let r = self
                                .gspmem
                                .memories
                                .get(&(info.h_client, info.h_userd_memory))
                                .ok_or_else(|| format!("hUserdMemory {:#x} is not registered with GSP", info.h_userd_memory))?;
                            let t = crate::gspmem::registered_target(r, info.userd_offset, 512)?;
                            let at = match t {
                                crate::fb::Target::Fb(pa) => crate::fb::Target::Fb(pa + 0x88),
                                crate::fb::Target::Sys(pa) => crate::fb::Target::Sys(pa + 0x88),
                                other => other,
                            };
                            let get = crate::channel::GpuMem { fb: &mut self.fb, sys: mem }
                                .read_u32(at)
                                .ok_or_else(|| format!("the new USERD {t:?} is unreadable"))?;
                            Ok((t, get))
                        });
                        let mut a = match gm
                            .or_else(|| crate::chip::physical::answer(self.chip.data(), cmd, params))
                        {
                            Some(a) => a,
                            None => {
                                let service = self.host_control.as_ref().filter(|_| {
                                    self.transport == GspTransport::MsgqV2 && msg.gmcapi.is_none()
                                        && params.len() == size && at.checked_add(size).is_some_and(|end| end <= p.len())
                                });
                                match self.ctrl.begin_control(w(v::RM_CONTROL_H_CLIENT), h_object, cmd, params, service) {
                                    Ok(a) => a,
                                    Err(crate::ctrl::ControlFlow::Deferred(request)) => {
                                        self.pending_host = Some(PendingHostControl {
                                            request, header: h, prefix: p[..at].to_vec(), frame,
                                            client: w(v::RM_CONTROL_H_CLIENT), object: h_object, size,
                                            records: None, rpc_started: t_rpc, control_started: t_ctl,
                                        });
                                        if let Some((start, key)) = work {
                                            crate::dlock::work("rpc prepare", key.into(), start.elapsed());
                                        }
                                        break;
                                    }
                                    Err(crate::ctrl::ControlFlow::Failed(error)) => {
                                        self.host_fault = Some(error);
                                        break;
                                    }
                                }
                            }
                        };
                        if let Some(error) = self.host_control_error() {
                            self.host_fault = Some(error);
                            break;
                        }
                        if cmd == crate::recorded::FIFO_WINDOWS_1111 {
                            let line = self.kmd_runlist_note(mem, w(v::RM_CONTROL_H_CLIENT), params);
                            notes.push(line);
                        }
                        // A recorded ZCULL BIND is on the host context (or taken back from
                        // it) before the reply, as on the card (zcull.rs).
                        if cmd == v::CMD_GR_CTXSW_ZCULL_BIND {
                            let mut gm = crate::channel::GpuMem { fb: &mut self.fb, sys: mem };
                            notes.extend(self.ctrl.zcull_apply(&mut gm));
                        }
                        if !self.ctrl.dstate.rc.resumed.is_empty() {
                            let mut gm = crate::channel::GpuMem { fb: &mut self.fb, sys: mem };
                            notes.extend(self.ctrl.start_resumed(&mut gm));
                        }
                        self.restart_faults();
                        if self.rusd.enabled() && a.status == rpc::NV_OK {
                            if cmd == v::CMD_INTERNAL_INIT_USER_SHARED_DATA {
                                let abi = crate::ver::guest();
                                let fb = self.ctrl.profile.fb_bytes;
                                let f = crate::rusd::Facts {
                                    bar1_kib: 0x4_0000,
                                    bar1_avail_kib: 0x3_9F80,
                                    pma_total: fb,
                                    pma_free: fb - fb / 8,
                                };
                                match crate::rusd::Rusd::decode_init(abi, params)
                                    .and_then(|(init, pa)| self.rusd.init(mem, abi, init, pa, &f)) {
                                    Ok(note) => notes.push(note),
                                    Err(error) => {
                                        a.status = v::NV_ERR_INVALID_ARGUMENT;
                                        a.note = format!("rusd: init refused: {error}");
                                        a.label = "guest (RUSD validation)";
                                    }
                                }
                            } else if cmd == v::CMD_INTERNAL_USER_SHARED_DATA_SET_DATA_POLL {
                                let poll = params.get(..12).ok_or("truncated RUSD polling parameters")
                                    .map(|p| (u64::from_le_bytes(p[..8].try_into().unwrap()), u32::from_le_bytes(p[8..12].try_into().unwrap())));
                                match poll.and_then(|(mask, interval)| self.rusd.set_poll(mask, interval).map_err(|_| "invalid RUSD internal polling interval").map(|()| (mask, interval))) {
                                    Ok((mask, interval)) => notes.push(format!("rusd: poll mask {mask:#x}, interval {interval} ms")),
                                    Err(error) => {
                                        a.status = v::NV_ERR_INVALID_ARGUMENT;
                                        a.note = format!("rusd: poll refused: {error}");
                                        a.label = "guest (RUSD validation)";
                                    }
                                }
                            }
                        }
                        if let Some(t) = t_ctl {
                            crate::profile::record(
                                crate::profile::Key::Control(cmd),
                                t.elapsed(),
                                0,
                                Some(a.status),
                                a.label,
                            );
                        }
                        if self.ctrl.rpc_diagnostics
                            || a.status != rpc::NV_OK
                            || a.label == "unanswered"
                        {
                            notes.push(format!(
                                "ctrl {cmd:#x}: {} -> status {:#x} [{}]",
                                a.note, a.status, a.label
                            ));
                        }
                        if a.label == "unanswered" && self.unanswered.len() < MAX_UNANSWERED {
                            self.unanswered.push(a.note.clone());
                        }
                        if cmd & v::CMD_GSS_LEGACY_BIT != 0 && frame.rmctrl_flags.is_some() {
                            let flags = crate::nvml::legacy_reply_flags(cmd, a.status);
                            if flags != 0 {
                                notes.push(format!("ctrl {cmd:#x}: reply rmctrlFlags {flags:#x} (the guest caches it)"));
                            }
                        }
                        let reply = Self::control_reply(p[..at.min(p.len())].to_vec(), frame, cmd, size, a);
                        Some((rpc::NV_OK, reply))
                    }
                    rpc::FN_GSP_RM_ALLOC => {
                        // rpc_gsp_rm_alloc_v03_00 (docs/caraxes/gsp-abi-610.md). The alloc
                        // status goes into rpc_result as well (gsp-rpc-protocol.md §5).
                        let p = &msg.payload;
                        let w = |o: usize| dword(p, o);
                        let (h_parent, h_object, h_class, size) = (
                            w(v::RM_ALLOC_H_PARENT),
                            w(v::RM_ALLOC_H_OBJECT),
                            w(v::RM_ALLOC_H_CLASS),
                            w(v::RM_ALLOC_PARAMS_SIZE) as usize,
                        );
                        let at = v::RM_ALLOC_PARAMS;
                        // The parameters follow the fixed part in the slot even when
                        // `length` does not count them (msgq.rs `slot_payload`).
                        let params = p
                            .get(at..at + size)
                            .or_else(|| msg.slot_payload.get(at..at + size))
                            .unwrap_or(&[]);
                        // A guest whose parameters for this class differ from the layout
                        // the device handles (a 570.144 guest's channel and VA space
                        // allocations): translated here, and the answer back below.
                        let translated = crate::ver::alloc_params_to_device(h_class, params);
                        let params: &[u8] = translated.as_deref().unwrap_or(params);
                        let h_client = w(v::RM_ALLOC_H_CLIENT);
                        // hObject 0 (NV01_NULL_OBJECT): RM assigns the handle before the
                        // class sees the request and returns it in the reply
                        // (`Dispatcher::assign_handle`); a root class names the client.
                        let is_root = h_class == v::NV01_ROOT
                            || h_class == v::NV01_ROOT_NON_PRIV
                            || h_class == v::NV01_ROOT_CLIENT;
                        let assigned = (h_object == 0)
                            .then(|| self.ctrl.assign_handle(h_client, h_class))
                            .flatten();
                        let (h_client, h_object) = match assigned {
                            Some(h) if is_root => (h, h),
                            Some(h) => (h_client, h),
                            None => (h_client, h_object),
                        };
                        if let Some(h) = assigned {
                            notes.push(format!(
                                "alloc {h_class:#x} with hObject 0: handle {h:#x} assigned (RM's clientAssignResourceHandle)"
                            ));
                        }
                        let t_alloc = crate::profile::on().then(std::time::Instant::now);
                        // The event-buffer classes the 615 event import allocates on GSP
                        // (gspmem.rs) are checked against the registered memory first.
                        // Classes GSP-RM would refuse are refused first (classes.rs).
                        let under_channel = self
                            .ctrl
                            .channels
                            .channels()
                            .any(|c| c.h_client == h_client && c.h_object == h_parent);
                        let refused =
                            crate::classes::refusal(self.chip.data(), h_class, under_channel);
                        let a = match refused {
                            Some((status, note)) => crate::ctrl::Answer {
                                status,
                                params: params.to_vec(),
                                label: "synthesized (refused as GSP-RM refuses it, classes.rs)",
                                note,
                            },
                            None => match self
                            .gspmem
                            .alloc(h_client, h_parent, h_object, h_class, params)
                        {
                            Some(r) => crate::ctrl::Answer {
                                status: r.status,
                                params: r.params,
                                label: "guest (GSP-side event buffer, gspmem.rs)",
                                note: r.note,
                            },
                            None => self.ctrl.alloc(h_client, h_object, h_parent, h_class, params),
                        },
                        };
                        // The KMD's runlist queues (class 0xB297): engine type and two words,
                        // for the diagnostic of control 0x20801111 only; at most 64 kept.
                        if h_class == 0xB297 && a.status == rpc::NV_OK && params.len() >= 12 && self.kmd_queues.len() < 64 {
                            let word = |o: usize| u32::from_le_bytes(params[o..o + 4].try_into().unwrap());
                            self.kmd_queues.insert((h_client, h_object), [word(0), word(4), word(8)]);
                        }
                        if let Some(t) = t_alloc {
                            crate::profile::record(
                                crate::profile::Key::Alloc(h_class),
                                t.elapsed(),
                                0,
                                Some(a.status),
                                a.label,
                            );
                            // A guest client's root: one per process that opens the GPU.
                            if h_class == v::NV01_ROOT && a.status == rpc::NV_OK {
                                crate::profile::client_open(h_client);
                            }
                        }
                        notes.push(format!(
                            "alloc: {} -> status {:#x} [{}]",
                            a.note, a.status, a.label
                        ));
                        // A new channel's USERD: GSP-RM clears the USERD it is handed at
                        // channel creation (measured on the host, execution.md §3), so the
                        // fake GSP does the same. Without it a re-created channel on the
                        // same USERD page starts with the physical GPU's last GPGet
                        // (measured 2026-09-23, run 10: GPGet 1 == GPPut 1, nothing ran).
                        let new_channel = self
                            .ctrl
                            .channels
                            .channels()
                            .find(|c| c.h_client == h_client && c.h_object == h_object)
                            .map(|c| (c.chid, c.userd));
                        if let Some((chid, Some(userd))) = new_channel {
                            let mut gm = crate::channel::GpuMem {
                                fb: &mut self.fb,
                                sys: mem,
                            };
                            let ok = gm.write(userd, &[0u8; USERD_SIZE]);
                            notes.push(format!(
                                "chid {chid}: USERD {userd:?} cleared ({USERD_SIZE} bytes, as GSP-RM does at channel creation): {ok} [synthesized]"
                            ));
                        }
                        // A video object the mirror deferred (mirror.rs
                        // `place_video_object`): placed on the host now.
                        let mut a = a;
                        if a.status == rpc::NV_OK {
                            let (n, refused) = self
                                .ctrl
                                .place_video_object(h_client, h_parent, h_object, h_class);
                            notes.extend(n);
                            if refused {
                                // Fail closed: the guest's encoder/decoder open fails cleanly.
                                a.status = crate::rpc::NV_ERR_NOT_SUPPORTED;
                            }
                        }
                        let mut reply = p[..at.min(p.len())].to_vec();
                        reply.resize(at, 0);
                        let st = v::RM_ALLOC_STATUS;
                        reply[st..st + 4].copy_from_slice(&a.status.to_le_bytes());
                        if assigned.is_some() && a.status == rpc::NV_OK {
                            // The assigned handle goes back in the reply's header.
                            let o = v::RM_ALLOC_H_OBJECT;
                            reply[o..o + 4].copy_from_slice(&h_object.to_le_bytes());
                            if is_root {
                                let c = v::RM_ALLOC_H_CLIENT;
                                reply[c..c + 4].copy_from_slice(&h_client.to_le_bytes());
                            }
                        }
                        let mut out = crate::ver::alloc_params_to_guest(h_class, &a.params)
                            .unwrap_or(a.params);
                        out.resize(size, 0);
                        reply.extend_from_slice(&out);
                        Some((a.status, reply))
                    }
                    rpc::FN_FREE => {
                        let p = &msg.payload;
                        // rpc_free_v03_00: an NVOS00 {hRoot, hObjectParent, hObjectOld, status}.
                        let w = |o: usize| dword(p, o);
                        let (h_client, h_object) = (w(v::FREE_H_ROOT), w(v::FREE_H_OBJECT));
                        // Mirror builds in flight the free may concern are committed first,
                        // so the free finds them built (execution.md §9.2).
                        {
                            let mut gm = crate::channel::GpuMem {
                                fb: &mut self.fb,
                                sys: mem,
                            };
                            notes.extend(self.ctrl.settle_builds_for_free(&mut gm, h_client, h_object));
                        }
                        let a = self.ctrl.free(h_client, h_object);
                        self.kmd_queues
                            .retain(|(c, h), _| !(*c == h_client && (h_object == h_client || *h == h_object)));
                        // Shadow VA spaces the free handed to the teardown: drop their
                        // cached walks (docs/caraxes/host-resources.md).
                        if let Some(m) = self.ctrl.mirror.as_mut() {
                            for r in m.take_reaped_roots() {
                                self.fb.unwatch_tables(crate::fb::Target::Fb(r));
                            }
                        }
                        // Set-B ranges held until a host TSG's free (mirror.rs `held_at_free`)
                        // went back to set A: map the guest's pages there now, after the host
                        // context at those VAs is gone.
                        {
                            let mut gm = crate::channel::GpuMem {
                                fb: &mut self.fb,
                                sys: mem,
                            };
                            notes.extend(self.ctrl.mirror_resync_released(&mut gm));
                        }
                        if h_object == h_client {
                            crate::profile::client_close(h_client);
                        }
                        notes.push(format!("{} [{}]", a.note, a.label));
                        if let Some(n) = self.gspmem.free(h_client, h_object) {
                            notes.push(format!("free {h_client:#x}/{h_object:#x}: {n} [guest]"));
                        }
                        let mut reply = p.clone();
                        if reply.len() >= v::FREE_SIZE {
                            let st = v::FREE_STATUS;
                            reply[st..st + 4].copy_from_slice(&0u32.to_le_bytes());
                        }
                        Some((rpc::NV_OK, reply))
                    }
                    rpc::FN_DUP_OBJECT => {
                        let mut reply = msg.payload.clone();
                        let w = |o: usize| {
                            u32::from_le_bytes(reply[o..o + 4].try_into().unwrap_or([0; 4]))
                        };
                        let full = (reply.len() >= v::DUP_SIZE)
                            .then(|| self.ctrl.handles_full(w(v::DUP_H_CLIENT), w(v::DUP_H_OBJECT)))
                            .flatten();
                        let status = full.as_ref().map_or(rpc::NV_OK, |r| r.status);
                        let note = if let Some(r) = full {
                            r.why
                        } else if reply.len() >= v::DUP_SIZE {
                            self.ctrl.dup(
                                (w(v::DUP_H_CLIENT), w(v::DUP_H_OBJECT)),
                                (w(v::DUP_H_CLIENT_SRC), w(v::DUP_H_OBJECT_SRC)),
                            )
                        } else {
                            "short payload".into()
                        };
                        if reply.len() >= v::DUP_SIZE {
                            let st = v::DUP_STATUS;
                            reply[st..st + 4].copy_from_slice(&status.to_le_bytes());
                        }
                        notes.push(format!(
                            "dup object: {note}: {} [guest, recorded]",
                            if status == rpc::NV_OK { "ok" } else { "refused" }
                        ));
                        Some((status, reply))
                    }
                    crate::gspmem::FN_ALLOC_MEMORY => {
                        // rpc_alloc_memory_v13_01: GSP-RM creates a memory-list object under
                        // the same handles (mem.c:513-585 of 615); the kernel reads only the
                        // status (rpc.c:3486-3530). Recorded, pages checked (gspmem.rs).
                        let fb_bytes = self.fb_bytes();
                        let (st, note) = self.gspmem.alloc_memory(&msg.payload, mem, fb_bytes);
                        notes.push(note);
                        // One record back, whatever the request's length: the send is
                        // not bidirectional (rpc.c:2362), a continuation would be unread.
                        let n = msg.payload.len().min(crate::gspmem::am_layout().ptes);
                        Some((st, msg.payload[..n].to_vec()))
                    }
                    crate::gsprpc::FN_IDLE_CHANNELS => {
                        // Mirrored completion requires authoritative host RM idle on
                        // the mirror objects. Software completion additionally checks
                        // retained work and readable live USERD pointers.
                        let chans = &self.ctrl.channels;
                        let mirror = self.ctrl.mirror.as_ref();
                        let fb = &mut self.fb;
                        let host_idle = |l: &[(u32, u32)], f: u32, t: u32| {
                            mirror.and_then(|m| m.idle_channels(chans, l, f, t))
                        };
                        let (st, note) = crate::gsprpc::idle_channels(&msg.payload, |c, h| {
                            let ch = chans.channels().find(|x| x.h_client == c && x.h_object == h)?;
                            let word = |off: u64| match ch.userd {
                                Some(crate::fb::Target::Fb(pa)) => pa.checked_add(off).map(crate::fb::Target::Fb),
                                Some(crate::fb::Target::Sys(pa)) => pa.checked_add(off).map(crate::fb::Target::Sys),
                                _ => None,
                            };
                            let gm = crate::channel::GpuMem { fb: &mut *fb, sys: mem };
                            // NV_RAMUSERD GP_GET 0x88, GP_PUT 0x8C (clc46f.h:61-62).
                            let (get, put) = if ch.mirrored { (0, 0) }
                                else { (gm.read_u32(word(0x88)?)?, gm.read_u32(word(0x8C)?)?) };
                            Some(crate::gsprpc::ChannelIdle {
                                chid: ch.chid,
                                mirrored: ch.mirrored,
                                gp_get: get,
                                gp_put: put,
                                software_busy: !ch.mirrored && chans.software_channel_idle(ch.chid) != Some(true),
                            })
                        }, host_idle);
                        notes.push(note);
                        Some((st, msg.payload.clone()))
                    }
                    crate::gsprpc::FN_GPU_EXEC_REG_OPS => {
                        // The device's own identity registers only; never a host register.
                        let id = self.chip.data().identity;
                        let (st, out, note) = crate::gsprpc::exec_reg_ops(&msg.payload, |off| match off {
                            0x0 => Some(id.boot_0),
                            0x4 => Some(id.boot_1),
                            0xA00 => Some(id.boot_42),
                            _ => None,
                        });
                        notes.push(note);
                        Some((st, out))
                    }
                    crate::gsprpc::FN_DUMP_PROTOBUF_COMPONENT => {
                        let (st, out, note) = crate::gsprpc::dump_protobuf_component(&msg.payload);
                        notes.push(note);
                        Some((st, out))
                    }
                    crate::gsprpc::FN_ECC_NOTIFIER_WRITE_ACK => {
                        // Asynchronous, no reply (rpc.c:11166-11184 of 615): the kernel's
                        // answer to ECC_POSSIBLE_ERR_FAST_PATH, which the device never sends.
                        notes.push("ecc notifier write ack: consumed, no reply (asynchronous) [guest]".into());
                        None
                    }
                    crate::gsprpc::FN_MAP_MEMORY_DMA | crate::gsprpc::FN_UNMAP_MEMORY_DMA => {
                        let (st, note) = crate::gsprpc::map_memory_dma(h.function);
                        notes.push(note);
                        Some((st, msg.payload.clone()))
                    }
                    crate::gsprpc::FN_UNLOADING_GUEST_DRIVER => {
                        // The 610 and nova-core (r570) unload: the facts of GSP_SUSPEND as
                        // an RPC (rpc_unloading_guest_driver_v1F_07: bInPMTransition,
                        // bGc6Entering, newLevel), answered NV_OK, then the same
                        // processor-suspended bit (rpc-functions.md §4.3).
                        let p = &msg.payload;
                        let m0 = self.fw.read32(GSP_MAILBOX0).unwrap_or(0);
                        self.fw.write32(GSP_MAILBOX0, m0 | GSP_PROCESSOR_SUSPENDED, mem);
                        notes.push(format!(
                            "unloading guest driver: bInPMTransition {} bGc6Entering {} newLevel {}; MAILBOX0 {m0:#x} -> {:#x} (processor suspended) [guest]",
                            p.first().copied().unwrap_or(0),
                            p.get(1).copied().unwrap_or(0),
                            u32::from_le_bytes(p.get(4..8).and_then(|s| s.try_into().ok()).unwrap_or([0; 4])),
                            m0 | GSP_PROCESSOR_SUSPENDED
                        ));
                        Some((rpc::NV_OK, msg.payload.clone()))
                    }
                    rpc::FN_INIT_GSP_TRACE_CRASH_BUFFER => {
                        let p = &msg.payload;
                        let (a, s) = (v::CRASH_BUFFER_PA, v::CRASH_BUFFER_SIZE);
                        let (pa, size) = (qword(p, a), dword(p, s));
                        self.ctrl.crash_buffer = Some((pa, size));
                        notes.push(format!("init gsp trace crash buffer: pa {pa:#x} size {size:#x} [guest, recorded]"));
                        Some((rpc::NV_OK, msg.payload.clone()))
                    }
                    rpc::FN_UPDATE_BAR_PDE => {
                        // rpc_update_bar_pde_v15_00: barType, entryValue, entryLevelShift.
                        let p = &msg.payload;
                        let (b, e, s) = (
                            v::BAR_PDE_BAR_TYPE,
                            v::BAR_PDE_ENTRY_VALUE,
                            v::BAR_PDE_LEVEL_SHIFT,
                        );
                        let (bar, entry, shift) = (dword(p, b), qword(p, e), dword(p, s));
                        // BAR_2: the value is PDE3[0] of the root at bar2PdeBase.
                        let bar2 = bar == v::BAR_PDE_BAR_TYPE_BAR2;
                        let root = if bar2 {
                            self.bar_root(3)
                        } else {
                            self.bar_root(1)
                        };
                        if bar2 {
                            self.ctrl.bar2_pde = Some(entry);
                        } else {
                            self.ctrl.bar1_pde = Some(entry);
                        }
                        let stored = root.map(|r| self.fb.write_u64(r, entry)).unwrap_or(false);
                        notes.push(format!(
                            "update bar pde: barType {bar} entryValue {entry:#x} levelShift {shift} -> PDE3[0] at {:?} stored {stored} [guest]",
                            root
                        ));
                        Some((rpc::NV_OK, msg.payload.clone()))
                    }
                    _ => {
                        if self.unanswered.len() < MAX_UNANSWERED {
                            self.unanswered.push(format!(
                                "{} {}",
                                rpc::function_name(h.function),
                                rpc::describe(h.function, &msg.payload)
                            ));
                        }
                        Some((rpc::NV_ERR_NOT_SUPPORTED, msg.payload.clone()))
                    }
                };
                if let Some(error) = self.host_control_error() {
                    self.host_fault = Some(error);
                    break;
                }
                if let Some((result, payload)) = reply {
                    if let Some(g) = msg.gmcapi {
                        // A GMCAPI response is one MCTP/NVDM element (possibly spanning
                        // several queue slots), never an RM continuation series. Preserve
                        // the request's full 64-bit sequence for the kernel's waiter.
                        match queues.send_gmcapi_response(&qm, &g, result, &payload) {
                            Ok(seq) => {
                                if self.ctrl.rpc_diagnostics || result != rpc::NV_OK {
                                    notes.push(format!(
                                        "tx seq {seq} reply {} sequence {} result {result:#x} length {}",
                                        crate::gmcapi::command_name(g.id()),
                                        g.sequence,
                                        crate::gmcapi::HEADER_SIZE + payload.len()
                                    ));
                                }
                            }
                            Err(e) => notes.push(format!("send: {e}")),
                        }
                    } else {
                        // The reply takes the request's shape: at most 65520 bytes per record,
                        // continuation records with the following sequence numbers.
                        let max_rpc: usize = crate::ver::element_layout().max_rpc_size();
                        let first_len = payload.len().min(max_rpc - v::RPC_HEADER_SIZE);
                        let hdr = RpcHeader::reply(&h, result, first_len);
                        match queues.send(&qm, &hdr, &payload[..first_len]) {
                            Ok(seq) => {
                                if self.ctrl.rpc_diagnostics || result != rpc::NV_OK {
                                    notes.push(format!(
                                        "tx seq {seq} reply {} sequence {} result {result:#x} length {}",
                                        rpc::function_name(h.function),
                                        h.sequence,
                                        hdr.length
                                    ));
                                }
                            }
                            Err(e) => notes.push(format!("send: {e}")),
                        }
                        let mut sent = first_len;
                        let mut sequence = h.sequence;
                        while sent < payload.len() {
                            let chunk = (payload.len() - sent).min(max_rpc - v::RPC_HEADER_SIZE);
                            sequence = sequence.wrapping_add(1);
                            let cont = RpcHeader {
                                function: rpc::FN_CONTINUATION_RECORD,
                                sequence,
                                ..RpcHeader::reply(&h, result, chunk)
                            };
                            match queues.send(&qm, &cont, &payload[sent..sent + chunk]) {
                                Ok(seq) => {
                                    if self.ctrl.rpc_diagnostics || result != rpc::NV_OK {
                                        notes.push(format!(
                                            "tx seq {seq} continuation sequence {sequence} length {}",
                                            cont.length
                                        ));
                                    }
                                }
                                Err(e) => {
                                    notes.push(format!("send continuation: {e}"));
                                    break;
                                }
                            }
                            sent += chunk;
                        }
                    }
                }
                if let Some((t_work, work_key)) = work {
                    let spent = t_work.elapsed();
                    if spent >= std::time::Duration::from_millis(1) {
                        crate::dlock::tag(|| format!("rpc {work_key} {} ms", spent.as_millis()));
                    }
                    crate::dlock::work("rpc", work_key.into(), spent);
                }
                if let Some(t) = t_rpc {
                    crate::profile::record(
                        crate::profile::Key::Rpc(h.function),
                        t.elapsed(),
                        0,
                        None,
                        "",
                    );
                }
            }
            if queues.held() > 0 {
                notes.push(format!(
                    "status queue full: {} element(s) held for the next doorbell",
                    queues.held()
                ));
            }
        }
        let visible = queues.v2().map(|q| q.write_ptr) != before;
        let held = queues.held() != 0;
        self.pages = pages;
        self.queues = Some(queues);
        if self.async_status_pending && visible && self.host_control_error().is_none() {
            self.status_available();
        }
        if !held {
            self.async_status_pending = false;
        }
        notes.extend(self.wake_preempted(mem));
        notes
    }

    /// The guest switched a TSG off in this pass and it is off the engine (rc.rs
    /// `switch_group`): the guest's listener on RUNLIST_PREEMPT_COMPLETE hears it, with the
    /// event the request named. The Windows kernel driver waits 2 s for that and then resets
    /// the channel.
    fn wake_preempted(&mut self, mem: &GuestMemory) -> Vec<String> {
        let events = std::mem::take(&mut self.ctrl.dstate.rc.preempted);
        let items: Vec<_> = events
            .iter()
            .filter_map(|event| {
                self.ctrl
                    .listeners
                    .wake(nvrm_sys::NV2080_NOTIFIERS_RUNLIST_PREEMPT_COMPLETE, &event.to_le_bytes())
            })
            .collect();
        if items.is_empty() {
            return Vec::new();
        }
        self.post_unsolicited(mem, &items)
    }

    fn link_queues(
        &mut self,
        mem: &GuestMemory,
        libos_args_pa: u64,
    ) -> Result<Vec<String>, String> {
        let mut notes = Vec::new();
        let rmargs = Self::find_rmargs(mem, libos_args_pa, &mut notes)?;
        // MESSAGE_QUEUE_INIT_ARGUMENTS of message queue v0 (570 keeps 610's four fields).
        use crate::ver::v610::{
            MQ_CMD_QUEUE_OFFSET, MQ_PAGE_TABLE_ENTRY_COUNT, MQ_SHARED_MEM_PA, MQ_STAT_QUEUE_OFFSET,
        };
        let shared = mem
            .read_u64(rmargs + MQ_SHARED_MEM_PA)
            .ok_or("RMARGS not mapped")?;
        let count = mem
            .read_u32(rmargs + MQ_PAGE_TABLE_ENTRY_COUNT)
            .unwrap_or(0);
        let cmd_off = mem.read_u64(rmargs + MQ_CMD_QUEUE_OFFSET).unwrap_or(0);
        let stat_off = mem.read_u64(rmargs + MQ_STAT_QUEUE_OFFSET).unwrap_or(0);
        notes.push(format!(
            "rmargs: sharedMemPhysAddr {shared:#x} pages {count} cmdQueueOffset {cmd_off:#x} statQueueOffset {stat_off:#x}"
        ));
        // The status queue holds its header page and at least one slot.
        if count == 0 || count > 4096 || stat_off.saturating_add(0x2000) > count as u64 * 4096 {
            return Err(format!(
                "implausible queue arguments: {count} pages, status at {stat_off:#x}"
            ));
        }
        let pages = QueueMemory::read_page_table(mem, shared, count)
            .ok_or("queue page table not mapped")?;
        let stat_size = (count as u64 * 4096 - stat_off) as u32;
        let mut queues = {
            let qm = QueueMemory::new(mem, &pages);
            QueueState::link(&qm, cmd_off, stat_off, stat_size)?
        };
        notes.push(format!(
            "queues linked: cmd {:?}; status header written (size {:#x}, {} slots)",
            queues.cmd, stat_size, queues.stat.msg_count
        ));
        // 610 or older: the frame of the first element the CPU queued before its doorbell
        // (the events below and every element after depend on it).
        let first = queues.peek_first(&QueueMemory::new(mem, &pages)).unwrap_or_default();
        self.guest_from_frame(&first, &mut notes);
        // GSP_INIT_DONE: function 0x1001, sequence 0, rpc_result 0, bIsD3Hot = 0; for a 570
        // or 580 guest (nova-core, nvdriver) an empty GSP_RUN_CPU_SEQUENCER first (ver::link_events).
        for (function, payload) in crate::ver::link_events(crate::ver::older_guest()) {
            let sent = {
                let qm = QueueMemory::new(mem, &pages);
                queues.send(&qm, &RpcHeader::event(function, payload.len()), &payload)
            };
            let name = rpc::function_name(function);
            match sent {
                Ok(seq) => notes.push(format!("tx seq {seq} event {name} ({} bytes)", payload.len())),
                Err(e) => notes.push(format!("send {name}: {e}")),
            }
        }
        self.pages = pages;
        self.queues = Some(queues);
        Ok(notes)
    }
}

/// The GSP falcon's MAILBOX0 (NV_PGSP_FALCON_MAILBOX0, turing/tu102/dev_gsp.h) and the
/// `INTERRUPT_PROCESSOR_SUSPENDED_VALUE` libos reports in it (kernel_gsp_tu102.c:218-221
/// of 615).
const GSP_MAILBOX0: u64 = 0x0011_0040;
const GSP_PROCESSOR_SUSPENDED: u32 = 0x8000_0000;

/// `NV_ERR_BUFFER_TOO_SMALL` and `NV_ERR_INVALID_ARGUMENT` (sdk/nvstatuscodes.h).
const NV_ERR_BUFFER_TOO_SMALL: u32 = 0x02;
const NV_ERR_INVALID_ARGUMENT: u32 = 0x1F;

/// The 615 transport (docs/caraxes/gsp-transport-615.md): message queue v2 with the
/// pointers in the NV_PGSP_QUEUE_* and MSGQ_* registers, linked when GSP-RM starts, and
/// the GMCAPI init.
impl BootModel {
    /// Serve `transport` whatever the guest shows (a pin for tests; the device pins
    /// through `--guest-abi`/`CARAXES_GUEST_ABI`, [`crate::ver::pinned`]).
    pub fn with_transport(mut self, transport: GspTransport) -> Self {
        self.transport = transport;
        self.auto_guest = false;
        self
    }

    /// The number of the guest ABI in force, at least the one the transport stands for.
    fn guest_abi(&self) -> u32 {
        crate::ver::guest().number().max(self.transport.guest_abi())
    }

    /// Whether the guest chooses its ABI (no pin, no [`BootModel::with_transport`]).
    pub fn guest_chooses(&self) -> bool {
        self.auto_guest
    }

    /// Read the guest's ABI from what it prepared for its GSP boot (decision D14: the guest
    /// chooses; docs/research/one-abi-binary-2026-09-28.md), before the queues link: RMARGS
    /// (`GSP_ARGUMENTS_CACHED`) opening with the magic "GSP " is a 615 or later guest (message
    /// queue v2 and the GMCAPI init), provisionally 615 until it names its driver in
    /// `GMCAPI_CMD_GSP_INIT` ([`BootModel::guest_from_driver`]); without it the queues are
    /// message queue v0, provisionally 610 until the link reads the first element's frame
    /// ([`BootModel::guest_from_frame`]: 570 for nova-core, 580 for nvdriver). Only when the guest chooses; a
    /// pin keeps its transport. Returns whether the transport is known (always with a pin).
    fn detect_guest(&mut self, mem: &GuestMemory, libos_args_pa: u64, notes: &mut Vec<String>) -> bool {
        use crate::ver::GuestAbi;
        if !self.auto_guest {
            return true;
        }
        let mut probe = Vec::new();
        let rmargs = match Self::find_rmargs(mem, libos_args_pa, &mut probe) {
            Ok(r) => r,
            Err(e) => {
                notes.push(format!(
                    "guest ABI: not known yet (libos arguments at {libos_args_pa:#x}: {e})"
                ));
                return false;
            }
        };
        let (transport, abi, why) = match crate::msgq::v2::rmargs_is_v2(mem, rmargs) {
            Some(true) => (
                GspTransport::MsgqV2,
                GuestAbi::V615,
                "RMARGS opens with the magic \"GSP \" (GSP_ARGUMENTS_CACHED): message queue v2, GMCAPI init",
            ),
            Some(false) => (
                GspTransport::MsgqV1,
                GuestAbi::V610,
                "RMARGS without the 615 magic: message queue v0; 610 until the first element's frame says otherwise",
            ),
            None => {
                notes.push(format!("guest ABI: not known yet (RMARGS at {rmargs:#x} not mapped)"));
                return false;
            }
        };
        // A 570 guest found at an earlier link of this boot keeps its ABI until the next
        // link reads the frame again, and a 620 guest until the next GSP_INIT.
        let known = crate::ver::guest();
        let keep = match transport {
            GspTransport::MsgqV1 => known.older().is_some(),
            GspTransport::MsgqV2 => known.transport() == transport,
        };
        if !keep {
            let before = crate::ver::set_guest(abi);
            if before != abi || self.transport != transport {
                crate::guest_log!("guest ABI {abi}: {why}");
            }
        }
        self.transport = transport;
        notes.push(format!("guest ABI {}: {why}", crate::ver::guest()));
        true
    }

    /// The guest behind message queue v0, from the frame of the first element it queued
    /// ([`crate::ver::element_frame`]): 610's MCTP/NVDM header, or the pre-610 one with the
    /// RPC header at 0x30, which nova-core's r570.144 and nvdriver's 580.178.04 use and
    /// whose message size tells the two apart (`pre_610_guest`; 595 has the same
    /// frame and is served only by pin). With a pin a mismatch is noted.
    fn guest_from_frame(&mut self, first: &[u8], notes: &mut Vec<String>) {
        use crate::ver::{ElementFrame, GuestAbi};
        let g = crate::ver::guest();
        let Some(frame) = crate::ver::element_frame(first) else {
            notes.push(format!(
                "guest ABI {g}: the first command element shows no RPC header at 0x10 or 0x30; kept"
            ));
            return;
        };
        if !self.auto_guest {
            if (frame == ElementFrame::Pre610) != g.older().is_some() {
                notes.push(format!(
                    "guest ABI: ERROR the guest frames its elements as {frame:?}, but the device is pinned to {g} (unset CARAXES_GUEST_ABI and --guest-abi to let the guest choose)"
                ));
            }
            return;
        }
        let abi = match frame {
            ElementFrame::V610 => GuestAbi::V610,
            ElementFrame::Pre610 => crate::ver::pre_610_guest(first),
        };
        // Once per link, in the device log too (the gates grep it).
        crate::ver::set_guest(abi);
        crate::guest_log!("guest ABI {abi}: the first queue element is framed {frame:?}");
        notes.push(format!("guest ABI {abi}: the first command element is framed {frame:?}"));
    }

    /// The guest behind message queue v2, from the driver version it announces in
    /// `GMCAPI_CMD_GSP_INIT`, the first message it sends: every layout that differs between
    /// 615 and 620 is used only after it. With a pin nothing changes.
    fn guest_from_driver(&mut self, driver: Option<&str>, notes: &mut Vec<String>) {
        let Some(abi) = driver.and_then(crate::ver::GuestAbi::of_driver) else {
            return;
        };
        if self.auto_guest && abi.transport() == self.transport && crate::ver::set_guest(abi) != abi {
            crate::guest_log!("guest ABI {abi}: the guest announces driver {}", driver.unwrap_or("-").escape_debug());
            notes.push(format!("guest ABI {abi}: the guest announces driver {driver:?}"));
        }
    }

    pub fn transport(&self) -> GspTransport {
        self.transport
    }

    /// The BAR0 offset of the command-queue head register (`NV_PGSP_QUEUE_HEAD(0)`,
    /// 0x110C00 on TU10x through GB20x, kern_gpu_tu102.c:596-605 of 615).
    pub fn cmd_head_register(&self) -> Option<u64> {
        self.fw.queue_registers().map(|r| r.cmd_head)
    }

    /// Take the head writes through the ioeventfd from here as well
    /// (`CARAXES_RPC_IOEVENTFD=1`): `fd` is a duplicate of the reactor's eventfd; it is
    /// made non-blocking (the flag is the shared file description's, which the polling
    /// reactor sets as well).
    pub fn with_rpc_eventfd(mut self, fd: std::fs::File) -> std::io::Result<Self> {
        use std::os::fd::AsRawFd;
        // SAFETY: plain fcntl on an open descriptor.
        unsafe {
            let fl = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
            if fl < 0 || libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, fl | libc::O_NONBLOCK) < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        self.rpc_eventfd = Some(fd);
        Ok(self)
    }

    /// The guest reads the GSP falcon's registers from `page` (gsppage.rs).
    pub fn set_gsp_page(&mut self, page: Arc<crate::gsppage::GspPage>) {
        self.gsp_page = Some(page);
    }

    /// The BAR0 page of the queues' registers, if the guest may read it from memory: not with the
    /// GSP's heartbeat in it, which counts without a store.
    pub fn gsp_page_base(&self) -> Result<u64, String> {
        let page = |r: u64| r & !(crate::intr_page::PAGE - 1);
        let base = page(self.fw.queue_registers().ok_or("no queue registers")?.cmd_head);
        if self.fw.heartbeats().is_some_and(|h| h.iter().any(|&r| page(r) == base)) {
            return Err("this chip's GSP counts its heartbeat in the page, a store shows none".into());
        }
        Ok(base)
    }

    /// Whether the firmware model answers `off`: a store there can move the GSP's falcon.
    pub fn firmware_register(&self, off: u64) -> bool {
        self.fw.handles(off & !3)
    }

    /// What a trapped read of the GSP falcon's register `off` answers.
    pub fn gsp_register(&mut self, off: u64) -> Option<u32> {
        let v = self.read32(off)?;
        let routed = self.ctrl.display.enabled;
        Some(match off {
            GSP_IRQSTAT if self.gsp_swgen0 => v | GSP_SWGEN0,
            GSP_IRQMASK | GSP_IRQDEST if routed => v | GSP_SWGEN0,
            _ => v,
        })
    }

    /// Write the registers of the GSP page that change without a store of the guest: the
    /// queues' pointers, the interrupt of a message sent unasked, and the mailbox in which the
    /// answer to a driver's unload stops the processor.
    pub fn publish_gsp(&mut self) {
        let Some(page) = self.gsp_page.clone() else {
            return;
        };
        let queues = self.fw.queue_registers().map(|r| [r.cmd_tail, r.msg_head]);
        for off in [GSP_IRQSTAT, GSP_IRQMASK, GSP_IRQDEST, GSP_MAILBOX0].into_iter().chain(queues.into_iter().flatten()) {
            if let Some(v) = self.gsp_register(off).filter(|_| page.covers(off)) {
                page.set(off, v);
            }
        }
    }

    /// The head writes counted by the eventfd since it was last read (0 without one).
    pub fn take_rpc_writes(&mut self) -> u64 {
        use std::io::Read;
        let Some(f) = self.rpc_eventfd.as_mut() else {
            return 0;
        };
        let mut b = [0u8; 8];
        match f.read(&mut b) {
            Ok(8) => {
                let n = u64::from_ne_bytes(b);
                self.rpc_eventfd_stats.taken_inline += n;
                n
            }
            _ => 0,
        }
    }

    /// One command-queue head write that came through the ioeventfd, whose value the
    /// device did not see: the value the trapped write would have carried, for
    /// [`BootModel::write32`] to serve exactly as it serves a trapped one, or `None` when
    /// the write publishes nothing to serve. With it the note for the trace.
    ///
    /// - Message queue v0 (610): the register is a plain doorbell, the CPU writes 0
    ///   (kernel_gsp.c:424 of 610) and the pointer lives in shared memory: 0.
    /// - Message queue v2 (615), not linked: `msgqTxCreate`'s 0 (msgq.c:176), before
    ///   GSP-RM starts; the link starts from 0 anyway.
    /// - v2, linked: the element at our read pointer decides
    ///   ([`crate::msgq::v2::QueueStateV2::peek_published`]): read pointer plus its slots,
    ///   or 0 for a queue created anew, which drops the link as the trapped 0 does.
    pub fn cmd_head_from_ring(&mut self, mem: &GuestMemory) -> (Option<u32>, String) {
        use crate::msgq::v2::Published;
        self.rpc_eventfd_stats.writes += 1;
        if self.transport != GspTransport::MsgqV2 {
            self.rpc_eventfd_stats.elements += 1;
            return (Some(0), "610 doorbell (pointer in shared memory)".into());
        }
        let peek = {
            let pages = &self.pages;
            match self.queues.as_ref().and_then(|q| q.v2()) {
                None => None,
                Some(q) => {
                    let qm = QueueMemory::new(mem, pages);
                    Some((q.read_ptr, q.peek_published(&qm)))
                }
            }
        };
        match peek {
            None => {
                self.rpc_eventfd_stats.before_link += 1;
                self.cpu_cmd_head = 0;
                (None, "before the queue link: msgqTxCreate's QUEUE_HEAD = 0 (msgq.c:176)".into())
            }
            Some((rp, Published::Element { slots })) => {
                self.rpc_eventfd_stats.elements += 1;
                let head = rp.wrapping_add(slots);
                (Some(head), format!("element {rp}, {slots} slot(s): QUEUE_HEAD {head}"))
            }
            Some((0, Published::Stale(why))) => (None, format!("nothing published ({why}), read pointer 0: ignored")),
            Some((_, Published::Stale(why))) => {
                self.rpc_eventfd_stats.recreated += 1;
                (Some(0), format!("nothing published ({why}): msgqTxCreate's QUEUE_HEAD = 0, the command queue created anew"))
            }
            Some((_, Published::Failed)) => (None, "queue failed: not served".into()),
        }
    }

    /// `NV_PGSP_QUEUE_TAIL(0)` and `NV_PGSP_MSGQ_HEAD(0)` once v2 queues are linked:
    /// the GSP's read pointer into the command queue and write pointer into the status
    /// queue (msgqTxGetFreeSpace and msgqRxGetReadAvailable read them, msgq.c:283-430 of 615).
    fn queue_register_read(&self, off: u64) -> Option<u32> {
        if self.transport != GspTransport::MsgqV2 {
            return None;
        }
        let r = self.fw.queue_registers()?;
        let q = self.queues.as_ref()?.v2()?;
        match off {
            o if o == r.cmd_tail => Some(q.read_ptr),
            o if o == r.msg_head => Some(q.write_ptr),
            _ => None,
        }
    }

    /// The CPU's pointer writes: `NV_PGSP_QUEUE_HEAD(0)` (its command write pointer; the
    /// doorbell event follows from the firmware-boot model) and `NV_PGSP_MSGQ_TAIL(0)`
    /// (its status read pointer, after which held replies may fit). The value still
    /// reaches the falcon block. A head of 0 while our tail is not is a queue created
    /// anew (a driver reload without a reset): the link is dropped until GSP-RM starts
    /// again.
    fn queue_register_write(&mut self, off: u64, v: u32, mem: &GuestMemory) -> Vec<String> {
        let mut notes = Vec::new();
        if self.transport != GspTransport::MsgqV2 {
            return notes;
        }
        let Some(r) = self.fw.queue_registers() else {
            return notes;
        };
        if off == r.cmd_head {
            self.cpu_cmd_head = v;
            let recreated = match self.queues.as_mut().and_then(|q| q.v2_mut()) {
                Some(q) if v == 0 && q.read_ptr != 0 => true,
                Some(q) => {
                    q.cpu_write_ptr = v;
                    false
                }
                None => false,
            };
            if recreated {
                if self.host_control.is_some() {
                    if let Err(error) = self.retire_queue() { self.host_fault = Some(error); }
                }
                self.queues = None;
                notes.push("queues: QUEUE_HEAD written 0 (command queue created anew); link dropped until GSP-RM starts again".into());
            }
        } else if off == r.msg_tail {
            let pages = std::mem::take(&mut self.pages);
            if let Some(queues) = self.queues.as_mut() {
                if let Some(q) = queues.v2_mut() {
                    q.cpu_read_ptr = v;
                }
                let qm = QueueMemory::new(mem, &pages);
                let before = queues.v2().map(|q| q.write_ptr);
                notes.extend(queues.retry_held(&qm));
                if self.host_control.is_some() {
                    if let Some(error) = queues.v2().and_then(|q| q.failed.clone()) { self.host_fault = Some(error); }
                }
                let visible = queues.v2().map(|q| q.write_ptr) != before;
                let held = queues.held() != 0;
                if self.async_status_pending && visible && self.host_fault.is_none() { self.status_available(); }
                if !held { self.async_status_pending = false; }
            }
            self.pages = pages;
            match self.complete_host_control(mem) {
                Ok(done) => notes.extend(done),
                Err(error) => self.host_fault = Some(error),
            }
        }
        notes
    }

    /// GSP-RM "starts" (Booter-Load done). The 615 CPU polls for our status-queue header
    /// right after this (GspStatusQueueInit, kernel_gsp_tu102.c:463-469 of 615) and rings
    /// no doorbell before its first message, so the v2 queues link here, from the libos
    /// arguments the CPU put into the GSP mailboxes before Booter
    /// (kernel_gsp_tu102.c:429-437). The guest's ABI is read here first
    /// ([`BootModel::detect_guest`]). A device pinned to message queue v0 notes a 615 guest
    /// (RMARGS magic "GSP ") and leaves its queues alone: the guest times out in its
    /// status-queue link.
    fn gsp_started(&mut self, mem: &GuestMemory) -> Vec<String> {
        let mut notes = Vec::new();
        let Some(pa) = self.fw.libos_args_pa() else {
            if self.transport == GspTransport::MsgqV2 {
                notes.push("queues (v2): no libos arguments in the GSP mailboxes; not linked".into());
            }
            return notes;
        };
        self.detect_guest(mem, pa, &mut notes);
        if self.transport != GspTransport::MsgqV2 {
            let mut probe = Vec::new();
            if let Ok(rmargs) = Self::find_rmargs(mem, pa, &mut probe) {
                if crate::msgq::v2::rmargs_is_v2(mem, rmargs) == Some(true) {
                    notes.push(format!(
                        "guest ABI: ERROR the guest's RMARGS at {rmargs:#x} carry the 615 magic \"GSP \"; this device is pinned to guest ABI {} with the 610 transport (unset CARAXES_GUEST_ABI and --guest-abi, or pin 615)",
                        crate::ver::guest()
                    ));
                    return notes;
                }
            }
            // Message queue v0: GSP-RM links the queues at its init from RMARGS, sends
            // GSP_INIT_DONE and serves what the CPU queued before it started, without a
            // doorbell. nouveau queues GSP_SET_SYSTEM_INFO and SET_REGISTRY before it boots
            // GSP and then only polls for GSP_INIT_DONE (Linux 7.2.7
            // nvkm/subdev/gsp/rm/r535/gsp.c `r535_gsp_init`, :1782-1795); the doorbells it
            // rang then found no libos arguments yet. So the queues link here when the
            // command queue already holds elements, whose first frame tells 570 from 610;
            // an empty queue (nova-core and the 610 kernel send after the boot) still links
            // at the first doorbell.
            if self.queues.is_none() {
                match self.cmd_queue_write_ptr(mem, pa) {
                    Ok(w) if w != 0 => {
                        notes.push(format!(
                            "queues: {w} element slot(s) queued before GSP-RM started: linked now, as GSP-RM does at its init"
                        ));
                        self.libos_args_pa = Some(pa);
                        notes.extend(self.service_queues(mem, pa));
                    }
                    Ok(_) => notes.push(
                        "queues: command queue empty at GSP start; they link at the first doorbell".into(),
                    ),
                    Err(e) => notes.push(format!(
                        "queues: not linked at GSP start ({e}); they link at the first doorbell"
                    )),
                }
            }
            return notes;
        }
        self.libos_args_pa = Some(pa);
        match self.link_queues_v2(mem, pa) {
            Ok(n) => notes.extend(n),
            Err(e) => notes.push(format!("queues (v2): {e}")),
        }
        notes
    }

    /// Message queue v0: the command queue's `writePtr` as the CPU left it (its
    /// `msgqTxHeader` through RMARGS' queue arguments), without linking or writing
    /// anything. 0 on a fresh boot means nothing is queued: GSP-RM's read pointer starts at 0.
    fn cmd_queue_write_ptr(&self, mem: &GuestMemory, libos_args_pa: u64) -> Result<u32, String> {
        use crate::ver::v610::{MQ_CMD_QUEUE_OFFSET, MQ_PAGE_TABLE_ENTRY_COUNT, MQ_SHARED_MEM_PA};
        let mut probe = Vec::new();
        let rmargs = Self::find_rmargs(mem, libos_args_pa, &mut probe)?;
        let shared = mem.read_u64(rmargs + MQ_SHARED_MEM_PA).ok_or("RMARGS not mapped")?;
        let count = mem.read_u32(rmargs + MQ_PAGE_TABLE_ENTRY_COUNT).unwrap_or(0);
        let cmd_off = mem.read_u64(rmargs + MQ_CMD_QUEUE_OFFSET).unwrap_or(0);
        if count == 0 || count > 4096 || cmd_off >= count as u64 * 4096 {
            return Err(format!("implausible queue arguments: {count} pages, commands at {cmd_off:#x}"));
        }
        let pages = QueueMemory::read_page_table(mem, shared, count)
            .ok_or("queue page table not mapped")?;
        let qm = QueueMemory::new(mem, &pages);
        let mut raw = [0u8; 32];
        if !qm.read(cmd_off, &mut raw) {
            return Err(format!("command queue header at {cmd_off:#x} not readable"));
        }
        let h = crate::msgq::TxHeader::parse(&raw);
        if h.version != 0 || h.msg_size != 0x1000 || h.msg_count == 0 || h.write_ptr >= h.msg_count {
            return Err(format!("command queue header not initialized: {h:?}"));
        }
        Ok(h.write_ptr)
    }

    /// The RMARGS region among the libos init arguments at `libos_args_pa`.
    fn find_rmargs(mem: &GuestMemory, libos_args_pa: u64, notes: &mut Vec<String>) -> Result<u64, String> {
        // No physical address is wider than 52 bits; offsets added to these cannot wrap then.
        let wide = |pa: u64| pa >> 52 != 0;
        if wide(libos_args_pa) {
            return Err("libos args not mapped".into());
        }
        let mut rmargs = None;
        for i in 0..16u64 {
            let e = libos_args_pa + v::LIBOS_ARG_SIZE * i;
            let id8 = mem
                .read_u64(e + v::LIBOS_ARG_ID8)
                .ok_or("libos args not mapped")?;
            if id8 == 0 {
                break;
            }
            let pa = mem.read_u64(e + v::LIBOS_ARG_PA).unwrap_or(0);
            let size = mem.read_u64(e + v::LIBOS_ARG_REGION_SIZE).unwrap_or(0);
            let name: String = id8
                .to_be_bytes()
                .iter()
                .filter(|&&c| c != 0)
                .map(|&c| c as char)
                .collect();
            notes.push(format!("libos arg {i}: {name:?} pa {pa:#x} size {size:#x}"));
            if id8 == v::RMARGS_ID8 {
                rmargs = Some(pa);
            }
        }
        rmargs
            .filter(|pa| !wide(*pa))
            .ok_or_else(|| "no RMARGS region in the libos init arguments".into())
    }

    /// Link message queue v2: check RMARGS (`GSP_ARGUMENTS_CACHED`, magic "GSP "), read
    /// the page table, check the CPU's command-queue header and write ours
    /// (`msgq::v2::QueueStateV2::link`). No GSP_INIT_DONE: the 615 kernel does not wait
    /// for it.
    fn link_queues_v2(
        &mut self,
        mem: &GuestMemory,
        libos_args_pa: u64,
    ) -> Result<Vec<String>, String> {
        use crate::msgq::v2::{QueueArgs, QueueStateV2};
        if self.host_control.is_some() {
            self.retire_queue()?;
        }
        let mut notes = Vec::new();
        let rmargs = Self::find_rmargs(mem, libos_args_pa, &mut notes)?;
        let args = QueueArgs::read(mem, rmargs)?;
        notes.push(format!(
            "rmargs (615): size {} flags {:#x} sharedMemPhysAddr {:#x} pages {} cmdQueueOffset {:#x} statQueueOffset {:#x} element {}/{:#x}/{:#x}",
            args.args_size,
            args.args_flags,
            args.shared_mem_pa,
            args.page_table_entry_count,
            args.cmd_queue_offset,
            args.stat_queue_offset,
            args.element_hdr_size,
            args.element_size_min,
            args.element_size_max
        ));
        let pages = QueueMemory::read_page_table(mem, args.shared_mem_pa, args.page_table_entry_count)
            .ok_or("queue page table not mapped")?;
        // Head writes through the ioeventfd not taken yet were made before this link:
        // msgqTxCreate's 0 (msgq.c:176); the CPU publishes nothing before it sees our
        // status header (kernel_gsp_tu102.c:463-474 of 615).
        let early = self.take_rpc_writes();
        if early > 0 {
            self.rpc_eventfd_stats.writes += early;
            self.rpc_eventfd_stats.before_link += early;
            self.cpu_cmd_head = 0;
            notes.push(format!("rpc ioeventfd: {early} head write(s) before the link (msgqTxCreate's 0)"));
        }
        let mut q = {
            let qm = QueueMemory::new(mem, &pages);
            QueueStateV2::link(&qm, &args, self.cpu_cmd_head)?
        };
        notes.push(format!(
            "queues linked (v2): cmd {:?}; status header written (size {:#x}, {} slots); pointers in QUEUE_HEAD/TAIL(0), MSGQ_HEAD/TAIL(0); no GSP_INIT_DONE",
            q.cmd, q.stat.size, q.stat.msg_count
        ));
        self.queue_table = Some((
            args.shared_mem_pa,
            u64::from(args.page_table_entry_count) * 8,
        ));
        q.page = self.gsp_page.as_ref().zip(self.fw.queue_registers()).map(|(page, r)| crate::msgq::v2::QueuePage {
            page: page.clone(),
            cmd_tail: r.cmd_tail,
            msg_head: r.msg_head,
        });
        self.pages = pages;
        self.queues = Some(crate::msgq::QueueState::from_v2(q));
        self.publish_gsp();
        self.pending = None;
        Ok(notes)
    }

    /// The guest registry keys the device needs (gspboot.rs `missing_guest_keys`): each
    /// warning goes to the trace and to the device log, where a boot check reads it.
    fn guest_key_warnings(&mut self, entries: &[(String, crate::gmcapi::RegValue)], notes: &mut Vec<String>) {
        // The keys are OpenRM's module options; nova-core (a 570 guest) sends its own three
        // (Linux 7.2.7 gsp/commands.rs `SetRegistry`) and runs no CeUtils or watchdog.
        if crate::ver::older_guest() == Some(570) {
            return;
        }
        // With compression per VM slice a Linux guest needs scrub on free, the reverse of
        // the quickstart key (compression.rs `guest_key_warnings`).
        let slice = crate::compression::GuestView::of(&self.card_layout, self.chip.data()).is_some();
        self.fit_compression(slice && !crate::compression::scrub_off(entries));
        let compression = if slice {
            crate::compression::guest_key_warnings(entries)
        } else {
            Vec::new()
        };
        for w in crate::gspboot::missing_guest_keys(entries)
            .into_iter()
            .filter(|w| !(slice && w.contains("RMDisableScrubOnFree")))
            .chain(compression)
        {
            crate::guest_log!("{w}");
            notes.push(w);
        }
    }

    /// Tell this guest about compression or not. The registry comes before every answer the
    /// guest decides compression by, and the host's side is the same either way.
    fn fit_compression(&mut self, on: bool) {
        if self.layout.compressible != on {
            self.layout.compressible = on;
            self.ctrl.set_layout(self.layout);
        }
    }

    /// `GMCAPI_CMD_GSP_INIT`: read the NVKV system information (BAR addresses, driver
    /// version, registry), answer with the static configuration as NVKV keys
    /// (`rpc::static_info_nvkv`), bounded by the request's `max_response_size`.
    fn gsp_init(&mut self, msg: &crate::msgq::Message, notes: &mut Vec<String>) -> (u32, Vec<u8>) {
        let max = msg.gmcapi.map_or(0, |g| g.request_or_status as usize);
        let si = match crate::gmcapi::SystemInfo::parse(&msg.payload) {
            Ok(si) => si,
            Err(e) => {
                notes.push(format!("gmcapi GSP_INIT: request refused: {e}"));
                return (NV_ERR_INVALID_ARGUMENT, Vec::new());
            }
        };
        notes.push(format!("gmcapi GSP_INIT system info: {}", si.describe()));
        if let Some(bars) = si.bar_addresses() {
            self.ctrl.bar_offsets = bars;
        }
        self.ctrl.guest_os_type = si.host_os_type;
        self.guest_from_driver(si.driver_version.as_deref(), notes);
        let served = crate::ver::layouts().driver;
        if si.driver_version.as_deref() != Some(served) {
            notes.push(format!(
                "guest driver {:?} is not the served {served} (guest ABI {}; Windows runs on the model of its branch)",
                si.driver_version,
                crate::ver::guest()
            ));
        }
        for (name, value) in &si.registry {
            notes.push(format!("registry {name} = {value:?}"));
        }
        let (policy, honoured) = crate::gspboot::registry_policy(&si.registry);
        notes.extend(honoured);
        self.guest_key_warnings(&si.registry, notes);
        self.registry = policy;
        let opt = crate::gspboot::Unstable::from_key(si.unstable);
        notes.push(format!(
            "unstable interfaces: key {:?}, RM RPCs {}, RM events {}",
            si.unstable,
            if opt.rpc { "opted in" } else { "NOT opted in: refused" },
            if opt.events { "opted in" } else { "NOT opted in: not sent" }
        ));
        self.unstable = Some(opt);
        self.system_info = Some(msg.payload.clone());
        let (image, labels) = rpc::build_static_info(
            self.chip.data(),
            &self.identity,
            self.wpr.as_ref(),
            &self.layout,
        );
        for l in labels {
            notes.push(format!("static-info {} = {} [{}]", l.field, l.value, l.source));
        }
        let extra = rpc::StaticExtra {
            wpr_offsets: self.wpr.as_ref().map(|w| (w.non_wpr_heap_offset, w.frts_offset)),
            sku: self.identity.sku.as_ref(),
        };
        let (out, keys) = rpc::static_info_nvkv(&image, self.chip.data(), &extra);
        for k in keys {
            notes.push(format!("static-info key {k}"));
        }
        if out.len() > max {
            notes.push(format!(
                "gmcapi GSP_INIT: {} bytes of static info exceed max_response_size {max}",
                out.len()
            ));
            return (NV_ERR_BUFFER_TOO_SMALL, Vec::new());
        }
        notes.push(format!("gmcapi GSP_INIT: {} bytes of NVKV static info", out.len()));
        (rpc::NV_OK, out)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::chip::turing::local_memory_range;
    use crate::falcon;

    pub(crate) fn host_reply_state(b: &BootModel) -> (bool, usize, u32) {
        let q = b.queues.as_ref().unwrap();
        (
            b.pending_host.is_some(),
            q.held(),
            q.v2().unwrap().write_ptr,
        )
    }

    impl BootModel {
        /// The bytes held of a request whose continuation records are awaited.
        pub(crate) fn pending_bytes(&self) -> usize {
            self.pending.as_ref().map_or(0, |(m, _)| m.payload.len())
        }

        pub(crate) fn queues_linked(&self) -> bool {
            self.queues.is_some()
        }

        /// Whether the linked queues were given up.
        pub(crate) fn queue_failed(&self) -> bool {
            self.queues.as_ref().is_some_and(|q| match q.v2() {
                Some(v2) => v2.failed.is_some(),
                None => q.failed.is_some(),
            })
        }
    }

    pub(crate) fn break_host_reply_page(b: &mut BootModel, index: usize) {
        b.pages[index] = 0xdead_0000_0000;
    }

    /// Compression per VM slice turns the quickstart's scrub key from a requirement into a
    /// warning (compression.rs `guest_key_warnings`); off keeps today's warnings.
    #[test]
    fn guest_key_warnings_under_compression() {
        use crate::gmcapi::RegValue;
        let f = crate::fixture::rtx2070();
        let l = crate::fb::FbLayout::reserved(4 << 30, 8 << 30, 0xE900_0000, 0x1_E900_0000).unwrap();
        let key = |k: &str, x: u32| (k.to_string(), RegValue::U32(x));
        let quickstart = vec![
            key("RmDisableGlobalCeUtils", 1),
            key("RMDisableScrubOnFree", 1),
            key("RmRcWatchdog", 0),
        ];
        let scrubbing = vec![key("RmDisableGlobalCeUtils", 1), key("RmRcWatchdog", 0)];
        let warn = |layout: crate::fb::FbLayout, e: &[(String, RegValue)]| {
            let mut b = BootModel::new(f.chip, layout, f.identity(4 << 30));
            let mut notes = Vec::new();
            b.guest_key_warnings(e, &mut notes);
            notes
        };
        assert!(warn(l, &quickstart).is_empty());
        let w = warn(l, &scrubbing);
        assert!(w.len() == 1 && w[0].contains("RMDisableScrubOnFree is absent"), "{w:?}");
        let on = l.with_compression(true).unwrap();
        let w = warn(on, &quickstart);
        assert!(w.len() == 1 && w[0].contains("kern_mem_sys.c:480-495"), "{w:?}");
        assert!(warn(on, &scrubbing).is_empty());
        // The guest with the key is told no compression; without it, or after a reset, it is.
        let mut b = BootModel::new(f.chip, on, f.identity(4 << 30));
        let told = |b: &BootModel| (b.ctrl.compression().is_some(), b.layout.compressible, b.ctrl.dstate.zbc_slice.is_some());
        assert_eq!(told(&b), (true, true, true));
        b.guest_key_warnings(&quickstart, &mut Vec::new());
        assert_eq!(told(&b), (false, false, false));
        b.guest_key_warnings(&scrubbing, &mut Vec::new());
        assert_eq!(told(&b), (true, true, true));
        b.guest_key_warnings(&quickstart, &mut Vec::new());
        b.reset();
        assert_eq!(told(&b), (true, true, true));
    }

    /// NV_PTIMER_TIME_0/1 run on the device clock, the usermode TIME_0/1's base, and a
    /// TIME_1-then-TIME_0 pair never goes back across a low-word wrap.
    #[test]
    fn ptimer_runs_on_the_device_clock() {
        let f = crate::fixture::rtx2070();
        let mut b = BootModel::new(
            f.chip,
            crate::fb::FbLayout::plain(1 << 30),
            f.identity(1 << 30),
        );
        let um = f.chip.data().registers;
        let t64 = |b: &mut BootModel| {
            let hi = b.read32(0x9410).unwrap() as u64;
            let lo = b.read32(0x9400).unwrap() as u64;
            (hi << 32) | lo
        };
        let t0 = t64(&mut b);
        std::thread::sleep(std::time::Duration::from_millis(2));
        let u0 = b.read32(um.usermode_time_0).unwrap() as u64
            | (b.read32(um.usermode_time_1).unwrap() as u64) << 32;
        let t1 = t64(&mut b);
        assert!(t1 >= t0 + 2_000_000, "{t0} {t1}");
        // The same base: the usermode time read between the two lies between them.
        assert!(t0 <= u0 && u0 <= t1, "{t0} {u0} {t1}");
        assert_eq!(t1 & 0x1F, 0);
        // Writes are dropped with a note.
        let notes = b.write32(0x9400, 5, &GuestMemory::new()).unwrap();
        assert!(notes.iter().any(|n| n.contains("PTIMER")));
        assert!(t64(&mut b) >= t1);
        // The torn-read guard, on a synthetic clock around a low-word wrap.
        let mut p = None;
        let before = (3u64 << 32) | 0xFFFF_FF00;
        let after = (4u64 << 32) | 0x40;
        assert_eq!(ptimer_word(&mut p, before, true), 3);
        assert_eq!(ptimer_word(&mut p, after, false), 0xFFFF_FFE0);
        assert_eq!(ptimer_word(&mut p, after, true), 4);
        assert_eq!(ptimer_word(&mut p, after, false), 0x40);
        // A TIME_0 read on its own and the TIME_1 field width (NSEC 28:0).
        assert_eq!(ptimer_word(&mut p, after | 0x1F, false), 0x40);
        assert_eq!(ptimer_word(&mut p, 0xE000_0001_0000_0000, true), 1);
    }

    /// The TU106 boot model behind the generic part: the firmware-boot registers
    /// reach the chip's model, its events reach the queues.
    #[test]
    fn boot_sequence_side_effects() {
        let f = crate::fixture::rtx2070();
        let mem = GuestMemory::new();
        let mut b = BootModel::new(
            f.chip,
            crate::fb::FbLayout::plain(4 << 30),
            f.identity(4 << 30),
        );
        let (gsp, sec2, queue_head) = (0x0011_0000u64, 0x0084_0000u64, 0x0011_0C00u64);
        assert_eq!(b.read32(gsp + falcon::CPUCTL), Some(0x10));
        assert_eq!(b.read32(0x0011_8128), Some(1));
        assert_eq!(b.read32(0x0011_8234), Some(0xFF));
        assert_eq!(
            b.read32(0x0010_0CE0),
            local_memory_range(4 << 30).map(|(v, _)| v)
        );
        assert_eq!(b.read32(0x001F_A828), Some(0));
        assert_eq!(b.read32(0x1234), None);
        assert_eq!(
            b.write32(0x1704, 1, &mem),
            Some(vec!["read-only".to_string()])
        );

        // FWSEC on the GSP falcon: reset, descriptor into DMEM, start.
        b.write32(gsp + falcon::ENGINE, 1, &mem);
        b.write32(gsp + falcon::ENGINE, 0, &mem);
        b.write32(gsp + falcon::DMEMC0, 1 << 24, &mem);
        for i in 0..21u32 {
            let v = match i {
                16 => 0x0800_0000,
                17 => 0x1,
                _ => 0,
            };
            b.write32(gsp + falcon::DMEMD0, v, &mem);
        }
        let notes = b.write32(gsp + falcon::CPUCTL, 2, &mem).unwrap();
        assert!(notes.iter().any(|n| n.contains("fallback")), "{notes:?}");
        // 4 GiB - 1 MiB VGA workspace, aligned, minus 1 MiB FRTS = 0xFFE00000.
        assert_eq!(b.read32(0x001F_A824), Some(0x00FF_E000));

        // Booter on SEC2 with the WPR meta PA in the mailboxes.
        b.write32(sec2 + falcon::MAILBOX0, 0x7654_3000, &mem);
        b.write32(sec2 + falcon::MAILBOX1, 0x1, &mem);
        let notes = b.write32(sec2 + falcon::CPUCTL, 2, &mem).unwrap();
        assert!(notes[0].contains("wpr meta PA 0x176543000"), "{notes:?}");
        assert!(
            notes[1].contains("wpr meta: WPR meta at 0x176543000 not mapped"),
            "{notes:?}"
        );
        assert_eq!(b.wpr_meta_pa(), Some(0x1_7654_3000));

        // Libos args through the GSP mailboxes, then the doorbell.
        b.write32(gsp + falcon::MAILBOX0, 0x8000_1000, &mem);
        b.write32(gsp + falcon::MAILBOX1, 0, &mem);
        let notes = b.write32(queue_head, 0, &mem).unwrap();
        assert!(
            notes[0].contains(
                "doorbell 1: libos args PA 0x80001000 (NOT MAPPED), wpr meta PA 0x176543000"
            ),
            "{notes:?}"
        );
        assert_eq!(b.doorbells(), 1);

        // The usermode doorbell reaches the channel emulation (E5a).
        let notes = b.write32(0x00BB_0090, 0x1_0007, &mem).unwrap();
        assert!(notes[1].contains("chid 7: no such channel"), "{notes:?}");
        assert_eq!(b.read32(0x00B8_3110), Some(256));

        // A function-level reset brings the post-GFW state back.
        b.reset();
        assert_eq!(b.read32(gsp + falcon::CPUCTL), Some(0x10));
        assert_eq!(b.read32(0x001F_A824), Some(0));
        assert_eq!(b.doorbells(), 0);
    }

    /// nova-core's GSP exchange (Linux 7.2.7, firmware 570.144; docs/caraxes/nova-guest.md):
    /// pre-610 elements (RPC header at 0x30, checksum 0x20, seqNum 0x24, elemCount 0x28),
    /// SET_SYSTEM_INFO and SET_REGISTRY without reply, then the events
    /// GSP_RUN_CPU_SEQUENCER (empty) and GSP_INIT_DONE in that order, GET_GSP_STATIC_INFO
    /// answered with the 1656-byte 570 layout and the name at 1260, UNLOADING_GUEST_DRIVER
    /// with the processor-suspended bit, and a re-probe (new Booter Load, fresh queues)
    /// that links again. Once with the guest ABI read from the guest (no pin: RMARGS
    /// without the 615 magic, then the first element's pre-610 frame), once pinned by
    /// `CARAXES_GUEST_ABI=570`; one binary for both.
    #[test]
    fn nova_570_boot_through_the_queue() {
        use crate::ver::{GuestAbi, TestGuest};
        {
            let _g = TestGuest::pin(None);
            assert_eq!(crate::ver::guest(), GuestAbi::V610, "before the boot: the default");
            let notes = older_boot("nova570-auto", &NOVA_570);
            assert_eq!(crate::ver::guest(), GuestAbi::V570, "chosen by the guest");
            assert!(notes.iter().any(|n| n.contains("guest ABI 570") && n.contains("Pre610")), "{notes:?}");
        }
        let _g = TestGuest::pin(Some(GuestAbi::V570));
        let notes = older_boot("nova570-pin", &NOVA_570);
        assert!(!notes.iter().any(|n| n.contains("ERROR") || n.contains("WARNING guest registry")), "{notes:?}");
    }

    /// nvdriver's exchange (firmware 580.178.04; docs/vfio/nvdriver.md) is nova-core's
    /// with 580's sizes: the 936-byte `GspSystemInfo` chooses the guest ABI, the static info
    /// has 0x700 bytes and the control parameters sit at 40.
    #[test]
    fn nvdriver_580_boot_through_the_queue() {
        use crate::ver::{GuestAbi, TestGuest};
        {
            let _g = TestGuest::pin(None);
            let notes = older_boot("nvdriver580-auto", &NVDRIVER_580);
            assert_eq!(crate::ver::guest(), GuestAbi::V580, "chosen by the guest");
            assert!(notes.iter().any(|n| n.contains("guest ABI 580") && n.contains("Pre610")), "{notes:?}");
        }
        let _g = TestGuest::pin(Some(GuestAbi::V580));
        let notes = older_boot("nvdriver580-pin", &NVDRIVER_580);
        assert!(!notes.iter().any(|n| n.contains("ERROR")), "{notes:?}");
    }

    /// What differs between the pre-610 guests in [`older_boot`].
    struct Older {
        system_info: usize,
        static_info: usize,
        gpu_name: usize,
        control_params: usize,
    }
    const NOVA_570: Older = Older {
        system_info: 928,
        static_info: 1656,
        gpu_name: 1260,
        control_params: crate::ver::v570::RM_CONTROL_PARAMS,
    };
    const NVDRIVER_580: Older = Older {
        system_info: crate::ver::v580::SYSTEM_INFO_SIZE,
        static_info: crate::ver::v580::layout::SIZE,
        gpu_name: crate::ver::v580::layout::at::GPU_NAME_STRING,
        control_params: v::RM_CONTROL_PARAMS,
    };

    /// One boot of a pre-610 guest (see above); the notes of the first link.
    fn older_boot(tag: &str, guest: &Older) -> Vec<String> {
        use crate::msgq::tests::queue_fixture;
        let f = crate::fixture::rtx2070();
        let (mem, pages, base, path) = queue_fixture(tag);
        let mut b = BootModel::new(f.chip, crate::fb::FbLayout::plain(1 << 30), f.identity(1 << 30));
        assert_eq!(b.transport(), GspTransport::MsgqV1);
        let (gsp, sec2, queue_head) = (0x0011_0000u64, 0x0084_0000u64, 0x0011_0C00u64);
        // Libos arguments (LOGINIT, RMARGS) and RMARGS' queue arguments behind the queue
        // buffer; 570's MESSAGE_QUEUE_INIT_ARGUMENTS keeps the four fields at 0/8/16/24.
        let (libos, rmargs) = (base + 0x90000, base + 0x91000);
        let id8 = |s: &str| s.bytes().fold(0u64, |a, c| (a << 8) | c as u64);
        assert!(mem.write(libos, &id8("LOGINIT").to_le_bytes()));
        assert!(mem.write(libos + 32, &id8("RMARGS").to_le_bytes()));
        assert!(mem.write(libos + 40, &rmargs.to_le_bytes()));
        assert!(mem.write(rmargs, &base.to_le_bytes()));
        assert!(mem.write(rmargs + 8, &129u32.to_le_bytes()));
        assert!(mem.write(rmargs + 16, &0x1000u64.to_le_bytes()));
        assert!(mem.write(rmargs + 24, &0x41000u64.to_le_bytes()));
        let mut cmd = crate::msgq::TxHeader::standard(0x40000);
        let qm = QueueMemory::new(&mem, &pages);
        assert!(qm.write(0x1000, &cmd.encode()));
        // nova's send_single_command: GSP_MSG_QUEUE_ELEMENT of r570 (48 bytes) + RPC.
        let mut seq = 0u32;
        let mut send = |cmd: &mut crate::msgq::TxHeader, function: u32, payload: &[u8]| {
            let total = 0x30 + 32 + payload.len();
            let mut raw = vec![0u8; total.div_ceil(8) * 8];
            raw[0x24..0x28].copy_from_slice(&seq.to_le_bytes());
            raw[0x28..0x2c].copy_from_slice(&(total.div_ceil(0x1000) as u32).to_le_bytes());
            let h = RpcHeader {
                header_version: 0x0300_0000,
                signature: u32::from_le_bytes(*b"VRPC"),
                length: (32 + payload.len()) as u32,
                function,
                rpc_result: 0xFFFF_FFFF,
                rpc_result_private: 0xFFFF_FFFF,
                sequence: seq,
                u: 0,
            };
            raw[0x30..0x50].copy_from_slice(&h.encode());
            raw[0x50..0x50 + payload.len()].copy_from_slice(payload);
            let sum = crate::msgq::checksum32(&raw);
            raw[0x20..0x24].copy_from_slice(&sum.to_le_bytes());
            let at = 0x1000 + cmd.entry_off as u64 + cmd.write_ptr as u64 * 0x1000;
            assert!(qm.write(at, &raw));
            cmd.write_ptr = (cmd.write_ptr + total.div_ceil(0x1000) as u32) % cmd.msg_count;
            assert!(qm.write_u32(0x1000 + 16, cmd.write_ptr));
            seq += 1;
        };
        // The status queue: element `slot`'s function, RPC length and payload.
        let status = |slot: u64| {
            let mut e = vec![0u8; 0x1000];
            assert!(qm.read(0x42000 + slot * 0x1000, &mut e));
            let h = RpcHeader::parse(&e[0x30..]);
            let len = h.length as usize;
            let padded = (0x30 + len).div_ceil(8) * 8;
            assert_eq!(crate::msgq::checksum32(&e[..padded]), 0, "slot {slot} checksum");
            (h.function, len, e[0x50..0x30 + len].to_vec())
        };
        let boot = |b: &mut BootModel, cmd: &mut crate::msgq::TxHeader, send: &mut dyn FnMut(&mut crate::msgq::TxHeader, u32, &[u8])| {
            // Bare GSP start with the libos arguments, Booter Load, then the two
            // commands without reply and the doorbell (gsp/boot.rs:146-149).
            b.write32(gsp + falcon::MAILBOX0, libos as u32, &mem);
            b.write32(gsp + falcon::MAILBOX1, (libos >> 32) as u32, &mem);
            b.write32(sec2 + falcon::MAILBOX0, 0x7654_3000, &mem);
            b.write32(sec2 + falcon::MAILBOX1, 0, &mem);
            let mut notes = b.write32(sec2 + falcon::CPUCTL, 2, &mem).unwrap();
            send(cmd, rpc::FN_GSP_SET_SYSTEM_INFO, &vec![0u8; guest.system_info]);
            send(cmd, rpc::FN_SET_REGISTRY, &[8, 0, 0, 0, 0, 0, 0, 0]);
            notes.extend(b.write32(queue_head, 0, &mem).unwrap());
            notes
        };
        let notes = boot(&mut b, &mut cmd, &mut send);
        let first = notes.clone();
        assert!(notes.iter().any(|n| n.contains("queues linked")), "{notes:?}");
        assert_eq!(status(0).0, crate::ver::v570::EV_GSP_RUN_CPU_SEQUENCER);
        assert_eq!(status(0).1, 32 + 40);
        assert_eq!(status(1).0, rpc::EV_GSP_INIT_DONE);
        assert_eq!(status(1).1, 32 + 4);
        assert!(notes.iter().any(|n| n.contains("GSP_SET_SYSTEM_INFO") && n.contains("checksum ok")), "{notes:?}");
        send(&mut cmd, rpc::FN_GET_GSP_STATIC_INFO, &vec![0u8; guest.static_info]);
        b.write32(queue_head, 0, &mem).unwrap();
        let (function, len, payload) = status(2);
        assert_eq!((function, len), (rpc::FN_GET_GSP_STATIC_INFO, 32 + guest.static_info));
        let name = &payload[guest.gpu_name..guest.gpu_name + 64];
        let name = &name[..name.iter().position(|&c| c == 0).expect("NUL-terminated")];
        assert!(std::str::from_utf8(name).unwrap().contains("RTX 2070"), "{name:?}");
        // A control in the guest's frame (nouveau's r570 path has the params at 24), and the
        // reply the same frame with the status at 12 (crate::ver::RmControlFrame).
        // 0x20800A36 is chip info for a pre-610 guest; its PCI ids sit at 12 of the params.
        let mut ctl = vec![0u8; guest.control_params + 88];
        for (o, x) in [
            (v::RM_CONTROL_H_CLIENT, crate::ctrl::INTERNAL_CLIENT),
            (v::RM_CONTROL_H_OBJECT, 0xCA7A_0003),
            (v::RM_CONTROL_CMD, 0x2080_0A36),
            (v::RM_CONTROL_STATUS, 0xFFFF_FFFF),
            (v::RM_CONTROL_PARAMS_SIZE, 88),
        ] {
            ctl[o..o + 4].copy_from_slice(&x.to_le_bytes());
        }
        send(&mut cmd, rpc::FN_GSP_RM_CONTROL, &ctl);
        b.write32(queue_head, 0, &mem).unwrap();
        let (function, len, reply) = status(3);
        assert_eq!((function, len), (rpc::FN_GSP_RM_CONTROL, 32 + ctl.len()));
        let at = |o: usize| u32::from_le_bytes(reply[o..o + 4].try_into().unwrap());
        assert_eq!(at(v::RM_CONTROL_CMD), 0x2080_0A36);
        assert_eq!(at(v::RM_CONTROL_STATUS), rpc::NV_OK);
        assert_eq!(at(guest.control_params + 12), 0x1F02_10DE, "chip info's PCI ids at 12 of the params");
        // Unbind: UNLOADING_GUEST_DRIVER (newLevel 0), reply, MAILBOX0 bit 31.
        send(&mut cmd, crate::gsprpc::FN_UNLOADING_GUEST_DRIVER, &[0u8; 8]);
        b.write32(queue_head, 0, &mem).unwrap();
        assert_eq!(status(4).0, crate::gsprpc::FN_UNLOADING_GUEST_DRIVER);
        assert_ne!(b.read32(gsp + falcon::MAILBOX0).unwrap() & GSP_PROCESSOR_SUSPENDED, 0);
        // Booter Unload, then the re-probe: fresh queues from the CPU, a new Booter Load.
        b.write32(sec2 + falcon::MAILBOX0, 0xff, &mem);
        b.write32(sec2 + falcon::MAILBOX1, 0xff, &mem);
        b.write32(sec2 + falcon::CPUCTL, 2, &mem).unwrap();
        let zero = vec![0u8; 0x80000];
        assert!(qm.write(0x1000, &zero));
        let mut cmd = crate::msgq::TxHeader::standard(0x40000);
        assert!(qm.write(0x1000, &cmd.encode()));
        let notes = boot(&mut b, &mut cmd, &mut send);
        assert!(notes.iter().any(|n| n.contains("previous boot's link dropped")), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("queues linked")), "{notes:?}");
        assert_eq!(status(0).0, crate::ver::v570::EV_GSP_RUN_CPU_SEQUENCER);
        assert_eq!(status(1).0, rpc::EV_GSP_INIT_DONE);
        let _ = std::fs::remove_file(path);
        first
    }

    /// The page directories of BAR1 and BAR2 are empty once a new GSP has started, whatever the
    /// previous driver mapped there.
    #[test]
    fn a_new_gsp_finds_empty_bar_roots() {
        let f = crate::fixture::rtx2070();
        let mut b = BootModel::new(f.chip, crate::fb::FbLayout::plain(1 << 30), f.identity(1 << 30));
        b.clear_bar_roots(); // no boot yet, no roots
        b.wpr = Some(WprLayout { non_wpr_heap_offset: 0x3000_0000, ..Default::default() });
        for root in [0x3000_0000u64, 0x3000_1000] {
            assert!(b.fb.write(root + 0xFF8, &[0x55; 8]));
        }
        b.clear_bar_roots();
        for root in [0x3000_0000u64, 0x3000_1000] {
            let mut entry = [0xFF; 8];
            assert!(b.fb.read(root + 0xFF8, &mut entry));
            assert_eq!(entry, [0; 8]);
        }
    }

    /// nouveau's order (Linux 7.2.7 r570 path): GSP_SET_SYSTEM_INFO and SET_REGISTRY are
    /// queued and the doorbell rung before the GSP mailboxes carry the libos arguments, then
    /// FWSEC, the mailboxes, Booter Load, and only polling for GSP_INIT_DONE. The queues link
    /// at the Booter Load (GSP-RM's init), the first element's frame chooses 570, and the
    /// sequencer and GSP_INIT_DONE are in the status queue without a further doorbell.
    #[test]
    fn nouveau_570_queues_before_the_boot_link_at_booter_load() {
        use crate::msgq::tests::queue_fixture;
        use crate::ver::{GuestAbi, TestGuest};
        let _g = TestGuest::pin(None);
        let f = crate::fixture::rtx2070();
        let (mem, pages, base, path) = queue_fixture("nouveau570-early");
        let mut b = BootModel::new(f.chip, crate::fb::FbLayout::plain(1 << 30), f.identity(1 << 30));
        let (gsp, sec2, queue_head) = (0x0011_0000u64, 0x0084_0000u64, 0x0011_0C00u64);
        let (libos, rmargs) = (base + 0x90000, base + 0x91000);
        let id8 = |s: &str| s.bytes().fold(0u64, |a, c| (a << 8) | c as u64);
        assert!(mem.write(libos, &id8("LOGINIT").to_le_bytes()));
        assert!(mem.write(libos + 32, &id8("RMARGS").to_le_bytes()));
        assert!(mem.write(libos + 40, &rmargs.to_le_bytes()));
        assert!(mem.write(rmargs, &base.to_le_bytes()));
        assert!(mem.write(rmargs + 8, &129u32.to_le_bytes()));
        assert!(mem.write(rmargs + 16, &0x1000u64.to_le_bytes()));
        assert!(mem.write(rmargs + 24, &0x41000u64.to_le_bytes()));
        let mut cmd = crate::msgq::TxHeader::standard(0x40000);
        let qm = QueueMemory::new(&mem, &pages);
        assert!(qm.write(0x1000, &cmd.encode()));
        // Two pre-610 (0x30) elements, as r535/rpc.c frames them, and their doorbells.
        for (seq, (function, len)) in [(rpc::FN_GSP_SET_SYSTEM_INFO, 928usize), (rpc::FN_SET_REGISTRY, 8)]
            .into_iter()
            .enumerate()
        {
            let total = 0x30 + 32 + len;
            let mut raw = vec![0u8; total.div_ceil(8) * 8];
            raw[0x24..0x28].copy_from_slice(&(seq as u32).to_le_bytes());
            raw[0x28..0x2c].copy_from_slice(&1u32.to_le_bytes());
            let h = RpcHeader {
                header_version: 0x0300_0000,
                signature: u32::from_le_bytes(*b"VRPC"),
                length: (32 + len) as u32,
                function,
                rpc_result: 0xFFFF_FFFF,
                rpc_result_private: 0xFFFF_FFFF,
                sequence: seq as u32,
                u: 0,
            };
            raw[0x30..0x50].copy_from_slice(&h.encode());
            if function == rpc::FN_SET_REGISTRY {
                raw[0x50] = 8; // an empty PACKED_REGISTRY_TABLE: size 8, 0 entries
            }
            let sum = crate::msgq::checksum32(&raw);
            raw[0x20..0x24].copy_from_slice(&sum.to_le_bytes());
            let at = 0x1000 + cmd.entry_off as u64 + cmd.write_ptr as u64 * 0x1000;
            assert!(qm.write(at, &raw));
            cmd.write_ptr += 1;
            assert!(qm.write_u32(0x1000 + 16, cmd.write_ptr));
            let notes = b.write32(queue_head, 0, &mem).unwrap();
            assert!(notes.iter().any(|n| n.contains("not linked")), "{notes:?}");
        }
        // FWSEC is left out; the mailboxes, then Booter Load on SEC2.
        b.write32(gsp + falcon::MAILBOX0, libos as u32, &mem);
        b.write32(gsp + falcon::MAILBOX1, (libos >> 32) as u32, &mem);
        b.write32(sec2 + falcon::MAILBOX0, 0x7654_3000, &mem);
        b.write32(sec2 + falcon::MAILBOX1, 0, &mem);
        let notes = b.write32(sec2 + falcon::CPUCTL, 2, &mem).unwrap();
        assert!(notes.iter().any(|n| n.contains("queued before GSP-RM started")), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("queues linked")), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("GSP_SET_SYSTEM_INFO") && n.contains("checksum ok")), "{notes:?}");
        assert_eq!(crate::ver::guest(), GuestAbi::V570, "chosen by the first element's frame");
        let status = |slot: u64| {
            let mut e = vec![0u8; 0x1000];
            assert!(qm.read(0x42000 + slot * 0x1000, &mut e));
            RpcHeader::parse(&e[0x30..]).function
        };
        assert_eq!(status(0), crate::ver::v570::EV_GSP_RUN_CPU_SEQUENCER);
        assert_eq!(status(1), rpc::EV_GSP_INIT_DONE);
        // An empty command queue at the Booter Load keeps the doorbell link (nova-core's order,
        // `nova_570_boot_through_the_queue`).
        //
        // Allocations with hObject 0 (nouveau's user-channel objects): RM assigns the handle
        // and returns it in the reply; a root with 0 gets a client handle.
        let mut alloc = |seq: u32, h_client: u32, h_parent: u32, class: u32, params: usize| {
            let mut body = vec![0u8; v::RM_ALLOC_PARAMS + params];
            for (o, x) in [
                (v::RM_ALLOC_H_CLIENT, h_client),
                (v::RM_ALLOC_H_PARENT, h_parent),
                (v::RM_ALLOC_H_OBJECT, 0),
                (v::RM_ALLOC_H_CLASS, class),
                (v::RM_ALLOC_PARAMS_SIZE, params as u32),
            ] {
                body[o..o + 4].copy_from_slice(&x.to_le_bytes());
            }
            let total = 0x30 + 32 + body.len();
            let mut raw = vec![0u8; total.div_ceil(8) * 8];
            raw[0x24..0x28].copy_from_slice(&seq.to_le_bytes());
            raw[0x28..0x2c].copy_from_slice(&1u32.to_le_bytes());
            let h = RpcHeader {
                header_version: 0x0300_0000,
                signature: u32::from_le_bytes(*b"VRPC"),
                length: (32 + body.len()) as u32,
                function: rpc::FN_GSP_RM_ALLOC,
                rpc_result: 0xFFFF_FFFF,
                rpc_result_private: 0xFFFF_FFFF,
                sequence: seq,
                u: 0,
            };
            raw[0x30..0x50].copy_from_slice(&h.encode());
            raw[0x50..0x50 + body.len()].copy_from_slice(&body);
            let sum = crate::msgq::checksum32(&raw);
            raw[0x20..0x24].copy_from_slice(&sum.to_le_bytes());
            let at = 0x1000 + cmd.entry_off as u64 + cmd.write_ptr as u64 * 0x1000;
            assert!(qm.write(at, &raw));
            cmd.write_ptr += 1;
            assert!(qm.write_u32(0x1000 + 16, cmd.write_ptr));
            b.write32(queue_head, 0, &mem).unwrap()
        };
        let reply = |slot: u64| {
            let mut e = vec![0u8; 0x1000];
            assert!(qm.read(0x42000 + slot * 0x1000, &mut e));
            let at = |o: usize| u32::from_le_bytes(e[0x50 + o..0x54 + o].try_into().unwrap());
            (at(v::RM_ALLOC_H_CLIENT), at(v::RM_ALLOC_H_OBJECT), at(v::RM_ALLOC_STATUS))
        };
        let notes = alloc(2, 0, 0, v::NV01_ROOT, 120);
        assert!(notes.iter().any(|n| n.contains("handle 0xc1d00000 assigned")), "{notes:?}");
        assert_eq!(reply(2), (0xc1d0_0000, 0xc1d0_0000, rpc::NV_OK));
        alloc(3, 0xc1d0_0000, 0xc1d0_0000, v::NV01_DEVICE_0, 56);
        assert_eq!(reply(3), (0xc1d0_0000, 0xcaf0_0000, rpc::NV_OK));
        alloc(4, 0xc1d0_0000, 0xcaf0_0000, v::NV20_SUBDEVICE_0, 4);
        assert_eq!(reply(4), (0xc1d0_0000, 0xcaf0_0001, rpc::NV_OK), "the next free handle");
        let _ = std::fs::remove_file(path);
    }

    /// A 610 guest (OpenRM 610.57.04) on message queue v0: RMARGS without the 615 magic and
    /// 610-framed elements (MCTP/NVDM header, the RPC header at 0x10). The link sends
    /// GSP_INIT_DONE alone (no CPU sequencer), the registry keys are checked (nova's are
    /// not), and GET_GSP_STATIC_INFO is the 610 struct (0x640 bytes). Returns the notes of
    /// the link and the static-info reply's length.
    fn v610_boot(tag: &str) -> (Vec<String>, usize) {
        use crate::msgq::tests::{cpu_raw, element_for, queue_fixture, request};
        let f = crate::fixture::rtx2070();
        let (mem, pages, base, path) = queue_fixture(tag);
        let mut b = BootModel::new(f.chip, crate::fb::FbLayout::plain(1 << 30), f.identity(1 << 30));
        let (gsp, sec2, queue_head) = (0x0011_0000u64, 0x0084_0000u64, 0x0011_0C00u64);
        let (libos, rmargs) = (base + 0x90000, base + 0x91000);
        let id8 = |s: &str| s.bytes().fold(0u64, |a, c| (a << 8) | c as u64);
        assert!(mem.write(libos, &id8("LOGINIT").to_le_bytes()));
        assert!(mem.write(libos + 32, &id8("RMARGS").to_le_bytes()));
        assert!(mem.write(libos + 40, &rmargs.to_le_bytes()));
        assert!(mem.write(rmargs, &base.to_le_bytes()));
        assert!(mem.write(rmargs + 8, &129u32.to_le_bytes()));
        assert!(mem.write(rmargs + 16, &0x1000u64.to_le_bytes()));
        assert!(mem.write(rmargs + 24, &0x41000u64.to_le_bytes()));
        let mut cmd = crate::msgq::TxHeader::standard(0x40000);
        let qm = QueueMemory::new(&mem, &pages);
        assert!(qm.write(0x1000, &cmd.encode()));
        b.write32(gsp + falcon::MAILBOX0, libos as u32, &mem);
        b.write32(gsp + falcon::MAILBOX1, (libos >> 32) as u32, &mem);
        b.write32(sec2 + falcon::MAILBOX0, 0x7654_3000, &mem);
        b.write32(sec2 + falcon::MAILBOX1, 0, &mem);
        let mut notes = b.write32(sec2 + falcon::CPUCTL, 2, &mem).unwrap();
        let el = crate::ver::ElementLayout::V610;
        cpu_raw(&qm, &mut cmd, &element_for(el, 0, &request(rpc::FN_GSP_SET_SYSTEM_INFO), &[0u8; 928]));
        cpu_raw(&qm, &mut cmd, &element_for(el, 1, &request(rpc::FN_SET_REGISTRY), &[8, 0, 0, 0, 0, 0, 0, 0]));
        notes.extend(b.write32(queue_head, 0, &mem).unwrap());
        assert_eq!(b.transport(), GspTransport::MsgqV1);
        assert!(notes.iter().any(|n| n.contains("queues linked")), "{notes:?}");
        // The status queue: one element, GSP_INIT_DONE with its 610 payload (1 byte).
        let mut e = vec![0u8; 0x1000];
        assert!(qm.read(0x42000, &mut e));
        let h = RpcHeader::parse(&e[0x10..]);
        assert_eq!((h.function, h.length), (rpc::EV_GSP_INIT_DONE, 32 + 1), "{notes:?}");
        assert!(qm.read(0x43000, &mut e));
        assert_ne!(RpcHeader::parse(&e[0x10..]).function, rpc::EV_GSP_INIT_DONE, "one event only");
        cpu_raw(&qm, &mut cmd, &element_for(el, 2, &request(rpc::FN_GET_GSP_STATIC_INFO), &[0u8; 0x640]));
        b.write32(queue_head, 0, &mem).unwrap();
        assert!(qm.read(0x43000, &mut e));
        let h = RpcHeader::parse(&e[0x10..]);
        assert_eq!(h.function, rpc::FN_GET_GSP_STATIC_INFO);
        let _ = std::fs::remove_file(path);
        (notes, h.length as usize - 32)
    }

    /// A 610 guest chooses 610: the RMARGS probe says message queue v0, the first element's
    /// frame says 610, the registry keys are checked, and the static info is 610's.
    #[test]
    fn a_610_guest_is_chosen_from_its_first_element() {
        use crate::ver::{GuestAbi, TestGuest};
        let _g = TestGuest::pin(None);
        let (notes, static_len) = v610_boot("v610-auto");
        assert_eq!(crate::ver::guest(), GuestAbi::V610);
        assert!(notes.iter().any(|n| n.contains("guest ABI 610") && n.contains("V610")), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("WARNING guest registry")), "{notes:?}");
        assert_eq!(static_len, 0x640);
    }

    /// The captured 615 guest chooses 615 without a pin: the early QUEUE_HEAD write links
    /// nothing, Booter Load reads the RMARGS magic and links message queue v2, the GMCAPI
    /// init is answered, and 0x20800A36 is the fabric-probe sync (echo), not 610 chip info.
    #[test]
    fn the_615_guest_is_chosen_from_its_rmargs() {
        use crate::ver::{GuestAbi, TestGuest};
        let _g = TestGuest::pin(None);
        let (mem, path) = guest_615("auto");
        let f = crate::fixture::rtx2070();
        let mut b = BootModel::new(f.chip, crate::fb::FbLayout::plain(4 << 30), f.identity(4 << 30));
        assert_eq!((b.transport(), crate::ver::guest()), (GspTransport::MsgqV1, GuestAbi::V610));
        let notes = b.write32(0x0011_0C00, 0, &mem).unwrap();
        assert!(notes.iter().any(|n| n.contains("not linked")), "{notes:?}");
        let notes = booter_load(&mut b, &mem);
        assert!(notes.iter().any(|n| n.starts_with("guest ABI 615") && n.contains("GSP ")), "{notes:?}");
        assert!(notes.iter().any(|n| n.starts_with("queues linked (v2)")), "{notes:?}");
        assert_eq!((b.transport(), crate::ver::guest()), (GspTransport::MsgqV2, GuestAbi::V615));
        let _ = std::fs::remove_file(&path);
        drop(b);
        let mut g = Guest615::boot("auto-ctrl");
        let mut p = [0u8; 16];
        p[0] = 1;
        p[8] = 0xAA;
        let (_, out) = g.rpc(
            rpc::FN_GSP_RM_CONTROL,
            &control_request(crate::ctrl::INTERNAL_CLIENT, 0xCA7A_0003, 0x2080_0A36, &p),
        );
        let (result, body) = Guest615::reply(&out, rpc::FN_GSP_RM_CONTROL).expect("control reply");
        assert_eq!(result, rpc::NV_OK);
        let st = u32::from_le_bytes(body[v::RM_CONTROL_STATUS..][..4].try_into().unwrap());
        assert_eq!(st, rpc::NV_OK);
        assert_eq!(&body[v::RM_CONTROL_PARAMS..][..16], &p, "echoed: the fabric-probe sync");
    }

    /// One binary, one process, three guests in turn (D14): nova-core (570), a 610 guest
    /// and the 615 guest each get their own ABI from what they show at their GSP boot,
    /// whatever the previous guest was.
    #[test]
    fn one_binary_serves_nova_610_and_615_in_turn() {
        use crate::ver::{GuestAbi, TestGuest};
        let _g = TestGuest::pin(None);
        older_boot("turn-nova", &NOVA_570);
        assert_eq!(crate::ver::guest(), GuestAbi::V570);
        let (_, static_len) = v610_boot("turn-610");
        assert_eq!((crate::ver::guest(), static_len), (GuestAbi::V610, 0x640));
        let g = Guest615::boot("turn-615");
        assert_eq!((g.b.transport(), crate::ver::guest()), (GspTransport::MsgqV2, GuestAbi::V615));
        drop(g);
        older_boot("turn-nova-again", &NOVA_570);
        assert_eq!(crate::ver::guest(), GuestAbi::V570);
    }

    /// Guest memory holding what the 615.71.09 guest prepared before its GSP boot, as
    /// captured from guest RAM (caraxes/runs/guest-driver-2026-09-24/615.71.09/unlinked/):
    /// the WPR meta at 0x769c000, the libos init arguments at 0x769d000, RMARGS
    /// (`GSP_ARGUMENTS_CACHED`) at 0x769e000, and the 129-page shared queue buffer at
    /// 0x88a00000 with the page table and the v2 command-queue header.
    pub(crate) fn guest_615(tag: &str) -> (GuestMemory, std::path::PathBuf) {
        use std::io::Write;
        const RUN: &str = "../../caraxes/runs/guest-driver-2026-09-24/615.71.09/unlinked";
        let read = |f: &str| std::fs::read(format!("{RUN}/{f}")).unwrap();
        let path = crate::msgq::tests::own_path(&format!("nvgpu-boot615-{tag}"));
        let mut f = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        f.write_all(&vec![0u8; 0x100000]).unwrap();
        let mut mem = GuestMemory::new();
        mem.map(0x0769_0000, 0x20000, 0, &f).unwrap();
        mem.map(0x88a0_0000, 0x81000, 0x20000, &f).unwrap();
        assert!(mem.write(0x0769_c000, &read("wpr-meta.bin")));
        assert!(mem.write(0x0769_d000, &read("libos-init-args.bin")));
        assert!(mem.write(0x0769_e000, &read("gsp-arguments-cached.bin")));
        assert!(mem.write(0x88a0_0000, &read("queue-page-table.bin")));
        assert!(mem.write(0x88a0_1000, &read("cmd-queue-first-page.bin")));
        (mem, path)
    }

    /// Booter-Load of the Turing boot model with the libos arguments in the GSP mailboxes
    /// and the WPR meta in SEC2's, as `kgspBootstrap_TU102` of 615 drives it
    /// (kernel_gsp_tu102.c:429-437).
    pub(crate) fn booter_load(b: &mut BootModel, mem: &GuestMemory) -> Vec<String> {
        let (gsp, sec2) = (0x0011_0000u64, 0x0084_0000u64);
        b.write32(gsp + falcon::MAILBOX0, 0x0769_d000, mem);
        b.write32(gsp + falcon::MAILBOX1, 0, mem);
        b.write32(sec2 + falcon::MAILBOX0, 0x0769_c000, mem);
        b.write32(sec2 + falcon::MAILBOX1, 0, mem);
        b.write32(sec2 + falcon::CPUCTL, 2, mem).unwrap()
    }

    /// The 615 path end to end against the captured guest: the pre-boot QUEUE_HEAD
    /// write is no doorbell, the queues link at Booter-Load with the status header
    /// msgqRxLink wants, the captured first GMCAPI_CMD_GSP_INIT is answered with NVKV
    /// static info the kernel's key handler accepts, and the pointers travel in the
    /// NV_PGSP_QUEUE_* and MSGQ_* registers.
    #[test]
    fn boot_615_link_and_gsp_init_from_the_captured_guest() {
        let (mem, path) = guest_615("init");
        let f = crate::fixture::rtx2070();
        let mut b = BootModel::new(f.chip, crate::fb::FbLayout::plain(4 << 30), f.identity(4 << 30))
            .with_transport(GspTransport::MsgqV2);
        let (cmd_head, cmd_tail, msg_head, msg_tail) =
            (0x0011_0C00u64, 0x0011_0C04u64, 0x0011_0C80u64, 0x0011_0C84u64);
        // msgqTxCreate before the boot (msgq.c:175-177): no link, no reply.
        let notes = b.write32(cmd_head, 0, &mem).unwrap();
        assert!(notes.iter().any(|n| n.contains("not linked yet")), "{notes:?}");
        let notes = booter_load(&mut b, &mem);
        assert!(notes.iter().any(|n| n.starts_with("rmargs (615): size 184 flags 0x2 sharedMemPhysAddr 0x88a00000 pages 129")), "{notes:?}");
        assert!(notes.iter().any(|n| n.starts_with("queues linked (v2)")), "{notes:?}");
        let mut hdr = [0u8; 32];
        assert!(mem.read(0x88a0_0000 + 0x41000, &mut hdr));
        // The header the linked capture wrote by hand (guest-driver-versions.md §5.3).
        assert_eq!(
            hdr.iter().map(|x| format!("{x:02x}")).collect::<String>(),
            "0200000000000400001000003f00000000100000000000000000000000000000"
        );
        assert_eq!((b.read32(cmd_tail), b.read32(msg_head)), (Some(0), Some(0)));

        // The guest links its status queue, queues GSP_INIT and rings.
        let slot0 = std::fs::read(
            "../../caraxes/runs/guest-driver-2026-09-24/615.71.09/linked/gmcapi-gsp-init-slot0.bin",
        )
        .unwrap();
        assert!(mem.write(0x88a0_0000 + 0x2000, &slot0));
        b.write32(msg_tail, 0, &mem);
        let notes = b.write32(cmd_head, 1, &mem).unwrap();
        assert!(notes.iter().any(|n| n.contains("GMCAPI_GSP_INIT (65537) sequence 0")), "{notes:?}");
        assert!(
            notes.iter().any(|n| n.contains("\"NVRM\" \"615.71.09\"") && n.contains("bars 0xe6000000/0x3fffe0000000/0x3ffffc000000/0x0")),
            "{notes:?}"
        );
        assert!(notes.iter().any(|n| n.starts_with("registry RmRcWatchdog = U32(0)")), "{notes:?}");
        // The captured guest carries the three keys the device needs (gspboot.rs).
        assert!(!notes.iter().any(|n| n.contains("WARNING guest registry")), "{notes:?}");
        assert!(notes.iter().any(|n| n.starts_with("tx seq 0 reply GMCAPI_GSP_INIT sequence 0 result 0x0")), "{notes:?}");
        assert_eq!(b.ctrl.bar_offsets, [0xe600_0000, 0x3fff_e000_0000, 0x3fff_fc00_0000, 0]);
        // QUEUE_TAIL: one element consumed; MSGQ_HEAD: one element published.
        assert_eq!((b.read32(cmd_tail), b.read32(msg_head)), (Some(1), Some(1)));
        // The CPU's view of the response (message_queue_cpu.c:634-822, gpu.c:7887-7893).
        let mut el = vec![0u8; 0x1000];
        assert!(mem.read(0x88a0_0000 + 0x42000, &mut el));
        let u32_at = |o: usize| u32::from_le_bytes(el[o..o + 4].try_into().unwrap());
        assert_eq!((u32_at(0), u32_at(8), u32_at(12)), (0x4D43_5450, 0xC000_0001, 0x2610_DE7E));
        let g = crate::gmcapi::Header::parse(&el[24..]).unwrap();
        assert_eq!((g.command, g.sequence, g.request_or_status), (0x0101_0001, 0, 0));
        assert_eq!(u32_at(4) as usize, 24 + 40 + g.size as usize);
        assert!(g.size <= 0xc000);
        let data = &el[64..64 + g.size as usize];
        let keys = crate::rpc::tests::kernel_accepts(&crate::gmcapi::words(data)).unwrap();
        assert!(keys.iter().any(|e| e.key == crate::gmcapi::sc::GPU_NAME_STRING));
        // A driver reload creates the command queue anew (QUEUE_HEAD := 0): the link
        // goes until GSP-RM starts again.
        let notes = b.write32(cmd_head, 0, &mem).unwrap();
        assert!(notes.iter().any(|n| n.contains("link dropped")), "{notes:?}");
        assert_eq!(b.read32(msg_head), Some(0), "the falcon register again");
        b.reset();
        assert_eq!(b.transport(), GspTransport::MsgqV2, "a reset keeps the transport");
        let _ = std::fs::remove_file(&path);
    }

    /// The command-queue head writes through the ioeventfd (`CARAXES_RPC_IOEVENTFD=1`):
    /// the count without the values. msgqTxCreate's write before the boot is taken at the
    /// link; each later write is served with the head reconstructed from the ring, as the
    /// trapped write with its value would be; a write that published nothing while linked
    /// is the reload's 0 and drops the link. A 610 transport gets its plain doorbell.
    #[test]
    fn head_writes_without_their_value_are_served_from_the_ring() {
        use std::io::Write;
        let (mem, path) = guest_615("rpcfd");
        let f = crate::fixture::rtx2070();
        // SAFETY: a plain syscall; checked below.
        let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
        assert!(raw >= 0);
        // SAFETY: a new descriptor nothing else owns.
        let efd = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(raw) };
        let guest_write = |n: u64| (&efd).write_all(&n.to_ne_bytes()).unwrap();
        let mut b = BootModel::new(f.chip, crate::fb::FbLayout::plain(4 << 30), f.identity(4 << 30))
            .with_transport(GspTransport::MsgqV2)
            .with_rpc_eventfd(efd.try_clone().unwrap())
            .unwrap();
        assert_eq!(b.cmd_head_register(), Some(CMD_HEAD));
        assert_eq!(b.take_rpc_writes(), 0, "nothing counted, and the read does not block");
        guest_write(1); // msgqTxCreate (msgq.c:176)
        let notes = booter_load(&mut b, &mem);
        assert!(notes.iter().any(|n| n.contains("1 head write(s) before the link")), "{notes:?}");
        assert!(notes.iter().any(|n| n.starts_with("queues linked (v2)")), "{notes:?}");
        // GSP_INIT published at slot 0: head 1, served as the trapped write.
        let slot0 = std::fs::read(
            "../../caraxes/runs/guest-driver-2026-09-24/615.71.09/linked/gmcapi-gsp-init-slot0.bin",
        )
        .unwrap();
        assert!(mem.write(0x88a0_0000 + 0x2000, &slot0));
        b.write32(MSGQ_TAIL, 0, &mem);
        let (v, note) = b.cmd_head_from_ring(&mem);
        assert_eq!(v, Some(1), "{note}");
        let notes = b.write32(CMD_HEAD, 1, &mem).unwrap();
        assert!(notes.iter().any(|n| n.starts_with("tx seq 0 reply GMCAPI_GSP_INIT")), "{notes:?}");
        // A second count before the element is written would be a create write; after
        // the RPC is written it is the RPC.
        let pages = QueueMemory::read_page_table(&mem, 0x88a0_0000, 129).unwrap();
        let mut cpu = crate::msgq::v2::tests::Cpu {
            hdr: crate::msgq::v2::TxHeaderV2::standard(0x40000),
            write_ptr: 1,
            read_ptr: 0,
        };
        let h = RpcHeader {
            header_version: v::RPC_HEADER_VERSION,
            signature: v::RPC_SIGNATURE,
            length: v::RPC_HEADER_SIZE as u32,
            function: rpc::FN_SET_GUEST_SYSTEM_INFO,
            rpc_result: 0xFFFF_FFFF,
            rpc_result_private: 0xFFFF_FFFF,
            sequence: 1,
            u: 0,
        };
        {
            let qm = QueueMemory::new(&mem, &pages);
            let mut body = h.encode().to_vec();
            body.extend_from_slice(&[0u8; 792]);
            let mut hh = h;
            hh.length = body.len() as u32;
            body[..32].copy_from_slice(&hh.encode());
            cpu.send(&qm, crate::msgq::v2::NVDM_TYPE_RM_RPC, &body);
        }
        let (v, note) = b.cmd_head_from_ring(&mem);
        assert_eq!(v, Some(2), "{note}");
        let notes = b.write32(CMD_HEAD, 2, &mem).unwrap();
        assert!(notes.iter().any(|n| n.contains("SET_GUEST_SYSTEM_INFO")), "{notes:?}");
        // A driver reload: msgqTxCreate's 0 publishes nothing; the slot at our read
        // pointer was never written (0): the link drops as for the trapped 0.
        let (v, note) = b.cmd_head_from_ring(&mem);
        assert_eq!(v, Some(0), "{note}");
        assert!(note.contains("created anew"), "{note}");
        let notes = b.write32(CMD_HEAD, 0, &mem).unwrap();
        assert!(notes.iter().any(|n| n.contains("link dropped")), "{notes:?}");
        // Unlinked now: a count is noted only.
        assert_eq!(b.cmd_head_from_ring(&mem).0, None);
        let st = b.rpc_eventfd_stats;
        assert_eq!((st.writes, st.elements, st.before_link, st.recreated), (5, 2, 2, 1));
        // The reset keeps the eventfd and the counters, and that scans look for lost doorbells.
        b.ctrl.channels.scanned = true;
        b.reset();
        assert!(b.ctrl.channels.scanned);
        guest_write(3);
        assert_eq!(b.take_rpc_writes(), 3);
        assert_eq!(b.rpc_eventfd_stats.writes, 5);
        // The 610 transport: the register is a doorbell of value 0.
        let mut b610 = BootModel::new(f.chip, crate::fb::FbLayout::plain(4 << 30), f.identity(4 << 30))
            .with_transport(GspTransport::MsgqV1);
        assert_eq!(b610.cmd_head_from_ring(&mem).0, Some(0));
        let _ = std::fs::remove_file(&path);
    }

    /// The captured 615 guest past `GMCAPI_CMD_GSP_INIT`, with the CPU's side of both
    /// queues (msgq/v2.rs `Cpu`): what the tests of the RPCs that follow the init send
    /// their requests through.
    pub(crate) struct Guest615 {
        pub b: BootModel,
        pub mem: GuestMemory,
        pub path: std::path::PathBuf,
        pub(crate) pages: Vec<u64>,
        pub(crate) cpu: crate::msgq::v2::tests::Cpu,
        pub(crate) sequence: u32,
    }

    pub(crate) const CMD_HEAD: u64 = 0x0011_0C00;
    const MSGQ_HEAD: u64 = 0x0011_0C80;
    pub(crate) const MSGQ_TAIL: u64 = 0x0011_0C84;

    impl Guest615 {
        /// The captured 615 guest booted against a device that lets the guest choose: the
        /// RMARGS magic selects message queue v2 and the 615 layouts at Booter Load, as in
        /// the one binary (the guest ABI stays 615 on this test thread afterwards).
        pub fn boot(tag: &str) -> Self {
            let (mem, path) = guest_615(tag);
            let f = crate::fixture::rtx2070();
            let mut b = BootModel::new(f.chip, crate::fb::FbLayout::plain(4 << 30), f.identity(4 << 30));
            assert!(b.guest_chooses());
            b.write32(CMD_HEAD, 0, &mem);
            let notes = booter_load(&mut b, &mem);
            assert_eq!(b.transport(), GspTransport::MsgqV2, "{notes:?}");
            assert_eq!(crate::ver::guest(), crate::ver::GuestAbi::V615);
            let slot0 = std::fs::read(
                "../../caraxes/runs/guest-driver-2026-09-24/615.71.09/linked/gmcapi-gsp-init-slot0.bin",
            )
            .unwrap();
            assert!(mem.write(0x88a0_0000 + 0x2000, &slot0));
            b.write32(MSGQ_TAIL, 0, &mem);
            b.write32(CMD_HEAD, 1, &mem);
            let pages = QueueMemory::read_page_table(&mem, 0x88a0_0000, 129).unwrap();
            let cpu = crate::msgq::v2::tests::Cpu {
                hdr: crate::msgq::v2::TxHeaderV2::standard(0x40000),
                write_ptr: 1,
                read_ptr: 0,
            };
            let mut g = Guest615 { b, mem, path, pages, cpu, sequence: 1 };
            let init = g.drain();
            assert_eq!(init.len(), 1, "the GSP_INIT response");
            g
        }

        /// Every element the device published since the last call, as (NVDM type, body).
        pub fn drain(&mut self) -> Vec<(u32, Vec<u8>)> {
            let head = self.b.read32(MSGQ_HEAD).unwrap();
            let mut out = Vec::new();
            {
                let qm = QueueMemory::new(&self.mem, &self.pages);
                while let Some(e) = self.cpu.receive(&qm, head) {
                    out.push(e);
                }
            }
            self.b.write32(MSGQ_TAIL, self.cpu.read_ptr, &self.mem);
            out
        }

        /// Send one element of type `nvdm` and return the device's notes and every
        /// element it published.
        pub fn send(&mut self, nvdm: u32, body: &[u8]) -> (Vec<String>, Vec<(u32, Vec<u8>)>) {
            {
                let qm = QueueMemory::new(&self.mem, &self.pages);
                self.cpu.send(&qm, nvdm, body);
            }
            let notes = self.b.write32(CMD_HEAD, self.cpu.write_ptr, &self.mem).unwrap();
            (notes, self.drain())
        }

        /// Send one RPC and return the device's notes and every element it published.
        pub fn rpc(&mut self, function: u32, payload: &[u8]) -> (Vec<String>, Vec<(u32, Vec<u8>)>) {
            let h = RpcHeader {
                header_version: v::RPC_HEADER_VERSION,
                signature: v::RPC_SIGNATURE,
                length: (v::RPC_HEADER_SIZE + payload.len()) as u32,
                function,
                rpc_result: 0xFFFF_FFFF,
                rpc_result_private: 0xFFFF_FFFF,
                sequence: self.sequence,
                u: 0,
            };
            self.sequence += 1;
            let mut body = h.encode().to_vec();
            body.extend_from_slice(payload);
            self.send(crate::msgq::v2::NVDM_TYPE_RM_RPC, &body)
        }

        /// The RPC element for `function` among `elements`: (rpc_result, payload).
        pub fn reply(elements: &[(u32, Vec<u8>)], function: u32) -> Option<(u32, Vec<u8>)> {
            elements.iter().find_map(|(t, body)| {
                let h = RpcHeader::parse(body);
                (*t == crate::msgq::v2::NVDM_TYPE_RM_RPC && h.function == function)
                    .then(|| (h.rpc_result, body[v::RPC_HEADER_SIZE..h.length as usize].to_vec()))
            })
        }
    }

    impl Drop for Guest615 {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// BootModel must route both an ordinary GMCAPI reply and an answerable framing
    /// rejection through the typed response path. In both cases the kernel waiter's
    /// 64-bit sequence survives instead of being narrowed through `RpcHeader`.
    #[test]
    fn boot_615_gmcapi_replies_preserve_u64_sequence() {
        let mut guest = Guest615::boot("gmc-sequence");
        let request = crate::gmcapi::Header {
            command: crate::gmcapi::CMD_GSP_INIT,
            size: 0,
            sequence: 0x1_0000_0001,
            request_or_status: crate::gmcapi::GSP_INIT_MAX_RESPONSE as u32,
        };
        let (notes, elements) = guest.send(
            crate::msgq::v2::NVDM_TYPE_GMCAPI,
            &request.encode(),
        );
        assert!(notes.iter().any(|n| n.contains("sequence 4294967297")), "{notes:?}");
        assert_eq!(elements.len(), 1);
        let response = crate::gmcapi::Header::parse(&elements[0].1).unwrap();
        assert_eq!(
            (elements[0].0, response.id(), response.sequence, response.request_or_status),
            (
                crate::msgq::v2::NVDM_TYPE_GMCAPI,
                crate::gmcapi::CMD_GSP_INIT,
                0x1_0000_0001,
                rpc::NV_OK
            )
        );
        assert!(response.is_response());

        guest.b.set_rpc_diagnostics(false);
        let malformed = crate::gmcapi::Header {
            sequence: 0x2_0000_0001,
            ..request
        };
        let body = malformed.encode().to_vec();
        let mut raw = {
            let qm = QueueMemory::new(&guest.mem, &guest.pages);
            guest.cpu.send(&qm, crate::msgq::v2::NVDM_TYPE_GMCAPI, &body)
        };
        // Rewind and overwrite the just-built slot with a bad MCTP magic. Its intact
        // GMCAPI header still makes the rejection answerable.
        guest.cpu.write_ptr -= raw.len().div_ceil(0x1000) as u32;
        raw[..4].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        {
            let qm = QueueMemory::new(&guest.mem, &guest.pages);
            guest.cpu.raw(&qm, &raw);
        }
        let notes = guest.b.write32(CMD_HEAD, guest.cpu.write_ptr, &guest.mem).unwrap();
        let elements = guest.drain();
        assert!(notes.iter().any(|n| n.contains("sequence 8589934593")), "{notes:?}");
        assert_eq!(elements.len(), 1);
        let response = crate::gmcapi::Header::parse(&elements[0].1).unwrap();
        assert_eq!(
            (response.id(), response.sequence, response.request_or_status),
            (
                crate::gmcapi::CMD_GSP_INIT,
                0x2_0000_0001,
                crate::msgq::NV_ERR_INVALID_DATA
            )
        );
        assert!(response.is_response());
    }

    /// A `GSP_RM_ALLOC` request of client `c` under parent `c`.
    pub(crate) fn alloc_request(c: u32, h: u32, class: u32, params: &[u8]) -> Vec<u8> {
        let mut p = vec![0u8; v::RM_ALLOC_PARAMS];
        for (o, x) in [
            (v::RM_ALLOC_H_CLIENT, c),
            (v::RM_ALLOC_H_PARENT, c),
            (v::RM_ALLOC_H_OBJECT, h),
            (v::RM_ALLOC_H_CLASS, class),
            (v::RM_ALLOC_PARAMS_SIZE, params.len() as u32),
        ] {
            p[o..o + 4].copy_from_slice(&x.to_le_bytes());
        }
        p.extend_from_slice(params);
        p
    }

    /// A `GSP_RM_CONTROL` request.
    pub(crate) fn control_request(c: u32, h: u32, cmd: u32, params: &[u8]) -> Vec<u8> {
        let mut p = vec![0u8; v::RM_CONTROL_PARAMS];
        for (o, x) in [
            (v::RM_CONTROL_H_CLIENT, c),
            (v::RM_CONTROL_H_OBJECT, h),
            (v::RM_CONTROL_CMD, cmd),
            (v::RM_CONTROL_PARAMS_SIZE, params.len() as u32),
        ] {
            p[o..o + 4].copy_from_slice(&x.to_le_bytes());
        }
        p.extend_from_slice(params);
        p
    }

    /// B1: the operational-event import of 615 (gpu_op_event_import.c:593-685) through
    /// the queue: the header buffer's `ALLOC_MEMORY` of the first 615 boot
    /// (transport-615-2026-09-24/boot/device-events.txt:517) is answered NV_OK, and the
    /// event buffer, its enable and its bind follow on the registered memory.
    #[test]
    fn alloc_memory_and_the_event_import_through_the_queue() {
        let mut g = Guest615::boot("allocmem");
        let c = goe_import(&mut g);
        // Teardown frees the client: every registration goes.
        let mut free = vec![0u8; v::FREE_SIZE];
        free[v::FREE_H_ROOT..][..4].copy_from_slice(&c.to_le_bytes());
        free[v::FREE_H_OBJECT..][..4].copy_from_slice(&c.to_le_bytes());
        let (notes, _) = g.rpc(rpc::FN_FREE, &free);
        assert!(notes.iter().any(|n| n.contains("GSP memory object(s) of the client")), "{notes:?}");
        assert!(g.b.gspmem.memories.is_empty() && g.b.gspmem.buffers.is_empty());
        assert!(g.b.unanswered.is_empty(), "{:?}", g.b.unanswered);
    }

    /// The RC self-test (`CARAXES_RC_SELFTEST`): nothing before the 615 import is bound,
    /// then one SIMULATED record per period, in the journal and as one GOE record.
    #[test]
    fn the_rc_selftest_journals_and_writes_one_goe_record() {
        let mut g = Guest615::boot("rcselftest");
        g.b.ctrl.dstate.rc.selftest = Some(crate::rc::SelfTest {
            period: std::time::Duration::from_secs(3600),
            last: None,
            sent: 0,
        });
        g.b.scan_channel_errors(&g.mem, false);
        assert!(g.b.ctrl.dstate.rc.journal.is_empty(), "not before the import is bound");
        goe_import(&mut g);
        let notes = g.b.scan_channel_errors(&g.mem, false);
        g.b.scan_channel_errors(&g.mem, false);
        let j = &g.b.ctrl.dstate.rc.journal;
        assert_eq!(j.len(), 1, "{notes:?}");
        assert!(j[0].chid.is_none() && j[0].text.contains("SIMULATED"), "{:?}", j[0]);
        assert_eq!(g.mem.read_u32(GOE_HEADER + 4), Some(1), "{notes:?}");
    }

    /// The guest physical address of the GOE header [`goe_import`] registers.
    const GOE_HEADER: u64 = 0x88a7_0000;

    /// The operational-event import as the first 615 boot sent it, through the queue
    /// (header 32 bytes at [`GOE_HEADER`], 256 records of 64 bytes, vardata 0x1000); returns
    /// the client.
    pub(crate) fn goe_import(g: &mut Guest615) -> u32 {
        let (c, d, s) = (0xc1e0_0007u32, 0xcaf0_0000u32, 0xcaf0_0001u32);
        let am = |h: u32, len: u64, pfn: u64| {
            let mut p = vec![0u8; crate::gspmem::AM_LAYOUT_610.ptes + 8];
            for (o, v) in [(0, c), (4, d), (8, h), (12, 0x81), (16, 0x4c00_0000), (24, 6)] {
                p[o..o + 4].copy_from_slice(&v.to_le_bytes());
            }
            p[32..40].copy_from_slice(&len.to_le_bytes());
            p[40..44].copy_from_slice(&1u32.to_le_bytes());
            p[48..52].copy_from_slice(&(1u32 << 16).to_le_bytes());
            p[56..64].copy_from_slice(&pfn.to_le_bytes());
            p
        };
        // Header, records and vardata in the captured guest's mapped RAM.
        for (h, len, pfn) in [(0xcaf0_0002u32, 32u64, 0x88a70u64), (0xcaf0_0003, 0x4000, 0x88a71), (0xcaf0_0004, 0x1000, 0x88a75)] {
            let (notes, el) = g.rpc(crate::gspmem::FN_ALLOC_MEMORY, &am(h, len, pfn));
            let (st, reply) = Guest615::reply(&el, crate::gspmem::FN_ALLOC_MEMORY).unwrap();
            assert_eq!(st, 0, "{notes:?}");
            assert_eq!(reply.len(), crate::gspmem::am_layout().ptes);
            assert!(notes.iter().any(|n| n.contains("ALLOC_MEMORY (4)")), "{notes:?}");
        }
        // A page the guest does not have: refused, nothing mapped.
        let (_, el) = g.rpc(crate::gspmem::FN_ALLOC_MEMORY, &am(0xcaf0_0009, 0x1000, 0x7_0000_0000));
        assert_eq!(
            Guest615::reply(&el, crate::gspmem::FN_ALLOC_MEMORY).unwrap().0,
            crate::gspmem::NV_ERR_INVALID_ADDRESS
        );
        // Step 5b: NV_EVENT_BUFFER on the three, allocated by GSP_RM_ALLOC.
        let mut eb = vec![0u8; crate::gspmem::EB_PARAMS_SIZE];
        for (o, x) in [(16, 64u32), (20, 256), (32, 0x1000), (52, s), (60, 0xcaf0_0002), (64, 0xcaf0_0003), (68, 0xcaf0_0004)] {
            eb[o..o + 4].copy_from_slice(&x.to_le_bytes());
        }
        let (notes, el) = g.rpc(rpc::FN_GSP_RM_ALLOC, &alloc_request(c, 0xcaf0_0006, 0x90cd, &eb));
        assert_eq!(Guest615::reply(&el, rpc::FN_GSP_RM_ALLOC).unwrap().0, 0, "{notes:?}");
        // Step 7: ENABLE_EVENTS, a GSP_RM_CONTROL on the buffer.
        let ctl = control_request(c, 0xcaf0_0006, 0x90cd_0101, &[1, 0, 0, 0, 1, 0, 0, 0]);
        let (notes, el) = g.rpc(rpc::FN_GSP_RM_CONTROL, &ctl);
        let (_, reply) = Guest615::reply(&el, rpc::FN_GSP_RM_CONTROL).unwrap();
        let st = u32::from_le_bytes(reply[v::RM_CONTROL_STATUS..][..4].try_into().unwrap());
        assert_eq!(st, 0, "{notes:?}");
        // Step 8: the bind names the buffer; bindId comes back.
        let mut bind = vec![0u8; crate::gspmem::BIND_PARAMS_SIZE];
        bind[..4].copy_from_slice(&0xcaf0_0006u32.to_le_bytes());
        bind[4] = 1;
        let (notes, el) = g.rpc(rpc::FN_GSP_RM_ALLOC, &alloc_request(c, 0xcaf0_0005, 0x90d0, &bind));
        let (st, reply) = Guest615::reply(&el, rpc::FN_GSP_RM_ALLOC).unwrap();
        assert_eq!(st, 0, "{notes:?}");
        assert_ne!(reply[v::RM_ALLOC_PARAMS + crate::gspmem::BIND_BIND_ID], 0);
        assert!(g.b.gspmem.has_goe_bind());
        c
    }

    /// Turning trace descriptions off preserves the wire reply, including fragmented
    /// requests/replies, and retains failed controls and the unanswered summary.
    #[test]
    fn rpc_diagnostics_do_not_change_replies_or_hide_failures() {
        let mut outcomes = Vec::new();
        for diagnostics in [true, false] {
            let mut q = Guest615::boot(if diagnostics {
                "rpcdiag-on"
            } else {
                "rpcdiag-off"
            });
            assert!(
                q.b.ctrl.rpc_diagnostics,
                "standalone default retains diagnostics"
            );
            q.b.set_rpc_diagnostics(diagnostics);
            let (notes, success) = q.rpc(
                crate::gsprpc::FN_DUMP_PROTOBUF_COMPONENT,
                &[0u8; crate::gsprpc::DUMP_FIXED],
            );
            assert_eq!(notes.iter().any(|n| n.starts_with("rx seq ")), diagnostics);
            assert_eq!(notes.iter().any(|n| n.starts_with("tx seq ")), diagnostics);
            assert_eq!(
                Guest615::reply(&success, crate::gsprpc::FN_DUMP_PROTOBUF_COMPONENT)
                    .unwrap()
                    .0,
                rpc::NV_OK
            );

            let params = vec![0x5a; 70_000];
            let request = control_request(
                crate::ctrl::INTERNAL_CLIENT,
                crate::ctrl::INTERNAL_SUBDEVICE,
                0xdead_0001,
                &params,
            );
            let cap = crate::ver::element_layout().max_rpc_size() - v::RPC_HEADER_SIZE;
            let (_, first) = q.rpc(rpc::FN_GSP_RM_CONTROL, &request[..cap]);
            assert!(first.is_empty(), "wait for the request's continuation");
            let (notes, failure) = q.rpc(rpc::FN_CONTINUATION_RECORD, &request[cap..]);
            assert_eq!(failure.len(), 2, "large reply still publishes a continuation");
            assert!(
                notes
                    .iter()
                    .any(|n| n.starts_with("ctrl 0xdead0001:") && n.contains("unanswered")),
                "{notes:?}"
            );
            assert!(!q.b.unanswered.is_empty());
            outcomes.push((success, failure, q.b.unanswered.clone()));
            q.b.reset();
            assert_eq!(
                q.b.ctrl.rpc_diagnostics, diagnostics,
                "reset preserves the sink choice"
            );
        }
        assert_eq!(
            outcomes[0], outcomes[1],
            "identical reply headers, sequences and payloads"
        );
    }

    /// The conditional RPCs through the queue (gsprpc.rs): each gets the answer of
    /// rpc-functions.md §4.2, none lands in `unanswered`, the asynchronous ECC ack gets
    /// no reply.
    #[test]
    fn conditional_rpcs_through_the_queue() {
        use crate::gsprpc as g;
        let mut q = Guest615::boot("condrpc");
        // DUMP_PROTOBUF_COMPONENT: an empty blob.
        let mut dump = vec![0u8; g::DUMP_FIXED];
        dump[g::DUMP_BUFFER_SIZE..][..4].copy_from_slice(&0xFFD0u32.to_le_bytes());
        let (_, el) = q.rpc(g::FN_DUMP_PROTOBUF_COMPONENT, &dump);
        let (st, reply) = Guest615::reply(&el, g::FN_DUMP_PROTOBUF_COMPONENT).unwrap();
        assert_eq!((st, &reply[g::DUMP_BUFFER_SIZE..g::DUMP_BUFFER_SIZE + 4]), (0, &[0u8; 4][..]));
        // ECC_NOTIFIER_WRITE_ACK: consumed, nothing sent back.
        let (notes, el) = q.rpc(g::FN_ECC_NOTIFIER_WRITE_ACK, &[]);
        assert!(el.is_empty() && notes.iter().any(|n| n.contains("no reply")), "{notes:?}");
        // GPU_EXEC_REG_OPS: BOOT_0 from the chip's identity, the rest NOACCESS.
        let mut ops = vec![0u8; g::REGOPS_OPERATIONS + 2 * g::REGOP_SIZE];
        ops[g::REGOPS_COUNT..][..4].copy_from_slice(&2u32.to_le_bytes());
        ops[g::REGOPS_OPERATIONS + g::REGOP_SIZE + g::REGOP_OFFSET..][..4]
            .copy_from_slice(&0x0010_0000u32.to_le_bytes());
        let (_, el) = q.rpc(g::FN_GPU_EXEC_REG_OPS, &ops);
        let (st, reply) = Guest615::reply(&el, g::FN_GPU_EXEC_REG_OPS).unwrap();
        assert_eq!(st, 0);
        let lo = u32::from_le_bytes(reply[g::REGOPS_OPERATIONS + g::REGOP_VALUE_LO..][..4].try_into().unwrap());
        assert_eq!(lo, q.b.chip.data().identity.boot_0);
        assert_eq!(reply[g::REGOPS_OPERATIONS + g::REGOP_SIZE + g::REGOP_STATUS], g::REG_OP_STATUS_NOACCESS);
        // IDLE_CHANNELS of a channel the device does not know.
        let mut idle = vec![0u8; g::IDLE_LIST + g::IDLE_ENTRY];
        idle[g::IDLE_NCHANNELS..][..4].copy_from_slice(&1u32.to_le_bytes());
        let (_, el) = q.rpc(g::FN_IDLE_CHANNELS, &idle);
        assert_eq!(Guest615::reply(&el, g::FN_IDLE_CHANNELS).unwrap().0, crate::gspmem::NV_ERR_INVALID_OBJECT_HANDLE);
        // MAP_MEMORY_DMA: refused, named.
        let (notes, el) = q.rpc(g::FN_MAP_MEMORY_DMA, &[0u8; 56]);
        assert_eq!(Guest615::reply(&el, g::FN_MAP_MEMORY_DMA).unwrap().0, crate::gspmem::NV_ERR_NOT_SUPPORTED);
        assert!(notes.iter().any(|n| n.contains("RMSplitVasMgmtServerClientRm")), "{notes:?}");
        // UNLOADING_GUEST_DRIVER: NV_OK and the processor-suspended bit.
        let (_, el) = q.rpc(g::FN_UNLOADING_GUEST_DRIVER, &[0u8; 8]);
        assert_eq!(Guest615::reply(&el, g::FN_UNLOADING_GUEST_DRIVER).unwrap().0, 0);
        assert_eq!(q.b.fw.read32(GSP_MAILBOX0).unwrap() & GSP_PROCESSOR_SUSPENDED, GSP_PROCESSOR_SUSPENDED);
        assert!(q.b.unanswered.is_empty(), "{:?}", q.b.unanswered);
    }

    /// Events from a host-mirrored channel's error notifier (events.rs): the host RM's
    /// write into the guest's own notifier page becomes OS_ERROR_LOG then the 64-byte
    /// 615 RC_TRIGGERED for that guest chid, once, with SWGEN0 up until the kernel
    /// clears it.
    #[test]
    fn a_mirrored_channel_error_reaches_the_guest_once() {
        use nvrm_sys::RmAbi;
        type Abi = nvrm_sys::V610;
        let mut g = Guest615::boot("rcevent");
        let (c, notifier) = (0xc1d0_0001u32, 0x88a7_8000u64);
        let mut p = vec![0u8; <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_SIZE as usize];
        let put = |b: &mut [u8], o: usize, x: &[u8]| b[o..o + x.len()].copy_from_slice(x);
        let flags = (1u32 << 21) | (5 << 8);
        put(&mut p, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_flags, &flags.to_le_bytes());
        put(&mut p, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_gpFifoEntries, &32u32.to_le_bytes());
        put(&mut p, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_engineType, &1u32.to_le_bytes());
        let userd = <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_userdMem;
        put(&mut p, userd + v::MEM_DESC_BASE, &0x20_0000u64.to_le_bytes());
        put(&mut p, userd + v::MEM_DESC_ADDRESS_SPACE, &v::ADDR_FBMEM.to_le_bytes());
        let err = <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_errorNotifierMem;
        put(&mut p, err + v::MEM_DESC_BASE, &notifier.to_le_bytes());
        put(&mut p, err + v::MEM_DESC_ADDRESS_SPACE, &v::ADDR_SYSMEM.to_le_bytes());
        let (notes, el) = g.rpc(rpc::FN_GSP_RM_ALLOC, &alloc_request(c, 0xcaf1_0000, 0xc46f, &p));
        assert_eq!(Guest615::reply(&el, rpc::FN_GSP_RM_ALLOC).unwrap().0, 0, "{notes:?}");
        g.b.ctrl.channels.channel_mut(5).unwrap().mirrored = true;
        // First look: the notifier is the baseline; nothing to report.
        assert!(g.b.scan_channel_errors(&g.mem, true).is_empty());
        g.b.rc_scan.1 = None;
        // The host RM's RC write: info32 31 (MMU fault), status 0xFFFF.
        let mut n = [0u8; 16];
        n[8] = 31;
        n[14] = 0xFF;
        n[15] = 0xFF;
        assert!(g.mem.write(notifier, &n));
        let notes = g.b.scan_channel_errors(&g.mem, true);
        assert!(notes.iter().any(|s| s.contains("chid 5: error notifier written (exceptType 31")), "{notes:?}");
        assert_eq!(g.b.read32(GSP_IRQSTAT).unwrap() & GSP_SWGEN0, GSP_SWGEN0);
        let el = g.drain();
        let oel = Guest615::reply(&el, crate::events::EV_OS_ERROR_LOG).unwrap().1;
        assert_eq!(u32::from_le_bytes(oel[..4].try_into().unwrap()), 31);
        let rc = Guest615::reply(&el, crate::events::EV_RC_TRIGGERED).unwrap().1;
        assert_eq!(rc.len(), 64);
        assert_eq!(
            (u32::from_le_bytes(rc[0..4].try_into().unwrap()), u32::from_le_bytes(rc[4..8].try_into().unwrap())),
            (1, 5)
        );
        // The kernel clears SWGEN0; the guest kernel's own notifier write after the RC
        // raises nothing more.
        g.b.write32(GSP_IRQSCLR, GSP_SWGEN0, &g.mem);
        assert_eq!(g.b.read32(GSP_IRQSTAT).unwrap() & GSP_SWGEN0, 0);
        n[0] = 1;
        assert!(g.mem.write(notifier, &n));
        g.b.rc_scan.1 = None;
        assert!(g.b.scan_channel_errors(&g.mem, true).is_empty());
    }

    /// The guest's STOP_CHANNEL, then the kernel's own PREEMPTIVE_REMOVAL in the channel's
    /// error notifier (kchannelNotifyRc): no OS_ERROR_LOG, no RC_TRIGGERED (the guest Xid 45
    /// at every CUDA process exit of 2026-09-27/28). A later error of another kind still
    /// reaches the guest.
    #[test]
    fn the_notice_after_the_guests_stop_channel_is_no_rc() {
        use nvrm_sys::RmAbi;
        type Abi = nvrm_sys::V610;
        let mut g = Guest615::boot("stopnotice");
        let (c, notifier) = (0xc1d0_0001u32, 0x88a7_8000u64);
        let mut p = vec![0u8; <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_SIZE as usize];
        let put = |b: &mut [u8], o: usize, x: &[u8]| b[o..o + x.len()].copy_from_slice(x);
        let flags = (1u32 << 21) | (5 << 8);
        put(&mut p, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_flags, &flags.to_le_bytes());
        put(&mut p, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_gpFifoEntries, &32u32.to_le_bytes());
        put(&mut p, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_engineType, &1u32.to_le_bytes());
        let userd = <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_userdMem;
        put(&mut p, userd + v::MEM_DESC_BASE, &0x20_0000u64.to_le_bytes());
        put(&mut p, userd + v::MEM_DESC_ADDRESS_SPACE, &v::ADDR_FBMEM.to_le_bytes());
        let err = <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_errorNotifierMem;
        put(&mut p, err + v::MEM_DESC_BASE, &notifier.to_le_bytes());
        put(&mut p, err + v::MEM_DESC_ADDRESS_SPACE, &v::ADDR_SYSMEM.to_le_bytes());
        let (notes, el) = g.rpc(rpc::FN_GSP_RM_ALLOC, &alloc_request(c, 0xcaf1_0000, 0xc46f, &p));
        assert_eq!(Guest615::reply(&el, rpc::FN_GSP_RM_ALLOC).unwrap().0, 0, "{notes:?}");
        g.b.ctrl.channels.channel_mut(5).unwrap().mirrored = true;
        assert!(g.b.scan_channel_errors(&g.mem, true).is_empty());
        g.rpc(rpc::FN_GSP_RM_CONTROL, &control_request(c, 0xcaf1_0000, v::CMD_CHANNEL_STOP, &[0u8; 1]));
        assert!(g.b.ctrl.channels.channel_mut(5).unwrap().stopped);
        g.drain();
        // The kernel's stop notice: info32 45, status 0xFFFF.
        let mut n = [0u8; 16];
        n[8] = 45;
        n[14] = 0xFF;
        n[15] = 0xFF;
        assert!(g.mem.write(notifier, &n));
        g.b.rc_scan.1 = None;
        let notes = g.b.scan_channel_errors(&g.mem, true);
        assert!(notes.iter().any(|s| s.contains("chid 5: PREEMPTIVE_REMOVAL after the guest's STOP_CHANNEL")), "{notes:?}");
        assert!(!notes.iter().any(|s| s.contains("error notifier written")), "{notes:?}");
        let el = g.drain();
        assert!(Guest615::reply(&el, crate::events::EV_OS_ERROR_LOG).is_none());
        assert!(Guest615::reply(&el, crate::events::EV_RC_TRIGGERED).is_none());
        // A later MMU fault on the same channel is an RC as before.
        n[8] = 31;
        assert!(g.mem.write(notifier, &n));
        g.b.rc_scan.1 = None;
        let notes = g.b.scan_channel_errors(&g.mem, true);
        assert!(notes.iter().any(|s| s.contains("chid 5: error notifier written (exceptType 31")), "{notes:?}");
    }

    /// The RC reflection of the D models (rc.rs): a non-replayable fault UVM reports on a
    /// guest channel, then an RC watchdog timeout with that channel's USERD behind, each
    /// reach the guest as OS_ERROR_LOG and RC_TRIGGERED for that chid on the next scan;
    /// a fault on an instance block no channel has is refused and raises nothing.
    #[test]
    fn the_d_models_rc_reaches_the_guest() {
        use nvrm_sys::RmAbi;
        type Abi = nvrm_sys::V610;
        let mut g = Guest615::boot("dmodelrc");
        goe_import(&mut g);
        // recordPut of the GOE header: one record per RC the device raised.
        let goe_records = |g: &Guest615| g.mem.read_u32(GOE_HEADER + 4).unwrap();
        let (c, inst) = (0xc1d0_0002u32, 0x0123_4000u64);
        let mut p = vec![0u8; <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_SIZE as usize];
        let put = |b: &mut [u8], o: usize, x: &[u8]| b[o..o + x.len()].copy_from_slice(x);
        put(&mut p, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_flags, &((1u32 << 21) | (6 << 8)).to_le_bytes());
        put(&mut p, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_engineType, &1u32.to_le_bytes());
        let userd = <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_userdMem;
        put(&mut p, userd + v::MEM_DESC_BASE, &0x30_0000u64.to_le_bytes());
        put(&mut p, userd + v::MEM_DESC_ADDRESS_SPACE, &v::ADDR_FBMEM.to_le_bytes());
        let im = <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_instanceMem;
        put(&mut p, im + v::MEM_DESC_BASE, &inst.to_le_bytes());
        put(&mut p, im + v::MEM_DESC_ADDRESS_SPACE, &v::ADDR_FBMEM.to_le_bytes());
        let (notes, el) = g.rpc(rpc::FN_GSP_RM_ALLOC, &alloc_request(c, 0xcaf2_0000, 0xc46f, &p));
        assert_eq!(Guest615::reply(&el, rpc::FN_GSP_RM_ALLOC).unwrap().0, 0, "{notes:?}");
        let nr = crate::ver::Abi::active()
            .d_rules
            .iter()
            .find(|r| r.name == "NV2080_CTRL_CMD_GPU_REPORT_NON_REPLAYABLE_FAULT")
            .unwrap()
            .id;
        // The control's own status (rpc_gsp_rm_control `status`).
        let st = |el: &[_]| {
            let r = Guest615::reply(el, rpc::FN_GSP_RM_CONTROL).unwrap().1;
            u32::from_le_bytes(r[v::RM_CONTROL_STATUS..v::RM_CONTROL_STATUS + 4].try_into().unwrap())
        };
        let packet = |inst: u64| {
            let mut b = vec![0u8; 32];
            b[0..4].copy_from_slice(&(inst as u32 & 0xFFFF_F000).to_le_bytes());
            b[4..8].copy_from_slice(&((inst >> 32) as u32).to_le_bytes());
            b
        };
        // An instance block of no channel: refused, nothing raised.
        let (_, el) = g.rpc(rpc::FN_GSP_RM_CONTROL, &control_request(c, 0xcaf2_0001, nr, &packet(0x0999_0000)));
        assert_ne!(st(&el), 0);
        assert!(g.b.scan_channel_errors(&g.mem, false).is_empty());
        // The channel's own instance block: NV_OK, then the RC on the next scan.
        // (The RPC's own BAR0 writes run the scan: the RC may already be out.)
        let (mut notes, el) = g.rpc(rpc::FN_GSP_RM_CONTROL, &control_request(c, 0xcaf2_0001, nr, &packet(inst)));
        assert_eq!(st(&el), 0);
        notes.extend(g.b.scan_channel_errors(&g.mem, false));
        assert!(g.b.ctrl.dstate.rc.pending.is_empty(), "{notes:?}");
        assert_eq!(g.b.ctrl.dstate.rc.journal.last().map(|r| (r.chid, r.xid)), Some((Some(6), 31)));
        assert_eq!((g.b.ctrl.dstate.rc.journal.len(), goe_records(&g)), (1, 1), "{notes:?}");
        let el: Vec<_> = el.into_iter().chain(g.drain()).collect();
        let rc = Guest615::reply(&el, crate::events::EV_RC_TRIGGERED).unwrap().1;
        assert_eq!(u32::from_le_bytes(rc[4..8].try_into().unwrap()), 6);
        assert_eq!(u32::from_le_bytes(rc[16..20].try_into().unwrap()), 31);
        // The watchdog: the channel's USERD stands at GPGet 1 of GPPut 3.
        g.b.write32(GSP_IRQSCLR, GSP_SWGEN0, &g.mem);
        {
            let mut gm = crate::channel::GpuMem { fb: &mut g.b.fb, sys: &g.mem };
            assert!(gm.write(crate::fb::Target::Fb(0x30_0088), &1u32.to_le_bytes()));
            assert!(gm.write(crate::fb::Target::Fb(0x30_008C), &3u32.to_le_bytes()));
        }
        let wd = crate::ver::Abi::active()
            .d_rules
            .iter()
            .find(|r| r.name == "NV2080_CTRL_CMD_INTERNAL_RC_WATCHDOG_TIMEOUT")
            .unwrap()
            .id;
        let (mut notes, el) = g.rpc(rpc::FN_GSP_RM_CONTROL, &control_request(c, 0xcaf2_0001, wd, &[]));
        assert_eq!(st(&el), 0);
        notes.extend(g.b.scan_channel_errors(&g.mem, false));
        assert!(g.b.ctrl.dstate.rc.pending.is_empty(), "{notes:?}");
        let last = g.b.ctrl.dstate.rc.journal.last().unwrap();
        assert_eq!((last.chid, last.xid), (Some(6), 45));
        assert!(last.text.contains("GPGet 1 of GPPut 3"), "{}", last.text);
        let el: Vec<_> = el.into_iter().chain(g.drain()).collect();
        let rc = Guest615::reply(&el, crate::events::EV_RC_TRIGGERED).unwrap().1;
        assert_eq!(u32::from_le_bytes(rc[16..20].try_into().unwrap()), 45);
        assert_eq!((g.b.ctrl.dstate.rc.journal.len(), goe_records(&g)), (2, 2), "{notes:?}");
        // The guest's own Xid (LOG_OOB_XID) lands in the same journal, as no RC of the
        // device (no GOE record); RC_GET_ERROR_COUNT (the C row) counts all three.
        let abi = crate::ver::Abi::active();
        let oob = abi.d_rules.iter().find(|r| r.name == "NV2080_CTRL_CMD_INTERNAL_LOG_OOB_XID").unwrap();
        let layout = abi.layout("NV2080_CTRL_INTERNAL_LOG_OOB_XID_PARAMS").unwrap();
        let mut x = vec![0u8; layout.size];
        x[layout.resolve("xid").unwrap().0..][..4].copy_from_slice(&13u32.to_le_bytes());
        let (_, el) = g.rpc(rpc::FN_GSP_RM_CONTROL, &control_request(c, 0xcaf2_0001, oob.id, &x));
        assert_eq!(st(&el), 0);
        let (notes, el) = g.rpc(rpc::FN_GSP_RM_CONTROL, &control_request(c, 0xcaf2_0001, 0x2080_2205, &[0; 4]));
        assert_eq!(st(&el), 0);
        let r = Guest615::reply(&el, rpc::FN_GSP_RM_CONTROL).unwrap().1;
        let count = u32::from_le_bytes(r[v::RM_CONTROL_PARAMS..][..4].try_into().unwrap());
        assert_eq!((count, goe_records(&g)), (3, 2), "{notes:?}");
    }

    /// A driver's unload stops the GSP's processor in answer to a message. The driver then polls
    /// MAILBOX0 for it, on the GSP page without a trap (nova-core gives up after 5 s).
    #[test]
    fn an_unload_reaches_the_gsp_page() {
        use crate::gsppage::{GspPage, Touched};
        let mut g = Guest615::boot("gsp-page-unload");
        let identity = crate::fixture::rtx2070().chip.data().identity;
        let intr = crate::intr_page::IntrPage::create(
            16 << 20,
            0xb8_1000,
            identity,
            crate::intr::IntrShared::new(),
            crate::intr_page::Config::default(),
        )
        .unwrap();
        let page = GspPage::create(&intr, g.b.gsp_page_base().unwrap()).unwrap();
        g.b.set_gsp_page(page.clone());
        page.refresh(Touched::All, 0, |reg| g.b.gsp_register(reg).unwrap_or(0));
        assert_eq!(page.get(GSP_MAILBOX0) & GSP_PROCESSOR_SUSPENDED, 0);
        g.rpc(crate::gsprpc::FN_UNLOADING_GUEST_DRIVER, &[0u8; 8]);
        // What Bar0 does after the store that rang.
        g.b.publish_gsp();
        assert_ne!(page.get(GSP_MAILBOX0) & GSP_PROCESSOR_SUSPENDED, 0);
        let base = page.area().0;
        for reg in (base..base + 0x1000).step_by(4).filter(|r| !(0xC00..0xD00).contains(&(r & 0xFFF))) {
            assert_eq!(page.get(reg), g.b.gsp_register(reg).unwrap_or(0), "{reg:#x}");
        }
    }

    /// B3, B7 and B5 against the captured 615 guest: the opt-in and the registry of the
    /// captured GSP_INIT, a refusal for a client without the RPC opt-in, then a PM
    /// suspend (GSP_SUSPEND with PM_TRANSITION, Booter Unload) and the resume (Booter
    /// Load with IN_PM_TRANSITION in RMARGS): no relink, GSP_RESUME_DONE as a GMCAPI
    /// request, the suspended bit cleared.
    #[test]
    fn opt_in_registry_suspend_and_resume() {
        use crate::gspboot::{Unstable, SUSPEND_PM_TRANSITION};
        let mut g = Guest615::boot("resume");
        assert_eq!(g.b.unstable, Some(Unstable { rpc: true, events: true }));
        assert!(g.b.registry.log_on_rc, "RmLogonRC = 1 in the captured registry");
        // GSP_SUSPEND with PM_TRANSITION (kernel_gsp.c:5866-5892).
        let hdr = crate::gmcapi::Header {
            command: crate::gmcapi::CMD_GSP_SUSPEND,
            size: 8,
            sequence: 9,
            request_or_status: 0,
        };
        let mut body = hdr.encode().to_vec();
        body.extend_from_slice(&SUSPEND_PM_TRANSITION.to_le_bytes());
        let (notes, el) = g.send(crate::msgq::v2::NVDM_TYPE_GMCAPI, &body);
        assert!(el.is_empty(), "fire and forget");
        assert!(notes.iter().any(|n| n.contains("GSP_SUSPEND flags 0x1 PM_TRANSITION")), "{notes:?}");
        assert_ne!(g.b.fw.read32(GSP_MAILBOX0).unwrap() & GSP_PROCESSOR_SUSPENDED, 0);
        // Booter Unload (SEC2 run with argument 0), then the resume's Booter Load.
        let sec2 = 0x0084_0000u64;
        g.b.write32(sec2 + falcon::MAILBOX0, 0, &g.mem);
        g.b.write32(sec2 + falcon::MAILBOX1, 0, &g.mem);
        let notes = g.b.write32(sec2 + falcon::CPUCTL, 2, &g.mem).unwrap();
        assert!(notes.iter().any(|n| n.contains("booter unload done")), "{notes:?}");
        let rmargs = 0x0769_e000 + crate::msgq::v2::ARGS_FLAGS;
        let f = g.mem.read_u64(rmargs).unwrap();
        assert!(g.mem.write(rmargs, &(f | crate::gspboot::ARGS_FLAG_IN_PM_TRANSITION).to_le_bytes()));
        let head_before = g.b.read32(0x0011_0C80).unwrap();
        let notes = booter_load(&mut g.b, &g.mem);
        assert!(notes.iter().any(|n| n.starts_with("resume: booter load")), "{notes:?}");
        assert!(!notes.iter().any(|n| n.starts_with("queues linked")), "{notes:?}");
        assert_eq!(g.b.fw.read32(GSP_MAILBOX0).unwrap() & GSP_PROCESSOR_SUSPENDED, 0);
        let el = g.drain();
        assert_eq!(el.len(), 1, "GSP_RESUME_DONE");
        let rd = crate::gmcapi::Header::parse(&el[0].1).unwrap();
        assert_eq!((el[0].0, rd.command, rd.sequence, rd.size), (crate::msgq::v2::NVDM_TYPE_GMCAPI, 0x0001_0005, 0, 8));
        assert_eq!(g.b.read32(0x0011_0C80).unwrap(), head_before + 1, "the pointers continued");
        // The link survives: an RPC after the resume is answered.
        let (_, el) = g.rpc(crate::gsprpc::FN_DUMP_PROTOBUF_COMPONENT, &[0u8; 16]);
        assert_eq!(Guest615::reply(&el, crate::gsprpc::FN_DUMP_PROTOBUF_COMPONENT).unwrap().0, 0);
        // B7: a client without the RPC opt-in gets its RPCs refused.
        g.b.unstable = Some(Unstable { rpc: false, events: false });
        let (_, el) = g.rpc(crate::gsprpc::FN_DUMP_PROTOBUF_COMPONENT, &[0u8; 16]);
        assert_eq!(
            Guest615::reply(&el, crate::gsprpc::FN_DUMP_PROTOBUF_COMPONENT).unwrap().0,
            rpc::NV_ERR_NOT_SUPPORTED
        );
    }

    /// Fail closed: a device pinned to 610 (`CARAXES_GUEST_ABI=610`) facing the captured
    /// 615 guest does not link anything at Booter-Load, names the mismatch, and keeps the
    /// QUEUE_* registers the falcon's.
    #[test]
    fn a_610_device_names_a_615_guest() {
        let _g = crate::ver::TestGuest::pin(Some(crate::ver::GuestAbi::V610));
        let (mem, path) = guest_615("mismatch");
        let f = crate::fixture::rtx2070();
        let mut b = BootModel::new(f.chip, crate::fb::FbLayout::plain(4 << 30), f.identity(4 << 30));
        assert!(!b.guest_chooses());
        let notes = booter_load(&mut b, &mem);
        assert_eq!(crate::ver::guest(), crate::ver::GuestAbi::V610, "the pin holds");
        assert!(notes.iter().any(|n| n.contains("guest ABI: ERROR") && n.contains("615 magic")), "{notes:?}");
        assert!(!notes.iter().any(|n| n.contains("queues linked")), "{notes:?}");
        assert_eq!(b.read32(0x0011_0C80), Some(0));
        let _ = std::fs::remove_file(&path);
    }

    /// A BootModel on a reserved layout with the BAR2 memfd (`defer`: flush reads defer
    /// their sync): BAR2 page 2 maps the data page `x`, the trapped page 0x1f the flush
    /// page. Returns the model, `x` and the guest's view of the memfd.
    /// The PRAMIN window reaches any FB page the guest names: not the device's private pages
    /// (devce.rs `PRIVATE_AT`), whose writes are dropped and reads come back zero.
    #[test]
    fn the_pramin_window_refuses_the_private_pages() {
        const MIB: u64 = 1 << 20;
        let (base, end) = (0x400_0000u64, 0x800_0000u64);
        let layout = crate::fb::FbLayout::reserved(32 * MIB, 256 * MIB, base, end).unwrap();
        let f = crate::fixture::rtx2070();
        let mut b = BootModel::new(f.chip, layout, f.identity(256 * MIB));
        let private = end - crate::devce::PRIVATE_AT;
        b.fb.set_private(vec![(private, end)]);
        b.fb.write_u64(private, 0x1234_5678);
        let mem = GuestMemory::new();
        let (window, pramin) = (b.regs.bar0_window, b.regs.pramin);
        b.write32(window, (private >> 16) as u32, &mem);
        let at = pramin + (private & 0xFFFF);
        let notes = b.write32(at, 0xDEAD, &mem).unwrap();
        assert!(notes.iter().any(|n| n.contains("REFUSED")), "{notes:?}");
        assert_eq!(b.fb.read_u64(private), Some(0x1234_5678));
        assert_eq!(b.read32(at), Some(0));
        assert_eq!(b.fb.private_refused(), 2);
        // Below the private pages the window works as before.
        b.write32(window, ((private - 0x1_0000) >> 16) as u32, &mem);
        b.write32(pramin + (private & 0xFFFF), 0xBEEF, &mem);
        assert_eq!(b.read32(pramin + (private & 0xFFFF)), Some(0xBEEF));
        assert_eq!(b.fb.private_refused(), 2);
    }

    pub(crate) fn memfd_model(defer: bool) -> (BootModel, u64, crate::bar2area::SharedView) {
        memfd_model_with_store(defer, false, None)
    }

    fn memfd_model_with_store(
        defer: bool,
        memory: bool,
        store: Option<Box<dyn crate::fb::FbStore>>,
    ) -> (BootModel, u64, crate::bar2area::SharedView) {
        use crate::bar2area::{Bar2Area, Config};
        const MIB: u64 = 1 << 20;
        let (base, end) = (0x400_0000u64, 0x800_0000u64);
        let layout = crate::fb::FbLayout::reserved(32 * MIB, 256 * MIB, base, end).unwrap();
        let f = crate::fixture::rtx2070();
        let mut b = BootModel::new(f.chip, layout, f.identity(256 * MIB));
        if let Some(store) = store {
            b.fb = b.fb.with_store(store);
        }
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64| ((a >> 12) << 8) | 1;
        let (bar2, _) = layout.bar_roots().unwrap();
        let (pd2, pd1, pd0, pt) = (base + 0x6000, base + 0x7000, base + 0x8000, base + 0x9000);
        let x = base + 0x10_0000;
        b.fb.write_u64(bar2, vid(pd2));
        b.fb.write_u64(pd2, vid(pd1));
        b.fb.write_u64(pd1, vid(pd0));
        b.fb.write_u64(pd0 + 8, vid(pt));
        b.fb.write_u64(pt + 8 * 2, pte(x));
        b.fb.write_u64(pt + 8 * 0x1f, pte(base + 0x2_0000));
        let cfg = Config {
            traps: if memory { Vec::new() } else { vec![0x1f000] },
            defer_flush: defer,
            flush_page_memory: memory,
        };
        let area = Bar2Area::create(0x20000, &cfg).unwrap();
        let guest = area.mem.map_again().unwrap();
        b.fb.set_bar2_area(area).unwrap();
        assert!(b.fb.bar2_sync(Some(bar2), None));
        assert_eq!(b.fb.backing(x), crate::fb::Backing::Bar2Memfd(0x2000));
        (b, x, guest)
    }

    /// A new client finds nothing of the old one in the BAR2 memfd it maps: a reset leaves the
    /// content (the same guest's), the wipe between two clients does not. The mapping of the
    /// old client sees the zeros too, and the next guest's pages are loaded as before.
    #[test]
    fn the_bar2_memfd_is_wiped_between_two_clients() {
        let (mut b, x, guest) = memfd_model(false);
        guest.write(0x2000, &[0x5A; 8]);
        guest.write(0x1_0000, &[0x5A; 8]);
        b.reset();
        let mut got = [0u8; 8];
        guest.read(0x1_0000, &mut got);
        assert_eq!(got, [0x5A; 8]);
        assert_eq!(b.wipe_for_next_client(), Ok(None), "no slot without host execution");
        let mut all = vec![0xFFu8; guest.len() as usize];
        guest.read(0, &mut all);
        assert!(all.iter().all(|b| *b == 0));
        assert_eq!(b.fb.backing(x), crate::fb::Backing::Store);
    }

    /// The reads without the device lock (fastread.rs, execution.md §9.10): a locked read of
    /// the trapped flush page publishes its bytes, the next reads are answered from them and
    /// mark the sync owed; a device write to the page drops the copy. TRIGGER reads busy on
    /// the locked path too while a handed-off hold is not applied.
    #[test]
    fn the_flush_page_and_trigger_are_published_for_reads_without_the_lock() {
        let (mut b, _x, _guest) = memfd_model(true);
        let mem = GuestMemory::new();
        b.settle_deferred_flush(&mem, crate::bar2area::Settle::Clock);
        let flush_fb = 0x400_0000u64 + 0x2_0000;
        b.fb.write_u64(flush_fb + 8, 0xfeed);
        let fast = b.fast();
        let mut w = [0u8; 4];
        assert!(!fast.try_read(3, 0x1f008, &mut w), "nothing published yet");
        let mut d = [0u8; 4];
        b.bar_access(&mem, 3, 0x1f008, &mut d, false);
        assert_eq!(u32::from_le_bytes(d), 0xfeed);
        assert!(b.fb.bar2_flush_pending());
        b.settle_deferred_flush(&mem, crate::bar2area::Settle::Clock);
        assert!(!b.fb.bar2_flush_pending());
        assert!(fast.try_read(3, 0x1f008, &mut w), "published");
        assert_eq!(u32::from_le_bytes(w), 0xfeed);
        assert!(b.fb.bar2_flush_pending(), "the read without the lock marked the sync owed");
        b.fb.write_u64(flush_fb + 8, 0xbeef);
        assert!(!fast.try_read(3, 0x1f008, &mut w), "a device write to the page drops the copy");
        b.bar_access(&mem, 3, 0x1f008, &mut d, false);
        assert!(fast.try_read(3, 0x1f008, &mut w));
        assert_eq!(u32::from_le_bytes(w), 0xbeef);
        // TRIGGER: the latched word; busy on both paths while a handed-off hold runs.
        let r = b.regs;
        b.write32(r.mmu_invalidate, 0x8000_0005, &mem).unwrap();
        assert!(fast.try_read(0, r.mmu_invalidate, &mut w));
        assert_eq!(u32::from_le_bytes(w), 5, "no hold: idle");
        let p = std::sync::Arc::new(crate::invgate::Progress::default());
        p.begin(3, 0xA000);
        fast.push_hold(crate::invgate::Hold::new(p.clone(), vec![(0xA000, 3)], std::time::Instant::now()));
        assert_eq!(b.read32(r.mmu_invalidate), Some(0x8000_0005));
        assert!(fast.try_read(0, r.mmu_invalidate, &mut w));
        assert_eq!(u32::from_le_bytes(w), 0x8000_0005);
        p.finish(3);
        assert_eq!(b.read32(r.mmu_invalidate), Some(5));
        assert!(fast.summary().contains("1 held invalidate(s) completed by a read"));
    }

    /// The guest's BAR2 tables name one of the device's private pages as the flush page: the
    /// refused read publishes nothing.
    #[test]
    fn a_private_page_is_not_published_as_the_flush_page() {
        let (mut b, _x, _guest) = memfd_model(true);
        let mem = GuestMemory::new();
        b.settle_deferred_flush(&mem, crate::bar2area::Settle::Clock);
        let flush_fb = 0x400_0000u64 + 0x2_0000;
        b.fb.write_u64(flush_fb + 8, 0xfeed);
        b.fb.set_private(vec![(flush_fb, flush_fb + 0x1000)]);
        let mut d = [0u8; 4];
        for _ in 0..2 {
            let label = b.bar_access(&mem, 3, 0x1f008, &mut d, false);
            assert!(label.contains("REFUSED"), "{label}");
            assert_eq!(d, [0; 4]);
            b.settle_deferred_flush(&mem, crate::bar2area::Settle::Clock);
            assert!(!b.fast().try_read(3, 0x1f008, &mut d));
        }
    }

    fn vram_u64(b: &BootModel, pa: u64) -> u64 {
        let mut w = [0u8; 8];
        b.fb.read_raw(pa, &mut w);
        u64::from_le_bytes(w)
    }

    /// The flush read of BAR2 0x1f000 (docs/caraxes/display-pacing.md): with the deferral
    /// it answers without the sync, the device's reads still see the guest's bytes, and
    /// the next doorbell, MMU invalidate or the flush clock writes them to VRAM first.
    #[test]
    fn a_flush_read_defers_its_sync_to_the_next_hand_over() {
        let mem = GuestMemory::new();
        let (mut b, x, guest) = memfd_model(true);
        let flush = |b: &mut BootModel| {
            let mut d = [0u8; 4];
            b.bar_access(&GuestMemory::new(), 3, 0x1f000, &mut d, false);
        };
        let stats = |b: &BootModel| b.fb.bar2_area().unwrap().stats();
        let syncs0 = stats(&b).syncs;
        // The guest writes x through BAR2 and flushes: nothing synced, the sync is owed.
        guest.store_word(2, 0, 0xABCD);
        flush(&mut b);
        flush(&mut b);
        assert_eq!(stats(&b).syncs, syncs0);
        assert!(b.fb.bar2_flush_pending());
        assert_eq!(vram_u64(&b, x), 0, "VRAM has it only after a hand-over");
        assert_eq!(b.fb.read_u64(x), Some(0xABCD), "device reads see the memfd");
        // A doorbell (the ioeventfd path) settles it before the channels are rung.
        b.doorbell_pending(&mem);
        assert_eq!(vram_u64(&b, x), 0xABCD);
        assert!(!b.fb.bar2_flush_pending());
        assert_eq!(stats(&b).syncs, syncs0 + 1);
        // Without an owed flush a doorbell does not sync.
        b.doorbell_pending(&mem);
        assert_eq!(stats(&b).syncs, syncs0 + 1);
        // The flush clock settles one no hand-over did.
        guest.store_word(2, 1, 0x1234);
        flush(&mut b);
        assert!(b.settle_deferred_flush(&mem, crate::bar2area::Settle::Clock));
        assert_eq!(vram_u64(&b, x + 8), 0x1234);
        assert!(!b.settle_deferred_flush(&mem, crate::bar2area::Settle::Clock));
        // The MMU invalidate starts no engine: it syncs the table pages and leaves the owed
        // flush to the next engine start (bar2-memfd.md §3 rule 3), here the GSP queue head.
        guest.store_word(2, 2, 0x5678);
        flush(&mut b);
        let r = b.regs;
        b.write32(r.mmu_invalidate_pdb, 0, &mem).unwrap();
        b.write32(r.mmu_invalidate_upper_pdb, 0, &mem).unwrap();
        b.write32(r.mmu_invalidate, 0x8000_0005, &mem).unwrap();
        assert_eq!(vram_u64(&b, x + 16), 0);
        assert!(b.fb.bar2_flush_pending());
        let head = b.gsp_queue_registers().unwrap().cmd_head;
        b.write32(head, 0, &mem).unwrap();
        assert_eq!(vram_u64(&b, x + 16), 0x5678);
        let s = stats(&b);
        assert_eq!(
            (s.deferred, s.settled_doorbell, s.settled_clock, s.settled_sync_point),
            (4, 1, 1, 1)
        );
        assert!(b.fb.bar2_area().unwrap().summary().contains("4 deferred"));
    }

    /// The order an invalidate keeps with a flush owed (bar2-memfd.md §3 rules 2 and 3): the
    /// RM rewrites a PTE through a page table it mapped into BAR2 and writes data through
    /// BAR2, flushes, and invalidates. The page table reaches VRAM at the invalidate (the MMU
    /// uses it from there on) and the BAR2 mapping it changes is followed; the data reaches
    /// VRAM only at the next engine start (a doorbell), and the device reads it from the
    /// memfd meanwhile.
    #[test]
    fn an_invalidate_with_a_flush_owed_syncs_the_tables_and_leaves_the_data_to_the_engine_start() {
        let mem = GuestMemory::new();
        let (mut b, x, guest) = memfd_model(true);
        let base = 0x400_0000u64;
        let pt = base + 0x9000;
        let y = base + 0x11_0000;
        let pte = |a: u64| ((a >> 12) << 8) | 1;
        // BAR2 page 3 maps the BAR2 page table itself (the RM's PTE update window).
        b.fb.write_u64(pt + 8 * 3, pte(pt));
        let (bar2, _) = b.layout.bar_roots().unwrap();
        assert!(b.fb.bar2_sync(Some(bar2), None));
        let flush = |b: &mut BootModel| {
            let mut d = [0u8; 4];
            b.bar_access(&GuestMemory::new(), 3, 0x1f000, &mut d, false);
        };
        // Through BAR2: a new PTE (BAR2 page 4 -> y) and data at x; a flush read; the invalidate.
        guest.store_word(3, 4, pte(y));
        guest.store_word(2, 0, 0xDA7A);
        flush(&mut b);
        assert!(b.fb.bar2_flush_pending());
        b.write32(b.regs.mmu_invalidate, 0x8000_0005, &mem).unwrap();
        assert_eq!(vram_u64(&b, pt + 8 * 4), pte(y), "the table is in VRAM for the MMU");
        assert_eq!(b.fb.backing(y), crate::fb::Backing::Bar2Memfd(0x4000), "and followed");
        assert_eq!(vram_u64(&b, x), 0, "the data waits for an engine start");
        assert_eq!(b.fb.read_u64(x), Some(0xDA7A), "the device reads it from the memfd");
        assert!(b.fb.bar2_flush_pending());
        // A channel doorbell settles the owed flush before any channel is rung.
        b.doorbell_pending(&mem);
        assert_eq!(vram_u64(&b, x), 0xDA7A);
        assert!(!b.fb.bar2_flush_pending());
    }

    /// `CARAXES_BAR2_MEMFD_DEFER_FLUSH=0`: every flush read syncs, as before.
    #[test]
    fn without_the_deferral_every_flush_read_syncs() {
        let (mut b, x, guest) = memfd_model(false);
        let syncs0 = b.fb.bar2_area().unwrap().stats().syncs;
        guest.store_word(2, 0, 0xABCD);
        let mut d = [0u8; 4];
        b.bar_access(&GuestMemory::new(), 3, 0x1f000, &mut d, false);
        assert_eq!(vram_u64(&b, x), 0xABCD);
        assert!(!b.fb.bar2_flush_pending());
        assert_eq!(b.fb.bar2_area().unwrap().stats().syncs, syncs0 + 1);
        assert!(b.fb.bar2_area().unwrap().summary().contains("flush reads sync at once"));
    }

    /// The BAR2 memfd's sync points (bar2area.rs `Point`, docs/caraxes/bar2-memfd.md §1):
    /// `NV_UFLUSH_FB_FLUSH` with PENDING syncs (without the deferral) or marks the sync owed
    /// (with it), and completes; a write without PENDING does nothing.
    #[test]
    fn an_fb_flush_is_a_bar2_sync_point() {
        use crate::bar2area::Point;
        let mem = GuestMemory::new();
        let (mut b, x, guest) = memfd_model(false);
        let r = b.regs;
        assert_eq!(r.fb_flush, 0x7_0000, "NV_UFLUSH_FB_FLUSH, gm107/dev_flush.h:30");
        guest.store_word(2, 0, 0xF1);
        b.write32(r.fb_flush, 0, &mem).unwrap();
        assert_eq!(vram_u64(&b, x), 0, "no PENDING, no flush");
        let notes = b.write32(r.fb_flush, 1, &mem).unwrap();
        assert!(notes.iter().any(|n| n.contains("BAR2 memfd synced")), "{notes:?}");
        assert_eq!(vram_u64(&b, x), 0xF1);
        assert_eq!(b.read32(r.fb_flush), Some(0), "PENDING and OUTSTANDING read 0");
        let s = b.fb.bar2_area().unwrap().stats();
        assert_eq!((s.fb_flushes, s.by_point[Point::FbFlush as usize]), (1, 1));
        // With the deferral: owed, settled by the next hand-over (here the clock).
        let (mut b, x, guest) = memfd_model(true);
        guest.store_word(2, 0, 0xF2);
        let notes = b.write32(r.fb_flush, 1, &mem).unwrap();
        assert!(notes.iter().any(|n| n.contains("owed")), "{notes:?}");
        assert!(b.fb.bar2_flush_pending());
        assert_eq!(vram_u64(&b, x), 0);
        assert!(b.settle_deferred_flush(&mem, crate::bar2area::Settle::Clock));
        assert_eq!(vram_u64(&b, x), 0xF2);
        assert!(b.fb.bar2_area().unwrap().summary().contains("1 NV_UFLUSH_FB_FLUSH write(s)"));
    }

    /// The GSP command-queue head (where the CPU's runlist submits arrive as RPCs on a GSP
    /// system) and the BAR2 bind are full sync points, each counted; the MMU invalidate syncs
    /// the table pages only, with or without a flush owed.
    #[test]
    fn the_invalidate_the_gsp_queue_head_and_the_bar2_bind_sync() {
        use crate::bar2area::Point;
        let mem = GuestMemory::new();
        let (mut b, x, guest) = memfd_model(true);
        let r = b.regs;
        let point = |b: &BootModel, p: Point| b.fb.bar2_area().unwrap().stats().by_point[p as usize];
        // With no flush owed the invalidate syncs table pages only: x (data) waits.
        guest.store_word(2, 0, 0x11);
        b.write32(r.mmu_invalidate, 0x8000_0005, &mem).unwrap();
        assert_eq!(vram_u64(&b, x), 0);
        assert_eq!(point(&b, Point::MmuInvalidate), 0);
        assert_eq!(b.fb.bar2_area().unwrap().stats().table_syncs, 1);
        // A flush read (the trapped page) owes a sync: the invalidate still syncs the table
        // pages only and leaves it owed, as it starts no engine (rule 3).
        let mut d = [0u8; 4];
        b.bar_access(&mem, 3, 0x1f000, &mut d, false);
        assert!(b.fb.bar2_flush_pending());
        b.write32(r.mmu_invalidate, 0x8000_0005, &mem).unwrap();
        assert_eq!(vram_u64(&b, x), 0);
        assert_eq!(point(&b, Point::MmuInvalidate), 0);
        let s = b.fb.bar2_area().unwrap().stats();
        assert_eq!((s.table_syncs, s.table_syncs_owed), (2, 1));
        assert!(b.fb.bar2_flush_pending());
        // The GSP queue head, an engine start, settles it with a full sync.
        guest.store_word(2, 0, 0x22);
        let head = b.gsp_queue_registers().unwrap().cmd_head;
        assert_eq!(head, 0x11_0c00, "NV_PGSP_QUEUE_HEAD(0), tu102/dev_gsp.h:38");
        b.write32(head, 0, &mem).unwrap();
        assert_eq!(vram_u64(&b, x), 0x22);
        assert!(!b.fb.bar2_flush_pending());
        assert_eq!(point(&b, Point::GspQueueHead), 1);
        // Once the guest's flush is seen, a message soon after a full sync needs none, unless a
        // flush says there is something.
        for _ in 1..crate::bar2area::FLUSH_READS {
            b.bar_access(&mem, 3, 0x1f000, &mut d, false);
        }
        b.write32(head, 0, &mem).unwrap();
        guest.store_word(2, 0, 0x23);
        b.write32(head, 0, &mem).unwrap();
        assert_eq!((vram_u64(&b, x), point(&b, Point::GspQueueHead)), (0x22, 2));
        assert_eq!(b.fb.bar2_area().unwrap().stats().messages_spared, 1);
        b.bar_access(&mem, 3, 0x1f000, &mut d, false);
        b.write32(head, 0, &mem).unwrap();
        assert_eq!((vram_u64(&b, x), point(&b, Point::GspQueueHead)), (0x23, 3));
        guest.store_word(2, 0, 0x24);
        std::thread::sleep(crate::bar2area::DOORBELL_RECHECK);
        b.write32(head, 0, &mem).unwrap();
        assert_eq!((vram_u64(&b, x), point(&b, Point::GspQueueHead)), (0x24, 4));
        guest.store_word(2, 0, 0x33);
        let v = b.bar2_block;
        b.write32(r.bar2_block, v, &mem).unwrap();
        assert_eq!(vram_u64(&b, x), 0x33);
        assert_eq!(point(&b, Point::Bar2Bind), 1);
    }

    /// The doorbell rule's world (docs/caraxes/bar2-memfd.md §3, rule 4): `memfd_model`
    /// (BAR2 page 2 -> FB `x`) plus BAR2 page 3 -> `z` and, with `pt_in_bar2`, BAR2 page 4
    /// -> the channel VAS's page table `pt`; a VAS rooted at `root` mapping VA 0x1000_0000
    /// -> `y` (never behind BAR2) and, with `maps_x`, VA 0x1000_1000 -> `x`; channel 5 in
    /// it with USERD at `userd` and its instance block at `inst`. `walk`: the device holds
    /// a cached walk of the root (a shadow would).
    struct DoorbellWorld {
        b: BootModel,
        guest: crate::bar2area::SharedView,
        mem: GuestMemory,
        root: u64,
        x: u64,
        z: u64,
        pt: u64,
    }

    const DB_BASE: u64 = 0x400_0000;

    /// The late-work line of the ring open on this thread, alone (latework.rs).
    fn late_line() -> String {
        let mut s = crate::latework::Stats::default();
        s.end(false, std::time::Duration::ZERO);
        s.line(&crate::latework::Beside { early: 0, gp_put_held: 0, unnamed: &Default::default() })
    }

    fn doorbell_world(maps_x: bool, pt_in_bar2: bool, userd: u64, inst: u64, walk: bool) -> DoorbellWorld {
        doorbell_world_of(false, maps_x, pt_in_bar2, userd, inst, walk)
    }

    /// `memory`: the flush page is memory.
    fn doorbell_world_of(memory: bool, maps_x: bool, pt_in_bar2: bool, userd: u64, inst: u64, walk: bool) -> DoorbellWorld {
        use nvrm_sys::RmAbi;
        type Abi = nvrm_sys::V610;
        let mem = GuestMemory::new();
        let (mut b, x, guest) = memfd_model_with_store(true, memory, None);
        // Settle the flush the model's set-up left standing, so only the rule acts below.
        b.settle_deferred_flush(&mem, crate::bar2area::Settle::Clock);
        let base = DB_BASE;
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64| ((a >> 12) << 8) | 1;
        let (z, y) = (base + 0x11_0000, base + 0x40_0000);
        let (root, pd2, pd1, pd0, pt) = (
            base + 0x30_0000,
            base + 0x30_1000,
            base + 0x30_2000,
            base + 0x30_3000,
            base + 0x30_4000,
        );
        b.fb.write_u64(root, vid(pd2));
        b.fb.write_u64(pd2, vid(pd1));
        b.fb.write_u64(pd1, vid(pd0));
        b.fb.write_u64(pd0 + 16 * 0x80 + 8, vid(pt));
        b.fb.write_u64(pt, pte(y));
        if maps_x {
            b.fb.write_u64(pt + 8, pte(x));
        }
        let bar2_pt = base + 0x9000;
        b.fb.write_u64(bar2_pt + 8 * 3, pte(z));
        if pt_in_bar2 {
            b.fb.write_u64(bar2_pt + 8 * 4, pte(pt));
        }
        let (bar2, _) = b.layout.bar_roots().unwrap();
        assert!(b.fb.bar2_sync(Some(bar2), Some(&mem)));
        if walk {
            b.fb.walk_update(Some(&mem), Target::Fb(root), false, 1 << 16);
        }
        let reg = &mut b.ctrl.channels;
        reg.record_alloc(1, 0x10, 0x20, v::FERMI_VASPACE_A, &[]);
        let mut pd = [0u8; 24];
        pd[0..8].copy_from_slice(&root.to_le_bytes());
        pd[8..12].copy_from_slice(&1u32.to_le_bytes());
        pd[16..20].copy_from_slice(&0x20u32.to_le_bytes());
        reg.record_set_page_directory(1, &pd);
        let mut p = vec![0u8; <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_SIZE as usize];
        let put = |p: &mut [u8], o: usize, v: &[u8]| p[o..o + v.len()].copy_from_slice(v);
        let chid = 5u32;
        put(&mut p, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_flags, &((1u32 << 21) | (chid << 8)).to_le_bytes());
        put(&mut p, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_hVASpace, &0x20u32.to_le_bytes());
        put(&mut p, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_gpFifoOffset, &0x1000_0000u64.to_le_bytes());
        put(&mut p, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_gpFifoEntries, &32u32.to_le_bytes());
        for (off, pa) in [
            (<Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_userdMem, userd),
            (<Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_instanceMem, inst),
        ] {
            put(&mut p, off + v::MEM_DESC_BASE, &pa.to_le_bytes());
            put(&mut p, off + v::MEM_DESC_ADDRESS_SPACE, &v::ADDR_FBMEM.to_le_bytes());
        }
        reg.record_alloc(1, 0x10, 0x40, 0xC46F, &p).unwrap();
        assert_eq!(reg.channel(chid).unwrap().structures, vec![(Target::Fb(inst), 0x1000)]);
        DoorbellWorld { b, guest, mem, root, x, z, pt }
    }

    impl DoorbellWorld {
        /// A trapped doorbell of channel 5 (its guest token: ChID 5, runlist 0).
        fn ring(&mut self) {
            let at = self.b.regs.usermode_doorbell;
            self.b.write32(at, 5, &self.mem).unwrap();
        }
        fn stats(&self) -> crate::bar2area::Bar2Stats {
            self.b.fb.bar2_area().unwrap().stats()
        }
        /// The late-work line of one ring's hand-over (latework.rs), as a host channel's.
        fn hand_over(&mut self) -> String {
            self.b.bar2_before_ring(&self.mem, Some(5));
            late_line()
        }
        /// The guest reads its flush page (BAR2 0x1f000, trapped).
        fn flush_read(&mut self) {
            let mut d = [0u8; 4];
            self.b.bar_access(&self.mem, 3, 0x1f000, &mut d, false);
        }
        /// The device has seen how this guest flushes.
        fn see_flush(&mut self) {
            for _ in 0..crate::bar2area::FLUSH_READS {
                self.b.fb.bar2_area_mut().unwrap().note_trapped_access(0x1f000, 4, false);
            }
        }
        /// Channel 5's last compare is within the bound, however slow the test runs, or past it.
        fn compared(&mut self, within: bool) {
            let (now, hour) = (std::time::Instant::now(), std::time::Duration::from_secs(3600));
            let bound = crate::bar2area::DOORBELL_RECHECK;
            let e = self.b.bar2_observe.get_mut(&5).unwrap();
            e.compared = if within { Some(now + hour) } else { now.checked_sub(bound) };
        }
        fn vram(&self, pa: u64) -> u64 {
            vram_u64(&self.b, pa)
        }
    }

    /// The BAR1 pool's replicas at a doorbell (bar1-pool.md §16): the guest maps FB page x at
    /// two area pages (x lives in the pool at the first, the second is its replica) and
    /// writes through the replica; a doorbell of a channel whose VAS maps x carries the write
    /// home before the ring, a channel that cannot see x merges nothing. No BAR2 memfd here.
    #[test]
    fn a_doorbell_merges_the_replicas_its_channel_sees_home() {
        use nvrm_sys::RmAbi;
        type Abi = nvrm_sys::V610;
        const MIB: u64 = 1 << 20;
        let (base, end) = (0x400_0000u64, 0x800_0000u64);
        let layout = crate::fb::FbLayout::reserved(32 * MIB, 256 * MIB, base, end)
            .unwrap()
            .with_pool(4 * MIB)
            .unwrap();
        let f = crate::fixture::rtx2070();
        let mut b = BootModel::new(f.chip, layout, f.identity(256 * MIB));
        let mem = GuestMemory::new();
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64| ((a >> 12) << 8) | 1;
        // The BAR1 tables over the area: x at area pages 0x1000 and 0x2000.
        let (_, bar1) = layout.bar_roots().unwrap();
        let (pd2, pd1, pd0, pt) = (base + 0x1000, base + 0x2000, base + 0x3000, base + 0x4000);
        b.fb.write_u64(bar1, vid(pd2));
        b.fb.write_u64(pd2, vid(pd1));
        b.fb.write_u64(pd1, vid(pd0));
        b.fb.write_u64(pd0 + 8, vid(pt));
        let (pool0, _) = layout.pool_range().unwrap();
        b.fb.set_bar1_pool(bar1, pool0, 4 * MIB, layout.usable().unwrap());
        let x = base + 0x30_0000;
        b.fb.write_u64(x, 0x11);
        b.fb.write_u64(pt + 8, pte(x));
        b.fb.write_u64(pt + 16, pte(x));
        assert!(crate::bar1pool::poll(&mut b.fb, &mut crate::bar1pool::NoGpu));
        assert_eq!(b.fb.remap(x), pool0 + 0x1000, "x lives at area page 0x1000");
        // Channel 5's VAS maps x (and the tree of a second root, channel 6's, does not).
        let (root, gpd2, gpd1, gpd0, gpt) =
            (base + 0x50_0000, base + 0x50_1000, base + 0x50_2000, base + 0x50_3000, base + 0x50_4000);
        b.fb.write_u64(root, vid(gpd2));
        b.fb.write_u64(gpd2, vid(gpd1));
        b.fb.write_u64(gpd1, vid(gpd0));
        b.fb.write_u64(gpd0 + 16 * 0x80 + 8, vid(gpt));
        b.fb.write_u64(gpt + 8, pte(x));
        b.fb.walk_update(Some(&mem), Target::Fb(root), false, 1 << 16);
        let reg = &mut b.ctrl.channels;
        reg.record_alloc(1, 0x10, 0x20, v::FERMI_VASPACE_A, &[]);
        let mut pd = [0u8; 24];
        pd[0..8].copy_from_slice(&root.to_le_bytes());
        pd[8..12].copy_from_slice(&1u32.to_le_bytes());
        pd[16..20].copy_from_slice(&0x20u32.to_le_bytes());
        reg.record_set_page_directory(1, &pd);
        let mut p = vec![0u8; <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_SIZE as usize];
        let put = |p: &mut [u8], o: usize, v: &[u8]| p[o..o + v.len()].copy_from_slice(v);
        put(&mut p, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_flags, &((1u32 << 21) | (5u32 << 8)).to_le_bytes());
        put(&mut p, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_hVASpace, &0x20u32.to_le_bytes());
        put(&mut p, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_gpFifoOffset, &0x1000_0000u64.to_le_bytes());
        put(&mut p, <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_gpFifoEntries, &32u32.to_le_bytes());
        for (off, pa) in [
            (<Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_userdMem, base + 0x60_0000),
            (<Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_instanceMem, base + 0x61_0000),
        ] {
            put(&mut p, off + v::MEM_DESC_BASE, &pa.to_le_bytes());
            put(&mut p, off + v::MEM_DESC_ADDRESS_SPACE, &v::ADDR_FBMEM.to_le_bytes());
        }
        reg.record_alloc(1, 0x10, 0x40, 0xC46F, &p).unwrap();
        // The guest writes through the replica's area page (its own mapping at 0x2000).
        b.fb.write_raw(pool0 + 0x2000, &0x22u64.to_le_bytes());
        let home = |b: &BootModel| {
            let mut w = [0u8; 8];
            assert!(b.fb.read_home(x, &mut w));
            u64::from_le_bytes(w)
        };
        assert_eq!(home(&b), 0x11, "not merged yet");
        let at = b.regs.usermode_doorbell;
        b.write32(at, 5, &mem).unwrap();
        assert_eq!(home(&b), 0x22, "the write reached the home before the ring");
        let s = b.fb.pool_mut().as_ref().unwrap().stats.clone();
        assert_eq!((s.ring_merges, s.ring_replicas, s.ring_to_home), (1, 1, 1));
        // The next doorbell reads the area again, finds nothing new.
        b.write32(at, 5, &mem).unwrap();
        let s = b.fb.pool_mut().as_ref().unwrap().stats.clone();
        assert_eq!((s.ring_merges, s.ring_replicas, s.ring_to_home), (2, 2, 1));
        // The ring's late-work record: the replica read, and carried home once written.
        b.bar2_before_ring(&mem, Some(5));
        let l = late_line();
        assert!(l.contains(" compared=1 late=0 ") && l.contains("compared bar2=0/0 bar1=1/1 tables=0/0;"), "{l}");
        b.fb.write_raw(pool0 + 0x2008, &0x44u64.to_le_bytes());
        b.bar2_before_ring(&mem, Some(5));
        let l = late_line();
        assert!(l.contains(" late=1 ") && l.contains(" bar1=1/1 userd"), "{l}");
        // The channel's VAS no longer maps x: its doorbells merge nothing.
        b.fb.write_u64(gpt + 8, 0);
        b.fb.walk_update(Some(&mem), Target::Fb(root), false, 1 << 16);
        b.fb.write_raw(pool0 + 0x2000, &0x33u64.to_le_bytes());
        b.write32(at, 5, &mem).unwrap();
        assert_eq!(home(&b), 0x22);
        assert_eq!(b.fb.pool_mut().as_ref().unwrap().stats.ring_replicas, 4);
    }

    /// A doorbell with no flush owed syncs only what its channel could observe: the page its
    /// VAS maps behind BAR2 reaches VRAM, another BAR2 page does not.
    #[test]
    fn a_doorbell_syncs_the_pages_its_channel_maps() {
        let (y_userd, inst) = (DB_BASE + 0x50_0000, DB_BASE + 0x60_0000);
        let mut w = doorbell_world(true, false, y_userd, inst, true);
        let (x, z) = (w.x, w.z);
        w.guest.store_word(2, 0, 0xA1);
        w.guest.store_word(3, 0, 0xB1);
        w.ring();
        assert_eq!((w.vram(x), w.vram(z)), (0xA1, 0), "x is in the channel's VAS, z is not");
        let s = w.stats();
        assert_eq!(
            (s.doorbells_checked, s.doorbells_clean, s.doorbells_unknown, s.doorbell_syncs, s.doorbell_compared),
            (1, 0, 0, 1, 1)
        );
        assert!(!w.b.fb.bar2_flush_pending());
        assert!(w.b.fb.bar2_area().unwrap().summary().contains("1 partial sync(s) (1 page compare(s)"));
    }

    /// The guest's flush read as NVIDIA's driver does it (`pReadToFlush`), a few times: from then
    /// on the device sees every flush, so a doorbell within [`DOORBELL_RECHECK`] of the last
    /// compare of its channel's pages compares nothing. A write the guest flushed is a flush
    /// owed, settled at the next doorbell in full; one it did not flush is found by the first
    /// compare after the bound.
    ///
    /// [`DOORBELL_RECHECK`]: crate::bar2area::DOORBELL_RECHECK
    #[test]
    fn a_guest_whose_flush_is_seen_is_compared_once_per_bound() {
        let (y_userd, inst) = (DB_BASE + 0x50_0000, DB_BASE + 0x60_0000);
        let mut w = doorbell_world(true, false, y_userd, inst, true);
        let x = w.x;
        for n in 0..crate::bar2area::FLUSH_READS {
            assert!(!w.b.fb.bar2_area().unwrap().flush_is_seen(), "after {n} read(s)");
            w.flush_read();
        }
        assert!(w.b.fb.bar2_area().unwrap().flush_is_seen());
        // The owed flush is settled by the first doorbell, the second compares x.
        w.ring();
        w.ring();
        let s = w.stats();
        assert_eq!((s.settled_doorbell, s.doorbell_syncs, s.doorbells_spared), (1, 1, 0));
        // Within the bound: no compare, unless a flush says there is something.
        w.compared(true);
        w.guest.store_word(2, 0, 0xD1);
        w.ring();
        let s = w.stats();
        assert_eq!((s.doorbell_syncs, s.doorbells_spared, w.vram(x)), (1, 1, 0));
        w.flush_read();
        w.ring();
        assert_eq!((w.stats().settled_doorbell, w.vram(x)), (2, 0xD1), "a flushed write is there at the doorbell");
        // After the bound the doorbell compares again.
        w.guest.store_word(2, 0, 0xD2);
        w.compared(false);
        w.ring();
        let s = w.stats();
        assert_eq!((s.doorbell_syncs, w.vram(x)), (2, 0xD2));
        // Another guest after a reset starts without the assumption.
        w.b.reset();
        assert!(!w.b.fb.bar2_area().unwrap().flush_is_seen());
    }

    /// A guest that does not read the trapped page (nouveau flushes elsewhere) or uses it for an
    /// object of its own is compared at every doorbell, and so is a channel whose USERD the guest writes through
    /// BAR2, whatever the guest's flush: it need not flush that before it rings.
    #[test]
    fn every_doorbell_compares_without_a_seen_flush_or_with_the_ring_behind_bar2() {
        let (y_userd, inst) = (DB_BASE + 0x50_0000, DB_BASE + 0x60_0000);
        let mut w = doorbell_world(true, false, y_userd, inst, true);
        w.b.bar_access(&w.mem, 3, 0x1f010, &mut [0u8; 4], true);
        w.see_flush();
        assert!(!w.b.fb.bar2_area().unwrap().flush_is_seen());
        w.ring();
        for _ in 0..3 {
            w.ring();
        }
        assert_eq!((w.stats().doorbell_syncs, w.stats().doorbells_spared), (3, 0));
        let mut w = doorbell_world(false, false, DB_BASE + 0x11_0000, inst, true);
        let z = w.z;
        w.see_flush();
        for put in 1..4u64 {
            w.guest.store_word(3, 0x8C / 8, put << 32);
            w.ring();
            assert_eq!(w.vram(z + 0x88) >> 32, put);
        }
        assert_eq!((w.stats().doorbell_syncs, w.stats().doorbells_spared), (3, 0));
    }

    /// A channel's doorbell may pass the device lock (early.rs) only while the last compare of
    /// its BAR2 pages stands: never for a guest whose flush is not seen, nor with its ring
    /// behind BAR2, and at most until the next compare is due.
    #[test]
    fn an_early_ring_stands_on_the_last_compare_of_the_channels_pages() {
        let (y_userd, inst) = (DB_BASE + 0x50_0000, DB_BASE + 0x60_0000);
        let mut w = doorbell_world(true, false, y_userd, inst, true);
        w.ring();
        assert_eq!(w.b.early_until(5), None, "the guest's flush is not seen");
        w.see_flush();
        let until = w.b.early_until(5).expect("compared at the ring");
        assert!(until <= w.b.bar2_observe[&5].compared.unwrap() + crate::bar2area::DOORBELL_RECHECK);
        w.b.bar2_observe.get_mut(&5).unwrap().compared = None;
        assert_eq!(w.b.early_until(5), None, "never compared");
        let mut w = doorbell_world(false, false, DB_BASE + 0x11_0000, inst, true);
        w.see_flush();
        w.ring();
        assert_eq!(w.b.early_until(5), None, "its USERD is behind BAR2");
        assert_eq!(w.b.early_until(6), None, "no such channel");
        assert!(!w.b.early_quiet(), "no host channels at all");
    }

    /// The flush page as memory: no flush is seen, so a doorbell compares what its channel could
    /// observe and leaves the rest to the other hand-overs and the clock. Only where that is
    /// nothing but the channel's instance structures does a compare stand for a while.
    #[test]
    fn with_the_flush_page_as_memory_a_doorbell_compares_only_its_channels_pages() {
        let (y_userd, inst) = (DB_BASE + 0x50_0000, DB_BASE + 0x60_0000);
        let mut w = doorbell_world_of(true, true, false, y_userd, inst, true);
        let (x, z) = (w.x, w.z);
        assert!(w.b.fb.bar2_flush_pending() && !w.b.fb.bar2_flush_told());
        for n in 1..4u64 {
            w.guest.store_word(2, 0, n);
            w.guest.store_word(3, 0, n);
            w.ring();
            assert_eq!((w.vram(x), w.vram(z)), (n, 0), "every doorbell, only what the channel sees");
        }
        let s = w.stats();
        assert_eq!((s.settled_doorbell, s.doorbell_syncs, s.doorbells_spared), (0, 3, 0));
        assert_eq!(w.b.early_until(5), None, "its VAS maps a page behind BAR2");
        assert!(w.b.settle_deferred_flush(&w.mem, crate::bar2area::Settle::Clock));
        assert_eq!(w.vram(z), 3, "the clock finds the rest");
        // The channel's instance block behind BAR2, and nothing else of it.
        let mut w = doorbell_world_of(true, false, false, y_userd, DB_BASE + 0x11_0000, true);
        w.ring();
        assert!(w.b.bar2_observe[&5].by_message && w.b.early_until(5).is_some());
        w.compared(true);
        w.ring();
        assert_eq!((w.stats().doorbell_syncs, w.stats().doorbells_spared), (1, 1));
        w.guest.store_word(3, 0, 7);
        w.compared(false);
        w.ring();
        assert_eq!(w.vram(w.z), 7);
        // Its USERD behind BAR2: compared at every doorbell.
        let mut w = doorbell_world_of(true, false, false, DB_BASE + 0x11_0000, inst, true);
        for put in 1..4u64 {
            w.guest.store_word(3, 0x8C / 8, put << 32);
            w.ring();
            assert_eq!(w.vram(w.z + 0x88) >> 32, put);
        }
        assert_eq!(w.b.early_until(5), None);
    }

    /// What the hand-over before a ring finds is in the ring's record: a page changed behind
    /// BAR2, a compare that found nothing, an owed flush with what its full sync wrote back.
    #[test]
    fn a_ring_records_what_its_hand_over_found() {
        let mut w = doorbell_world(true, false, DB_BASE + 0x50_0000, DB_BASE + 0x60_0000, true);
        w.guest.store_word(2, 0, 0xA1);
        let l = w.hand_over();
        assert!(l.contains(" late=1 ") && l.contains(" bar2=1/1 bar1=0/0 tables=0/0;") && l.contains(" flush=0/0 "), "{l}");
        assert!(l.contains(" bar2=1/1 flush"), "{l}");
        let l = w.hand_over();
        assert!(l.contains(" compared=1 late=0 ") && l.contains(" bar2=0/0 flush"), "{l}");
        // Another BAR2 page, which the channel does not see: the owed flush writes it back.
        w.guest.store_word(3, 0, 0xB1);
        w.flush_read();
        let l = w.hand_over();
        assert!(l.contains(" late=1 ") && l.contains(" bar2=1/1 flush=1/1 "), "{l}");
        // A doorbell the software executor took counts apart.
        w.ring();
        let l = w.b.ctrl.late.line(&crate::latework::Beside { early: 0, gp_put_held: 0, unnamed: &Default::default() });
        assert!(l.contains("looked_at=0 ") && l.contains(" software=1 repeated=0;"), "{l}");
    }

    /// Nothing the channel could observe is behind BAR2: no sync at its doorbell. Once its
    /// VAS maps a BAR2 page (a new walk generation), the next doorbell syncs that page.
    #[test]
    fn a_doorbell_with_nothing_observable_behind_bar2_does_not_sync() {
        let (y_userd, inst) = (DB_BASE + 0x50_0000, DB_BASE + 0x60_0000);
        let mut w = doorbell_world(false, false, y_userd, inst, true);
        let (x, z) = (w.x, w.z);
        w.guest.store_word(2, 0, 0xA2);
        w.guest.store_word(3, 0, 0xB2);
        w.ring();
        let s = w.stats();
        assert_eq!((s.doorbells_checked, s.doorbells_clean, s.doorbell_syncs), (1, 1, 0));
        assert_eq!((w.vram(x), w.vram(z)), (0, 0));
        // The guest maps x in the channel's VAS; the invalidate (no flush owed) syncs the
        // table pages only, and the walk follows (here: the model's walk update, as the
        // shadow's resync does). Data waits for its hand-over.
        let pt = DB_BASE + 0x30_4000;
        w.b.fb.write_u64(pt + 8, ((x >> 12) << 8) | 1);
        let r = w.b.regs;
        w.b.write32(r.mmu_invalidate, 0x8000_0005, &w.mem).unwrap();
        assert_eq!((w.vram(x), w.vram(z)), (0, 0));
        w.b.fb.walk_update(Some(&w.mem), Target::Fb(DB_BASE + 0x30_0000), false, 1 << 16);
        w.guest.store_word(2, 1, 0xA3);
        w.guest.store_word(3, 1, 0xB3);
        w.ring();
        assert_eq!((w.vram(x), w.vram(x + 8), w.vram(z + 8)), (0xA2, 0xA3, 0));
        assert_eq!(w.stats().doorbell_syncs, 1);
    }

    /// USERD and the instance block are read by physical address (NV_RAMFC_USERD,
    /// NV_RAMIN): behind BAR2 they are synced at the channel's doorbell, even when its VAS
    /// maps neither.
    #[test]
    fn a_doorbell_syncs_its_channels_userd_and_instance_block() {
        let mut w = doorbell_world(false, false, DB_BASE + 0x11_0000, DB_BASE + 0x10_0000, true);
        let (x, z) = (w.x, w.z);
        // GP_PUT (NV_RAMUSERD_GP_PUT, word 35) through BAR2, and a word of the instance block.
        w.guest.store_word(3, 0x8C / 8, 7u64 << 32);
        w.guest.store_word(2, 0, 0xC1);
        w.ring();
        assert_eq!(w.vram(z + 0x88) >> 32, 7);
        assert_eq!(w.vram(x), 0xC1);
        let s = w.stats();
        assert_eq!((s.doorbell_syncs, s.doorbell_compared), (1, 2));
    }

    /// The channel's page tables are read by physical address (NV_RAMIN_PAGE_DIR_BASE and
    /// the entries below it), but only after an MMU invalidate is the card bound to the new
    /// entries (rule 2): a page-table page behind BAR2 is not in the doorbell's set, and
    /// the invalidate with no flush owed syncs exactly the live table pages (the BAR2
    /// tables and the channel's), not data. The set reports the table pages it left out.
    #[test]
    fn page_tables_behind_bar2_reach_vram_at_the_invalidate_not_the_doorbell() {
        let (y_userd, inst) = (DB_BASE + 0x50_0000, DB_BASE + 0x60_0000);
        let mut w = doorbell_world(false, true, y_userd, inst, true);
        let (pt, z) = (w.pt, w.z);
        assert_eq!(w.b.fb.backing(pt), crate::fb::Backing::Bar2Memfd(0x4000));
        assert!(w.b.fb.device_table_page(pt >> 12), "the walk of the channel's root reads it");
        assert!(!w.b.fb.device_table_page(z >> 12));
        let pte = ((DB_BASE + 0x70_0000) >> 12 << 8) | 1;
        w.guest.store_word(4, 2, pte);
        w.guest.store_word(3, 0, 0xB4);
        w.ring();
        let s = w.stats();
        assert_eq!((s.doorbells_clean, s.doorbell_syncs), (1, 0), "nothing for the doorbell");
        assert_eq!((s.observe_pages_max, s.observe_tables_max), (0, 1));
        assert_eq!(w.vram(pt + 16), 0);
        let r = w.b.regs;
        w.b.write32(r.mmu_invalidate, 0x8000_0001, &w.mem).unwrap();
        assert_eq!(w.vram(pt + 16), pte, "the table page at the invalidate");
        assert_eq!(w.vram(z), 0, "data waits for its hand-over");
        let s = w.stats();
        assert_eq!(s.table_syncs, 1);
        assert!(s.table_sync_pages >= 1);
        // The walk re-reads the written table page (marked dirty by the sync).
        assert!(w.b.fb.tables_dirty(Target::Fb(DB_BASE + 0x30_0000)));
    }

    /// A table page a walk links in is read from the BAR2 memfd before any compare saw it. When
    /// the guest puts the old bytes back before the next compare, that finds no change, and the
    /// walk must drop the leaf all the same. A sync without a write leaves the walk clean.
    #[test]
    fn a_new_table_page_put_back_before_its_first_compare_is_read_again() {
        let (y_userd, inst) = (DB_BASE + 0x50_0000, DB_BASE + 0x60_0000);
        let mut w = doorbell_world(false, true, y_userd, inst, false);
        let root = Target::Fb(w.root);
        w.guest.store_word(4, 2, ((DB_BASE + 0x70_0000) >> 12 << 8) | 1);
        let leaves = |w: &DoorbellWorld| {
            w.b.fb.walk_update(Some(&w.mem), root, false, 1 << 16);
            w.b.fb.with_walk(root, |c| c.leaf_count()).unwrap()
        };
        assert_eq!(leaves(&w), 2);
        w.guest.store_word(4, 2, 0);
        w.b.fb.bar2_sync_tables(None, Some(&w.mem));
        assert_eq!(leaves(&w), 1);
        w.b.fb.bar2_sync_tables(None, Some(&w.mem));
        assert_eq!(w.b.fb.with_walk(root, |c| c.is_dirty()), Some(false));
    }

    /// An invalidate of one page directory compares the table pages of that walk alone; what
    /// the guest wrote to another walk's waits for that one's compare, and is not lost.
    #[test]
    fn a_compare_of_named_roots_leaves_the_other_walks_for_later() {
        let (y_userd, inst) = (DB_BASE + 0x50_0000, DB_BASE + 0x60_0000);
        let mut w = doorbell_world(false, true, y_userd, inst, false);
        let root = Target::Fb(w.root);
        w.guest.store_word(4, 2, ((DB_BASE + 0x70_0000) >> 12 << 8) | 1);
        let leaves = |w: &DoorbellWorld| {
            w.b.fb.walk_update(Some(&w.mem), root, false, 1 << 16);
            w.b.fb.with_walk(root, |c| c.leaf_count()).unwrap()
        };
        assert_eq!(leaves(&w), 2);
        w.guest.store_word(4, 2, 0);
        let other = w.root + 0x1000_0000;
        w.b.fb.sync_tables_of(Some(&[other]), None, Some(&w.mem));
        assert_eq!(leaves(&w), 2);
        w.b.fb.sync_tables_of(Some(&[w.root]), None, Some(&w.mem));
        assert_eq!(leaves(&w), 1);
        // The same for a page compared before: the change is found by the root's own compare.
        w.guest.store_word(4, 2, ((DB_BASE + 0x70_0000) >> 12 << 8) | 1);
        w.b.fb.sync_tables_of(Some(&[other]), None, Some(&w.mem));
        assert_eq!(leaves(&w), 1);
        w.b.fb.sync_tables_of(Some(&[w.root]), None, Some(&w.mem));
        assert_eq!(leaves(&w), 2);
    }

    /// The walks' live table pages (fb.rs `bar2_sync_tables`): an invalidate with the walks'
    /// table pages and the BAR2 live set unchanged reuses the lists and syncs the same pages
    /// (a guest write to a table page through BAR2 still reaches VRAM); once a page left
    /// BAR2 the lists are made again, without it.
    #[test]
    fn an_invalidate_reuses_the_walks_live_table_pages_while_nothing_changed() {
        let (y_userd, inst) = (DB_BASE + 0x50_0000, DB_BASE + 0x60_0000);
        let mut w = doorbell_world(false, true, y_userd, inst, true);
        let pt = w.pt;
        let r = w.b.regs;
        let s0 = w.stats();
        w.b.write32(r.mmu_invalidate, 0x8000_0001, &w.mem).unwrap();
        let s1 = w.stats();
        let pages = s1.table_sync_pages - s0.table_sync_pages;
        assert!(pages >= 1);
        assert!(s1.table_key_lists_listed > s0.table_key_lists_listed);
        let pte = ((DB_BASE + 0x70_0000) >> 12 << 8) | 1;
        w.guest.store_word(4, 2, pte);
        w.b.write32(r.mmu_invalidate, 0x8000_0001, &w.mem).unwrap();
        let s2 = w.stats();
        assert_eq!(s2.table_sync_pages - s1.table_sync_pages, pages, "the same pages");
        assert_eq!(s2.table_key_lists_listed, s1.table_key_lists_listed, "nothing listed again");
        assert!(s2.table_key_lists_reused > s1.table_key_lists_reused);
        assert_eq!(w.vram(pt + 16), pte);
        // The guest unmaps the table page's BAR2 page (4): the sync that follows the BAR2
        // tables takes it out of the live set, and the next one lists again without it.
        w.b.fb.write_u64(DB_BASE + 0x9000 + 8 * 4, 0);
        w.b.write32(r.mmu_invalidate, 0x8000_0001, &w.mem).unwrap();
        let s3 = w.stats();
        w.b.write32(r.mmu_invalidate, 0x8000_0001, &w.mem).unwrap();
        let s4 = w.stats();
        assert!(s4.table_key_lists_listed > s3.table_key_lists_listed);
        assert_eq!(s4.table_sync_pages - s3.table_sync_pages, pages - 1, "pt is no longer live");
    }

    /// A BAR2 page re-pointed at the invalidate's table sync: what the guest wrote through
    /// it reaches VRAM before the page leaves the mapping, though no scan covered it.
    #[test]
    fn a_page_leaving_bar2_at_a_table_sync_is_written_back_first() {
        let (y_userd, inst) = (DB_BASE + 0x50_0000, DB_BASE + 0x60_0000);
        let mut w = doorbell_world(false, false, y_userd, inst, true);
        let z = w.z;
        w.guest.store_word(3, 0, 0xC5);
        // The guest unmaps BAR2 page 3 (a device write of the BAR2 PTE, as PRAMIN would).
        w.b.fb.write_u64(DB_BASE + 0x9000 + 8 * 3, 0);
        let r = w.b.regs;
        w.b.write32(r.mmu_invalidate, 0x8000_0007, &w.mem).unwrap();
        assert!(matches!(w.b.fb.backing(z), crate::fb::Backing::Store));
        assert_eq!(w.vram(z), 0xC5);
        assert_eq!(w.stats().table_syncs, 1);
    }

    /// A channel whose memory the device cannot name (no cached walk of its root) could
    /// observe anything: every live page is synced at its doorbell.
    #[test]
    fn a_doorbell_of_a_channel_the_device_cannot_name_syncs_every_live_page() {
        let (y_userd, inst) = (DB_BASE + 0x50_0000, DB_BASE + 0x60_0000);
        let mut w = doorbell_world(false, false, y_userd, inst, false);
        let (x, z) = (w.x, w.z);
        w.guest.store_word(2, 0, 0xD1);
        w.guest.store_word(3, 0, 0xD2);
        w.ring();
        assert_eq!((w.vram(x), w.vram(z)), (0xD1, 0xD2));
        let s = w.stats();
        assert_eq!((s.doorbells_unknown, s.doorbell_syncs, s.doorbell_compared), (1, 1, 2));
    }

    /// The token-less doorbell (ioeventfd) applies the rule to the channels it rings: those
    /// with GPFIFO entries published since their last doorbell.
    #[test]
    fn the_tokenless_doorbell_syncs_for_the_pending_channels() {
        let (userd, inst) = (DB_BASE + 0x50_0000, DB_BASE + 0x60_0000);
        let mut w = doorbell_world(true, false, userd, inst, true);
        let x = w.x;
        w.guest.store_word(2, 0, 0xE1);
        w.b.doorbell_pending(&w.mem);
        assert_eq!(w.vram(x), 0, "no channel pending, none rung");
        assert_eq!(w.stats().doorbells_checked, 1);
        // One (zero, a NOP control) GPFIFO entry published: channel 5 is pending.
        w.b.fb.write(userd + 0x8C, &1u32.to_le_bytes());
        w.b.doorbell_pending(&w.mem);
        assert_eq!(w.vram(x), 0xE1);
        assert_eq!(w.stats().doorbell_syncs, 1);
    }

    /// The USERD poller's engine start must hand over memfd push/data before the real
    /// private USERD publishes GPPut. A newer submission between pre-sync and sampling
    /// is covered by the after-sample fence; empty polls do not scan or settle a flush.
    #[test]
    fn private_userd_rings_sync_bar2_data_and_leave_idle_polls_alone() {
        let (mem, _, base, path) = crate::msgq::tests::queue_fixture("bar2-private-ring");
        let guest_userd = base + 0x2000;
        assert!(mem.write(guest_userd, &[0u8; 0x100]));
        let host: &'static mut [u8; 4096] = Box::leak(Box::new([0u8; 4096]));
        let host_ptr = host.as_mut_ptr() as usize;
        let slot = crate::mirror::UserdSlot::for_test(
            crate::hostmem::HostUserd::for_test(host),
            guest_userd,
            32,
        );
        for owed in [false, true] {
            let mut w = doorbell_world(true, false, DB_BASE + 0x50_0000, DB_BASE + 0x60_0000, true);
            w.guest.store_word(2, 0, 0x1111);
            if owed {
                let mut word = [0u8; 4];
                w.b.bar_access(&mem, 3, 0x1f000, &mut word, false);
                assert!(w.b.fb.bar2_flush_pending());
            }
            let stats = w.stats();
            assert!(w
                .b
                .ring_private_userds(&mem, &[], |_, _, _| panic!("idle poll must not ring"))
                .is_empty());
            assert!(
                w.b.ring_userd_pending(&mem, &[5]).is_empty(),
                "no mirror: stale poller candidate"
            );
            assert!(w.b.poll_shadow_userds(&mem).is_empty());
            assert_eq!(w.stats().syncs, stats.syncs, "idle/stale polls do not scan");
            assert_eq!(w.b.fb.bar2_flush_pending(), owed);
            let put = if owed { 3u32 } else { 1u32 };
            assert!(mem.write(guest_userd + 0x8c, &put.to_le_bytes()));
            assert!(
                slot.poll(&mem),
                "actual private USERD has a pending submission"
            );
            let (x, guest) = (w.x, &w.guest);
            w.b.ring_private_userds(&mem, &[5], |_, gm, chids| {
                assert_eq!(chids, [5]);
                let mut bytes = [0u8; 8];
                gm.fb.read_raw(x, &mut bytes);
                assert_eq!(
                    u64::from_le_bytes(bytes),
                    0x1111,
                    "pre-sync copied observed data"
                );
                assert!(
                    !gm.fb.bar2_flush_pending(),
                    "owed flush settled before submission"
                );
                // A newer GPPut and its data arrive after Boot's pre-sync. Publication
                // must include the matching new Store bytes, not only the new USERD.
                guest.store_word(2, 0, 0x2222);
                assert!(mem.write(guest_userd + 0x8c, &(put + 1).to_le_bytes()));
                assert_eq!(slot.publish_for_test(gm), Ok(put + 1));
                gm.fb.read_raw(x, &mut bytes);
                assert_eq!(u64::from_le_bytes(bytes), 0x2222);
                Vec::new()
            });
            // SAFETY: the test owns this leaked page for its whole lifetime.
            assert_eq!(
                unsafe { std::ptr::read_volatile((host_ptr + 0x8c) as *const u32) },
                put + 1
            );
            assert!(
                !slot.poll(&mem),
                "the exact sampled submission was forwarded"
            );
            assert_eq!(
                w.stats().settled_doorbell - stats.settled_doorbell,
                u64::from(owed)
            );
        }
        std::fs::remove_file(path).ok();
    }

    /// Observe the backing Store's flush before either old/new-ring commit word is
    /// published. Guest GPPut changes during capture must not replace either sample.
    #[test]
    fn private_userd_data_is_flushed_before_both_captured_ring_publications() {
        struct FenceStore {
            inner: crate::fb::HostRamStore,
            hosts: [usize; 2],
            #[allow(clippy::type_complexity)]
            flushes: std::sync::Arc<std::sync::Mutex<Vec<(u64, [u32; 2])>>>,
        }
        impl crate::fb::FbStore for FenceStore {
            fn read(&self, pa: u64, data: &mut [u8]) {
                self.inner.read(pa, data);
            }
            fn write(&mut self, pa: u64, data: &[u8]) {
                self.inner.write(pa, data);
            }
            fn flush(&self) {
                let mut data = [0u8; 8];
                self.inner.read(DB_BASE + 0x10_0000, &mut data);
                // SAFETY: only this test accesses the two leaked host pages.
                let puts = self
                    .hosts
                    .map(|ptr| unsafe { std::ptr::read_volatile((ptr + 0x8c) as *const u32) });
                self.flushes
                    .lock()
                    .unwrap()
                    .push((u64::from_le_bytes(data), puts));
            }
        }
        let (mem, _, base, path) = crate::msgq::tests::queue_fixture("bar2-private-migrate");
        let (old_guest, new_guest) = (base + 0x2000, base + 0x3000);
        for guest in [old_guest, new_guest] {
            assert!(mem.write(guest, &[0u8; 0x100]));
        }
        let old: &'static mut [u8; 4096] = Box::leak(Box::new([0u8; 4096]));
        let new: &'static mut [u8; 4096] = Box::leak(Box::new([0u8; 4096]));
        let hosts = [old.as_mut_ptr() as usize, new.as_mut_ptr() as usize];
        let slot = crate::mirror::UserdSlot::for_test(
            crate::hostmem::HostUserd::for_test(old),
            old_guest,
            32,
        );
        slot.next_for_test(crate::hostmem::HostUserd::for_test(new), new_guest, 64);
        let flushes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (mut b, x, guest) = memfd_model_with_store(
            true,
            false,
            Some(Box::new(FenceStore {
                inner: crate::fb::HostRamStore::default(),
                hosts,
                flushes: flushes.clone(),
            })),
        );
        assert!(mem.write(old_guest + 0x8c, &1u32.to_le_bytes()));
        assert!(mem.write(new_guest + 0x8c, &2u32.to_le_bytes()));
        guest.store_word(2, 0, 0x3333);
        let mut word = [0u8; 4];
        b.bar_access(&mem, 3, 0x1f000, &mut word, false);
        assert!(b.fb.bar2_flush_pending());
        flushes.lock().unwrap().clear();
        let mut captures = Vec::new();
        assert_eq!(
            slot.capture_for_test(
                &mut crate::channel::GpuMem {
                    fb: &mut b.fb,
                    sys: &mem
                },
                |va, _, _, put| {
                    captures.push((va, put));
                    if va == 0x10000 {
                        // Both ring snapshots already exist. These later submissions remain
                        // pending even though this sync can conservatively copy their data.
                        assert!(mem.write(old_guest + 0x8c, &3u32.to_le_bytes()));
                        assert!(mem.write(new_guest + 0x8c, &4u32.to_le_bytes()));
                        guest.store_word(2, 0, 0x4444);
                    }
                }
            ),
            Ok((1, false))
        );
        assert_eq!(captures, [(0x10000, 1), (0x20000, 2)]);
        assert_eq!(vram_u64(&b, x), 0x4444);
        let observed = flushes.lock().unwrap();
        assert!(!observed.is_empty(), "Store was flushed before publication");
        assert!(observed
            .iter()
            .all(|&(bytes, puts)| bytes == 0x4444 && puts == [0, 0]));
        drop(observed);
        // SAFETY: only this test accesses its leaked host pages.
        assert_eq!(
            hosts.map(|ptr| unsafe { std::ptr::read_volatile((ptr + 0x8c) as *const u32) }),
            [1, 2]
        );
        assert!(
            slot.poll(&mem),
            "later puts 3/4 were not accidentally forwarded"
        );
        assert!(!b.fb.bar2_flush_pending());
        assert_eq!(b.fb.bar2_area().unwrap().stats().settled_doorbell, 1);
        // Without a memfd, production publication retains its existing old/new-ring
        // path and does not add a backing-store data scan or flush.
        flushes.lock().unwrap().clear();
        let mut plain = crate::fb::FakeFb::new(1 << 20).with_store(Box::new(FenceStore {
            inner: crate::fb::HostRamStore::default(),
            hosts,
            flushes: flushes.clone(),
        }));
        assert_eq!(
            slot.publish_for_test(&mut crate::channel::GpuMem {
                fb: &mut plain,
                sys: &mem
            }),
            Ok(3)
        );
        assert!(flushes.lock().unwrap().is_empty());
        // SAFETY: only this test accesses its leaked host pages.
        assert_eq!(
            hosts.map(|ptr| unsafe { std::ptr::read_volatile((ptr + 0x8c) as *const u32) }),
            [3, 4]
        );
        std::fs::remove_file(path).ok();
    }

    /// vm10-boot8's failure: a channel whose USERD page is behind the BAR2 memfd (the guest
    /// cleared it through BAR2) and whose GPPut the guest writes through the BAR1 pool,
    /// straight into VRAM. The device must see that GPPut: the channel is pending, rung, and
    /// its entry runs (GPGet 1); the stale memfd copy said GPPut 0 and nothing ran.
    #[test]
    fn a_gp_put_written_beside_the_bar2_memfd_is_seen_at_the_doorbell() {
        let (userd, inst) = (DB_BASE + 0x11_0000, DB_BASE + 0x60_0000);
        let mut w = doorbell_world(false, false, userd, inst, true);
        assert!(matches!(w.b.fb.backing(userd), crate::fb::Backing::Bar2Memfd(_)));
        // The guest's BAR2 clear of USERD, handed over (the channel's RPC syncs it).
        w.guest.write(0x3000 + 0x40, &[0u8; 0x60]);
        let r = w.b.regs;
        w.b.write32(r.mmu_invalidate, 0x8000_0005, &w.mem).unwrap();
        // GPPut 1 through BAR1 into VRAM (a NOP control entry at GPFIFO VA 0x1000_0000).
        w.b.fb.write_behind(userd + 0x8C, &1u32.to_le_bytes());
        assert_eq!(w.b.ctrl.channels.channel_gp_get(5), Some(0));
        w.b.doorbell_pending(&w.mem);
        assert_eq!(w.b.ctrl.channels.channel_gp_get(5), Some(1), "the entry ran");
        let mut p = [0u8; 4];
        w.b.fb.read_raw(userd + 0x8C, &mut p);
        assert_eq!(u32::from_le_bytes(p), 1, "no sync wrote the stale GPPut back");
    }

    /// The GPPut barrier's decision (display-e.md §9): a store that covers USERD + 0x8C of
    /// a mirrored channel waits for the shadow worker; GPGet, the rest of USERD and other
    /// channels' USERD do not.
    #[test]
    fn gp_put_stores_of_mirrored_channels_are_found() {
        let userds = [0xE918_FE00u64, 0x1_0000_0000];
        assert!(stores_gp_put(&userds, 0xE918_FE8C, 4), "the guest's 32-bit GPPut store");
        assert!(stores_gp_put(&userds, 0xE918_FE88, 8), "GPGet and GPPut in one store");
        assert!(stores_gp_put(&userds, 0xE918_FE8E, 1), "a byte of GPPut");
        assert!(stores_gp_put(&userds, 0x1_0000_008C, 4), "the second channel");
        assert!(!stores_gp_put(&userds, 0xE918_FE88, 4), "GPGet alone");
        assert!(!stores_gp_put(&userds, 0xE918_FE90, 4), "past GPPut");
        assert!(!stores_gp_put(&userds, 0xE918_FE40, 4), "elsewhere in USERD");
        assert!(!stores_gp_put(&userds, 0xE919_008C, 4), "a channel that is not mirrored");
        assert!(!stores_gp_put(&[], 0xE918_FE8C, 4), "no mirrored channel");
    }
}
