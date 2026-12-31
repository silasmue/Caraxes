// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Messages GSP-RM sends unasked: RPC events and the GMCAPI requests of the GSP-to-CPU
//! direction (llm/design/vfio/gsp-plan/events.md). The boot model sends them on the status
//! queue ([`crate::msgq::QueueState::send`] for an event,
//! [`crate::msgq::QueueState::send_gmcapi_request`] for a GMCAPI request) and raises
//! GSP IRQSTAT.SWGEN0 as `kgspService_TU102` expects for any message the GSP posts.
//!
//! Paths are relative to the open-gpu-kernel-modules tree at tag 615.71.09; "610:"
//! marks 610.57.04. Which events the device raises, and from what:
//!
//! | Event | Raised | Trigger |
//! |---|---|---|
//! | POST_EVENT 0x1003 | yes | the display model's hotplug (boot.rs `post_display_command`); the 615 operational-event import's callback event after the device wrote a GOE record into its buffer ([`post_event`], gspmem.rs `GspMemory::produce`) |
//! | RC_TRIGGERED 0x1004, OS_ERROR_LOG 0x1006 | yes | the host RM's error write into the error notifier of a guest channel that runs on a host mirror: the notifier is the guest's own page (the mirror's `hObjectError`, mirror.rs), so only this device's channels can write it; one RC per channel until the guest frees it ([`ChannelWatch`]) |
//! | GSP_RESUME_DONE (GMCAPI 0x10005) | yes | the device's own resume (boot.rs, B5) |
//! | Operational event records (615) | yes | a GOE record per RC the device raises (engine error, translation fault for Xid 31) into the import's registered guest buffer, then POST_EVENT |
//! | MMU_FAULT_QUEUED (GMCAPI 0x40001) | no | a packet in UVM's shadow buffer needs a fault of a UVM-owned channel; per source: the software executor raises no faults (channel.rs); the per-VM mirror faults are of channels UVM does not own (UVM's own channels carry GP100_UVM_SW and stay in software, mirror.rs `eligible`), so they are RCs (Xid 31, R1) with the host's fault record read back from the own mirror channel (`Mirror::mmu_fault_info`) into GET_MMU_FAULT_INFO; the host's fault buffer is host-global and stays out (events.md R3) |
//! | SEMAPHORE_SCHEDULE_CALLBACK 0x100b | no | needs GF100_DISP_SW (0x9072) methods executed at the display's vblank; the executor does not decode them (events.md R7) |
//! | TIMED_SEMAPHORE_RELEASE 0x1018 | no | needs GF100_TIMED_SEMAPHORE_SW (0x9074) methods executed against a device timer (R8) |
//! | GPUACCT_PERFMON_UTIL_SAMPLES 0x1008 | no | needs per-context busy accounting of the guest's own channels, which the device does not keep (R11) |
//! | FECS_ERROR 0x1021 | no | needs a FECS context-switch trace model; never the host's trace (R9) |
//! | UPDATE_GSP_TRACE 0x101e | no | the device is not GSP-RM and has nothing to trace (R12) |
//! | RECOVERY_ACTION 0x1022 | no | a contained channel error needs no bus reset or reboot; never derived from the host's recovery state (R5) |
//! | PMU_HALTED 0x1029 | no | the device has no PMU; the only honest trigger, a lost host GPU, is not a decision the device makes today (R4) |
//! | GSP_POST_NOCAT_RECORD 0x1020 | no | journal only, no Linux-visible effect (R10) |
//!
//! The host-global subdevice RC subscription (mirror.rs, `NV2080_NOTIFIERS_RC_ERROR`)
//! carries other clients' RCs (kernel_rc_notification.c:483-508, gpu_rmapi.c:649-651)
//! and is never a source: at most its counter makes the boot model look at its own
//! notifier pages sooner.

/// RPC event numbers (src/nvidia/inc/kernel/vgpu/rpc_global_enums.h:255-301).
pub const EV_POST_EVENT: u32 = 0x1003;
pub const EV_RC_TRIGGERED: u32 = 0x1004;
pub const EV_OS_ERROR_LOG: u32 = 0x1006;

/// GMCAPI GSP-to-CPU commands (src/nvidia/interface/gmcapi/gmcapi_table.h:117-124,
/// 268-275).
pub const GMCAPI_GSP_RESUME_DONE: u32 = crate::gmcapi::CMD_GSP_RESUME_DONE;
pub const GMCAPI_MMU_FAULT_QUEUED: u32 = 0x0004_0001;

// rpc_rc_triggered_v17_02: 64 bytes in 615 (g_rpc-structures.h:1510-1528), 48 in 610
// (610: g_rpc-structures.h:1481-1496). The version name did not change; four fields
// were inserted before rcJournalBufferSize (events.md, "ABI finding"). 620 inserted
// `bHangDebugDumpStaged` in the same place (68 bytes).
pub const RC_ENGINE_TYPE: usize = 0;
pub const RC_CHID: usize = 4;
pub const RC_GFID: usize = 8;
pub const RC_EXCEPT_LEVEL: usize = 12;
pub const RC_EXCEPT_TYPE: usize = 16;
pub const RC_SCOPE: usize = 20;
pub const RC_PARTITION_ATTRIBUTION_ID: usize = 24;
pub const RC_MMU_FAULT_ADDR_LO: usize = 28;
pub const RC_MMU_FAULT_ADDR_HI: usize = 32;
pub const RC_MMU_FAULT_TYPE: usize = 36;
pub const RC_CALLBACK_NEEDED: usize = 40;

/// The per-version layout of `rpc_rc_triggered_v17_02`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RcLayout {
    pub size: usize,
    /// `rcChannelInfoType`, `instblkAddrLo/Hi`, `instblkAperture` (from 615).
    pub channel_info_type: Option<usize>,
    pub journal_size: usize,
}

pub const RC_LAYOUT_610: RcLayout = RcLayout { size: 48, channel_info_type: None, journal_size: 44 };
pub const RC_LAYOUT_615: RcLayout = RcLayout { size: 64, channel_info_type: Some(44), journal_size: 60 };
pub const RC_LAYOUT_620: RcLayout = RcLayout { size: 68, channel_info_type: Some(44), journal_size: 64 };

/// The layout of a guest ABI (`GuestAbi::number`).
pub fn rc_layout(guest_abi: u32) -> RcLayout {
    if guest_abi >= 620 {
        RC_LAYOUT_620
    } else if guest_abi >= 615 {
        RC_LAYOUT_615
    } else {
        RC_LAYOUT_610
    }
}

/// `RC_NOTIFIER_SCOPE_CHANNEL` (src/nvidia/generated/g_kernel_rc_nvoc.h:73).
pub const RC_SCOPE_CHANNEL: u32 = 0;
/// `RC_CHANNEL_INFO_TYPE_CHANNEL_INFO` (src/nvidia/inc/kernel/gpu/rc/rc_channel_info.h:31):
/// the kernel finds the channel by chid in the chid manager of the engine type
/// (kernel_gsp.c:737-749).
pub const RC_CHANNEL_INFO_TYPE_CHANNEL_INFO: u32 = 0;

fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

/// `ROBUST_CHANNEL_ERROR_RECOVERY_LEVEL_FATAL` (sdk nverror.h:310).
pub const RC_LEVEL_FATAL: u32 = 2;

/// The access an MMU-fault RC is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RcFault {
    pub addr: u64,
    /// `faultType`, as `NV906F_CTRL_GET_MMU_FAULT_INFO` numbers it.
    pub kind: u32,
}

/// An RC of a PF channel (gfid 0) with no journal: what `_kgspRpcRCTriggered`
/// (kernel_gsp.c:717-840; 610: :585-716) needs to find the channel, write its error
/// notifier (615) and wake its clients. `bCallbackNeeded` is for a kernel whose OS layer
/// registered an RC callback (`osRCCallback_v2`, kernel_rc_callback.c:368): Windows tells
/// the application of a lost channel there and nowhere else, and takes the fault's address
/// from this message. Linux and nova do not read the field.
pub fn rc_triggered(
    layout: RcLayout,
    nv2080_engine_type: u32,
    chid: u32,
    except_type: u32,
    fault: Option<RcFault>,
) -> Vec<u8> {
    let mut b = vec![0u8; layout.size];
    put32(&mut b, RC_ENGINE_TYPE, nv2080_engine_type);
    put32(&mut b, RC_CHID, chid);
    put32(&mut b, RC_EXCEPT_LEVEL, RC_LEVEL_FATAL);
    put32(&mut b, RC_EXCEPT_TYPE, except_type);
    put32(&mut b, RC_SCOPE, RC_SCOPE_CHANNEL);
    if let Some(f) = fault {
        put32(&mut b, RC_MMU_FAULT_ADDR_LO, f.addr as u32);
        put32(&mut b, RC_MMU_FAULT_ADDR_HI, (f.addr >> 32) as u32);
        put32(&mut b, RC_MMU_FAULT_TYPE, f.kind);
    }
    b[RC_CALLBACK_NEEDED] = 1;
    if let Some(o) = layout.channel_info_type {
        put32(&mut b, o, RC_CHANNEL_INFO_TYPE_CHANNEL_INFO);
    }
    put32(&mut b, layout.journal_size, 0);
    b
}

// rpc_os_error_log_v17_00 (g_rpc-structures.h:1533-1540; 272 bytes in 570, 610 and 615).
// The offsets are 580's, 610's and 615's; 570.144 has preemptiveRemovalPreviousXid last and the
// other fields 4 bytes lower (crate::ver::v570::OEL_*).
pub const OS_ERROR_LOG_SIZE: usize = 272;
pub const OEL_EXCEPT_TYPE: usize = 0;
pub const OEL_RUNLIST_ID: usize = 8;
pub const OEL_CHID: usize = 12;
pub const OEL_ERR_STRING: usize = 16;
pub const OEL_ERR_STRING_LEN: usize = 0x100;

/// An Xid for the guest's log (`_kgspRpcOsErrorLog`, kernel_gsp.c:849-885, prints
/// "NVRM: Xid (PCI:...): N, pid=..., name=..., `<errString>`" through
/// kernel_rc.c:388-400; nouveau's r535 path prints "Xid:%d %s",
/// `nvkm/subdev/gsp/rm/r535/gsp.c`). The string carries guest facts only, never a host Xid
/// line. Laid out as the guest ABI in force has it.
pub fn os_error_log(except_type: u32, runlist_id: u32, chid: u32, text: &str) -> Vec<u8> {
    os_error_log_for(crate::ver::guest(), except_type, runlist_id, chid, text)
}

/// [`os_error_log`] for a given guest ABI.
pub fn os_error_log_for(
    guest: crate::ver::GuestAbi,
    except_type: u32,
    runlist_id: u32,
    chid: u32,
    text: &str,
) -> Vec<u8> {
    use crate::ver::{v570, GuestAbi};
    let (runlist, ch, err) = match guest {
        GuestAbi::V570 => (v570::OEL_RUNLIST_ID, v570::OEL_CHID, v570::OEL_ERR_STRING),
        _ => (OEL_RUNLIST_ID, OEL_CHID, OEL_ERR_STRING),
    };
    let mut b = vec![0u8; OS_ERROR_LOG_SIZE];
    put32(&mut b, OEL_EXCEPT_TYPE, except_type);
    put32(&mut b, runlist, runlist_id);
    put32(&mut b, ch, chid);
    let t = text.as_bytes();
    let n = t.len().min(OEL_ERR_STRING_LEN - 1);
    b[err..err + n].copy_from_slice(&t[..n]);
    b
}

/// `NvNotification` (src/common/sdk/nvidia/inc/nvgputypes.h:57-64): timeStamp, info32,
/// info16, status. The error notifier is index 0 (`NV_CHANNELGPFIFO_NOTIFICATION_TYPE_ERROR`,
/// nvos.h:2855).
pub const NOTIFIER_SIZE: usize = 16;
pub const NOTIFIER_INFO32: usize = 8;
pub const NOTIFIER_INFO16: usize = 12;
pub const NOTIFIER_STATUS: usize = 14;

/// What the device knows about one mirrored channel's error notifier.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChannelWatch {
    /// The notifier as first seen: a write that changes it with a nonzero status is an
    /// error the host RM reported for this channel.
    pub baseline: [u8; NOTIFIER_SIZE],
    /// An RC went to the guest; nothing more until the guest frees the channel (after
    /// RC_TRIGGERED the 615 kernel writes the notifier itself, kernel_gsp.c:826).
    pub raised: bool,
}

/// The error the host wrote into a watched notifier, as (exceptType, info16), once.
pub fn notifier_error(w: &mut ChannelWatch, now: &[u8; NOTIFIER_SIZE]) -> Option<(u32, u16)> {
    let status = u16::from_le_bytes([now[NOTIFIER_STATUS], now[NOTIFIER_STATUS + 1]]);
    if w.raised || *now == w.baseline || status == 0 {
        return None;
    }
    w.raised = true;
    let info32 = u32::from_le_bytes(now[NOTIFIER_INFO32..NOTIFIER_INFO32 + 4].try_into().unwrap());
    let info16 = u16::from_le_bytes([now[NOTIFIER_INFO16], now[NOTIFIER_INFO16 + 1]]);
    Some((info32, info16))
}

/// Write the notifier entry `n` at `at` as the RM does: the status, which the reader waits
/// for, last.
pub fn write_notifier(gm: &mut crate::channel::GpuMem, at: crate::fb::Target, n: &[u8; NOTIFIER_SIZE]) -> bool {
    use crate::fb::Target;
    let status = match at {
        Target::Fb(pa) => Target::Fb(pa + NOTIFIER_STATUS as u64),
        Target::Sys(pa) => Target::Sys(pa + NOTIFIER_STATUS as u64),
        other => other,
    };
    gm.write(at, &n[..NOTIFIER_STATUS]) && gm.write(status, &n[NOTIFIER_STATUS..])
}

/// `GmcApiGspResumeDoneParams` {u64 flags} (gmcapi_gsp.h:58-69): flags 0 unless the
/// resume was from D3hot (`GMCAPI_GSP_RESUME_DONE_FLAGS_D3HOT`, bit 0).
pub fn resume_done(d3hot: bool) -> Vec<u8> {
    (d3hot as u64).to_le_bytes().to_vec()
}

/// `rpc_post_event_v17_00` {hClient @0, hEvent @4, notifyIndex @8, data @12, info16 @16,
/// status @20, eventDataSize @24, bNotifyList @28, eventData[] @29}, 32 bytes without
/// event data (g_rpc-structures.h:1495-1506): a wake-up of the one event `h_event` of
/// `h_client` (`bNotifyList` 0: kernel_gsp.c:693-705 finds the event by handle and calls
/// its callback, which for the 615 import queues the drain, gpu_op_event_import.c:977).
pub fn post_event(h_client: u32, h_event: u32) -> Vec<u8> {
    let mut b = vec![0u8; 32];
    put32(&mut b, 0, h_client);
    put32(&mut b, 4, h_event);
    b
}

/// [`post_event`] for subdevice notifier `index`, with the event's data for every listener on
/// the notifier's list (`bNotifyList` 1: kernel_gsp.c:709-718 of 620.85.02 hands `eventData` to
/// `gpuNotifySubDeviceEvent`; `h_event` only names the list).
pub fn post_notifier(h_client: u32, h_event: u32, index: u32, data: &[u8]) -> Vec<u8> {
    let mut b = post_event(h_client, h_event);
    put32(&mut b, 8, index);
    put32(&mut b, 24, data.len() as u32);
    b[28] = 1;
    b.truncate(29);
    b.extend_from_slice(data);
    b.resize(b.len().next_multiple_of(4).max(32), 0);
    b
}

/// [`post_event`] for notifier `index` of an object that is no subdevice (`bNotifyList` 1:
/// `osEventNotificationWithInfo` wakes every event on it with `info32` and `info16`).
pub fn post_object_event(p: &crate::objevents::Post) -> Vec<u8> {
    let mut b = post_notifier(p.event.0, p.event.1, p.index, &[]);
    put32(&mut b, 12, p.info32);
    put32(&mut b, 16, p.info16 as u32);
    b
}

/// The guest's event objects on notifiers, from their allocation: `NV0005_ALLOC_PARAMETERS`
/// {hParentClient @0, hSrcResource @4, hClass @8, notifyIndex @12, data @16}, the index in the
/// low 16 bits of notifyIndex, flags above (cl0005.h:40-58).
#[derive(Default, Debug)]
pub struct Listeners(std::collections::BTreeMap<(u32, u32), u32>);

impl Listeners {
    /// NV01_EVENT, _KERNEL_CALLBACK, _OS_EVENT, _KERNEL_CALLBACK_EX.
    const CLASSES: [u32; 4] = [0x05, 0x78, 0x79, 0x7E];

    /// Remember event object `(h_client, h_object)`; the notifier index it listens to.
    pub fn record(&mut self, h_client: u32, h_object: u32, class: u32, params: &[u8]) -> Option<u32> {
        self.0.remove(&(h_client, h_object));
        if !Self::CLASSES.contains(&class) || params.len() < 16 {
            return None;
        }
        let index = u32::from_le_bytes(params[12..16].try_into().unwrap()) & 0xFFFF;
        self.0.insert((h_client, h_object), index);
        Some(index)
    }

    /// `h_object` of `h_client` is freed; the client itself with everything it owns.
    pub fn forget(&mut self, h_client: u32, h_object: u32) {
        if h_client == h_object {
            self.0.retain(|(c, _), _| *c != h_client);
        } else {
            self.0.remove(&(h_client, h_object));
        }
    }

    /// The event of notifier `index` with `data`, if anyone listens to it.
    pub fn wake(&self, index: u32, data: &[u8]) -> Option<Unsolicited> {
        let ((c, e), _) = self.0.iter().find(|(_, i)| **i == index)?;
        Some(Unsolicited::Event(EV_POST_EVENT, post_notifier(*c, *e, index, data)))
    }
}

/// One unsolicited message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unsolicited {
    /// An RPC event: function number and payload.
    Event(u32, Vec<u8>),
    /// A GMCAPI request of the GSP-to-CPU direction: command id and parameters.
    Gmcapi(u32, Vec<u8>),
}

impl Unsolicited {
    pub fn name(&self) -> String {
        match self {
            Unsolicited::Event(EV_POST_EVENT, _) => "event POST_EVENT".into(),
            Unsolicited::Event(EV_RC_TRIGGERED, _) => "event RC_TRIGGERED".into(),
            Unsolicited::Event(EV_OS_ERROR_LOG, _) => "event OS_ERROR_LOG".into(),
            Unsolicited::Event(f, _) => format!("event {f:#x}"),
            Unsolicited::Gmcapi(GMCAPI_MMU_FAULT_QUEUED, _) => "gmcapi MMU_FAULT_QUEUED".into(),
            Unsolicited::Gmcapi(id, _) => format!("gmcapi {}", crate::gmcapi::command_name(*id)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rc_triggered_per_layout() {
        let f = Some(RcFault { addr: 0x1234_5678_9000, kind: 2 });
        let a = rc_triggered(rc_layout(610), 0x1, 7, 31, f);
        let b = rc_triggered(rc_layout(615), 0x1, 7, 31, f);
        let c = rc_triggered(rc_layout(620), 0x1, 7, 31, f);
        let word = |o: usize| u32::from_le_bytes(c[o..o + 4].try_into().unwrap());
        assert_eq!(
            (word(RC_MMU_FAULT_ADDR_LO), word(RC_MMU_FAULT_ADDR_HI), word(RC_MMU_FAULT_TYPE)),
            (0x5678_9000, 0x1234, 2)
        );
        assert_eq!((word(RC_CALLBACK_NEEDED), word(RC_EXCEPT_LEVEL)), (1, RC_LEVEL_FATAL));
        let none = rc_triggered(rc_layout(620), 0x1, 7, 69, None);
        assert_eq!(&none[RC_MMU_FAULT_ADDR_LO..RC_CALLBACK_NEEDED], &[0u8; 12]);
        assert_eq!((a.len(), b.len(), c.len()), (48, 64, 68));
        assert_eq!(&a[..44], &b[..44], "the shared prefix");
        assert_eq!(&b[..60], &c[..60], "the shared prefix");
        assert_eq!(u32::from_le_bytes(b[RC_CHID..RC_CHID + 4].try_into().unwrap()), 7);
        assert_eq!(u32::from_le_bytes(b[RC_EXCEPT_TYPE..RC_EXCEPT_TYPE + 4].try_into().unwrap()), 31);
        let e = os_error_log_for(crate::ver::GuestAbi::V615, 31, 0, 7, "MMU fault");
        assert_eq!(e.len(), OS_ERROR_LOG_SIZE);
        assert_eq!(&e[OEL_ERR_STRING..OEL_ERR_STRING + 9], b"MMU fault");
        assert_eq!(e[OS_ERROR_LOG_SIZE - 1], 0, "terminated");
    }

    /// The OS error log as each guest ABI lays it out, against the measured snapshots:
    /// 570.144 has `runlistId` at 4, `chid` at 8 and the string at 12.
    #[test]
    fn os_error_log_follows_the_measured_layouts() {
        use crate::ver::GuestAbi;
        let field = |tsv: &str, f: &str| -> usize {
            let key = format!("rpc_os_error_log_v17_00.{f}");
            tsv.lines()
                .map(|l| l.split('\t').collect::<Vec<_>>())
                .find(|c| c[0] == key)
                .map(|c| c[3].parse().unwrap())
                .unwrap_or_else(|| panic!("{key}"))
        };
        for (g, tsv) in [
            (GuestAbi::V570, include_str!("../../../vfio/abi/gsp-570.144/layouts.tsv")),
            (GuestAbi::V580, include_str!("../../../vfio/abi/gsp-580.178.04/layouts.tsv")),
            (GuestAbi::V610, include_str!("../../../vfio/abi/gsp-610.57.04/layouts.tsv")),
            (GuestAbi::V615, include_str!("../../../vfio/abi/gsp-615.71.09/layouts.tsv")),
        ] {
            let e = os_error_log_for(g, 31, 3, 7, "MMU fault");
            let at = |f: &str| {
                let o = field(tsv, f);
                u32::from_le_bytes(e[o..o + 4].try_into().unwrap())
            };
            assert_eq!((at("exceptType"), at("runlistId"), at("chid")), (31, 3, 7), "{g:?}");
            let s = field(tsv, "errString");
            assert_eq!(&e[s..s + 9], b"MMU fault", "{g:?}");
            assert_eq!(at("preemptiveRemovalPreviousXid"), 0, "{g:?}");
        }
        assert_eq!(resume_done(false), vec![0; 8]);
    }

    #[test]
    fn post_event_names_one_event() {
        let b = post_event(0xc1e0_0007, 0xcaf0_0010);
        assert_eq!(b.len(), 32);
        assert_eq!(&b[0..8], &[0x07, 0x00, 0xe0, 0xc1, 0x10, 0x00, 0xf0, 0xca]);
        assert!(b[8..].iter().all(|&x| x == 0), "notifyIndex 0, no data, bNotifyList 0");
    }

    #[test]
    fn an_object_event_carries_its_info() {
        let b = post_object_event(&crate::objevents::Post { event: (1, 2), index: 3, info32: 0x55, info16: 6 });
        let word = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        assert_eq!([word(0), word(4), word(8), word(12), word(16), word(24)], [1, 2, 3, 0x55, 6, 0]);
        assert_eq!((b.len(), b[28]), (32, 1));
    }

    /// An event object is woken by its notifier's index alone, flags aside, until it is freed.
    #[test]
    fn a_notifier_wakes_its_listeners() {
        let params = |index: u32| {
            let mut p = vec![0u8; 24];
            p[12..16].copy_from_slice(&index.to_le_bytes());
            p
        };
        let mut l = Listeners::default();
        assert_eq!(l.record(1, 0x10, 0x78, &params(0x0100_008A)), Some(138));
        assert_eq!(l.record(1, 0x11, 0x7E, &params(139)), Some(139));
        assert_eq!(l.record(2, 0x10, 0x79, &params(138)), Some(138));
        assert_eq!(l.record(1, 0x12, 0x80, &params(138)), None, "no event class");
        assert_eq!(l.record(1, 0x13, 0x78, &[0; 8]), None, "short parameters");
        let Some(Unsolicited::Event(EV_POST_EVENT, p)) = l.wake(139, &[7; 8]) else {
            panic!("a listener");
        };
        assert_eq!((p.len(), &p[..4], &p[4..8], p[8]), (40, &[1, 0, 0, 0][..], &[0x11, 0, 0, 0][..], 139));
        assert_eq!((p[24], p[28], &p[29..37], &p[37..]), (8, 1, &[7; 8][..], &[0; 3][..]));
        l.forget(1, 0x10);
        assert!(l.wake(138, &[]).is_some());
        l.forget(2, 2);
        assert!(l.wake(138, &[]).is_none() && l.wake(7, &[]).is_none());
        // A handle allocated again as something else listens no more.
        l.record(1, 0x11, 0x80, &params(139));
        assert!(l.wake(139, &[]).is_none());
    }

    #[test]
    fn a_notifier_error_is_reported_once() {
        let mut w = ChannelWatch { baseline: [0; 16], raised: false };
        assert_eq!(notifier_error(&mut w, &[0; 16]), None);
        let mut n = [0u8; 16];
        n[NOTIFIER_INFO32] = 31;
        n[NOTIFIER_INFO16] = 1;
        n[NOTIFIER_STATUS] = 0xFF;
        n[NOTIFIER_STATUS + 1] = 0xFF;
        assert_eq!(notifier_error(&mut w, &n), Some((31, 1)));
        assert_eq!(notifier_error(&mut w, &n), None, "one RC per channel lifetime");
        // A notifier that already held an error when first seen is not reported.
        let mut w = ChannelWatch { baseline: n, raised: false };
        assert_eq!(notifier_error(&mut w, &n), None);
    }

    /// The copy of an entry goes where the guest's notifier is and touches no other entry.
    #[test]
    fn a_copied_notifier_entry_is_the_hosts() {
        use crate::channel::GpuMem;
        use crate::fb::{FakeFb, Target};
        let (sys, _, _, path) = crate::msgq::tests::queue_fixture("notifier-copy");
        let mut fb = FakeFb::new(1 << 20);
        let mut gm = GpuMem { fb: &mut fb, sys: &sys };
        let mut n = [0u8; NOTIFIER_SIZE];
        for (i, b) in n.iter_mut().enumerate() {
            *b = i as u8 + 1;
        }
        for page in [Target::Fb(0x2000), Target::Sys(0x4008_0000)] {
            let at = |o: u64| match page {
                Target::Fb(pa) => Target::Fb(pa + o),
                Target::Sys(pa) => Target::Sys(pa + o),
                other => other,
            };
            assert!(gm.write(page, &[0xAA; 48]));
            assert!(write_notifier(&mut gm, at(16), &n));
            let mut got = [0u8; 48];
            assert!(gm.read(page, &mut got));
            assert_eq!((&got[..16], &got[16..32], &got[32..]), (&[0xAA; 16][..], &n[..], &[0xAA; 16][..]));
        }
        assert!(!write_notifier(&mut gm, Target::Fb(1 << 20), &n), "beyond the FB");
        std::fs::remove_file(path).ok();
    }
}
