// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The controls `nvidia-smi` and `nvidia-smi -q` make the guest kernel send to GSP
//! (docs/caraxes/phase5-rpcs.md §2, docs/caraxes/nvml.md). Decision D9: telemetry is
//! forwarded to the host card where the control is public and the layout is the same
//! on both sides (temperatures, power, clocks, pstate, utilization, fan, ECC, PCIe
//! link, throttle reasons, encoder/decoder samples); what has no public source is
//! synthesized with a label (SMC mode, NVLink); the identity stays device-owned
//! (name, FB size, UUID and chip-unique ids, PCI ids are never forwarded).
//!
//! Three routes reach this module:
//! - ROUTE_TO_PHYSICAL public controls with the guest user's handles
//!   (sdk/ctrl/ctrl2080/*.h, flags in src/nvidia/generated/g_subdevice_nvoc.c);
//! - "GSS legacy" controls (bit 0x8000, not 0xC000): the guest kernel forwards any
//!   such command opaquely (interface/deprecated/rmapi_gss_legacy_control.c:38-139),
//!   and so does the host kernel for the device's unprivileged host client. Only the
//!   commands the host's own `nvidia-smi -q` issues (matrix/traces/610.57.04/nvml.tsv)
//!   are forwarded, so the device never sends the host card a command a read-only
//!   query tool would not. Three of them have a params size that depends on the host
//!   driver (hostabi.rs `HostLayouts::legacy`): forwarded only when the guest's size is
//!   the running host's, NOT_SUPPORTED otherwise;
//! - kernel-served controls that issue an RPC of their own (phase5-rpcs.md K1-K5),
//!   on the guest kernel's internal handles.
//!
//! The dispatcher records the class of every guest object (`GSP_RM_ALLOC`), so a
//! control on a guest-allocated device goes to the host device, one on a subdevice to
//! the host subdevice, and one on a BINAPI object to the host client's BINAPI object.

use crate::chip::ChipData;
use crate::ctrl::{Answer, HostRm};
use crate::hostabi::{HostLayouts, HOST_SIZED_LEGACY};
// The control numbers, lists and layouts every guest ABI shares (src/ver/common.rs).
use crate::ver::common::{
    self as v, INDEX_FORWARD_TO_PHYSICAL, INFO_CHIP_UNIQUE_HI, INFO_CHIP_UNIQUE_LO,
    NV20_SUBDEVICE_0, NV_ERR_NOT_SUPPORTED, NV_OK, SMC_MODE_UNSUPPORTED,
};
use crate::ver::common::{BINAPI_SIZES, CMD_BUS_GET_INFO_V2, LEGACY_SIZES_620};
pub use crate::ver::common::{
    BINAPI, CMD_BINAPI_0108, CMD_DIAG_GPU_VERIFY_INFOROM, CMD_FB_GET_INFO_V2,
    CMD_GPU_GET_CHIP_DETAILS, CMD_GPU_GET_INFO_V2, CMD_INTERNAL_GPU_GET_SMC_MODE,
    CMD_NVLINK_GET_PLATFORM_INFO, CMD_THERMAL_SYSTEM_EXECUTE_V2,
    CMD_THERMAL_SYSTEM_EXECUTE_V2_PHYSICAL, FORWARD, GF100_SUBDEVICE_INFOROM, LEGACY,
    NV2081_BINAPI, NV20_SUBDEVICE_DIAG,
};

const NV_ERR_INVALID_ARGUMENT: u32 = 0x1F;
const NV_ERR_INSUFFICIENT_RESOURCES: u32 = 0x1A;

/// What the device owns about itself (docs/caraxes/identity-profile.md, decision D6).
#[derive(Clone, Debug)]
pub struct Profile {
    /// Guest-visible framebuffer (the profile's `fb_length`).
    pub fb_bytes: u64,
    /// The GID from the static info (`gidInfo`).
    pub gid: [u8; 16],
    /// PCI device id of the emulated function (config space).
    pub pci_device_id: u16,
    /// Size of the guest's BAR1.
    pub bar1_bytes: u64,
}

type Host<'a> = Option<&'a mut (dyn HostRm + 'static)>;

pub struct DeferredLegacy {
    pub ticket: crate::host_control::Ticket,
    pub cmd: u32,
    pub params: Vec<u8>,
    pub diagnostics: bool,
}

/// Called only after the dispatcher's earlier routes declined this control.
pub(crate) fn defer_legacy(
    service: &crate::host_control::Service,
    cmd: u32,
    params: &[u8],
    diagnostics: bool,
) -> Result<Option<DeferredLegacy>, String> {
    if !crate::host_control::eligible(cmd, params.len())
        || FORWARD.iter().any(|(c, _)| *c == cmd)
        || HOST_SIZED_LEGACY.contains(&cmd)
        || !LEGACY.iter().any(|(c, _, _)| *c == cmd)
    {
        return Ok(None);
    }
    let ticket = service.submit(NV20_SUBDEVICE_0, cmd, params.to_vec())?;
    Ok(Some(DeferredLegacy {
        ticket,
        cmd,
        params: params.to_vec(),
        diagnostics,
    }))
}

pub(crate) fn finish_legacy(
    cmd: u32,
    request: &[u8],
    params: Vec<u8>,
    status: u32,
    diagnostics: bool,
) -> Answer {
    let (_, size, name) = LEGACY
        .iter()
        .find(|(c, _, _)| *c == cmd)
        .expect("selected legacy control");
    let mut a = answer_with(
        status,
        params,
        "host (GSS legacy, forwarded opaquely; command and size from a native host trace)",
        format!("GSS legacy {name}: host status {status:#x}"),
    );
    if request.len() != *size {
        a.note.push_str(&format!(
            " (params {} bytes, host trace had {size})",
            request.len()
        ));
    }
    if diagnostics || status != NV_OK {
        a.note.push_str(&legacy_hashes(request, &a.params));
    }
    a
}

fn put32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn get32(b: &[u8], off: usize) -> u32 {
    b.get(off..off + 4)
        .map(|s| u32::from_le_bytes(s.try_into().unwrap()))
        .unwrap_or(0)
}

fn answer_with(status: u32, params: Vec<u8>, label: &'static str, note: String) -> Answer {
    Answer {
        status,
        params,
        label,
        note,
    }
}

/// Issue `cmd` on the host object for `class`; `None` without a host.
fn host_call(host: &mut Host<'_>, class: u32, cmd: u32, buf: &mut [u8]) -> Option<u32> {
    host.as_deref_mut().map(|h| h.control(class, cmd, buf))
}

/// Forward unchanged, or answer NOT_SUPPORTED without a host.
fn forward(
    host: &mut Host<'_>,
    class: u32,
    cmd: u32,
    params: &[u8],
    what: &str,
    label: &'static str,
) -> Answer {
    let mut b = params.to_vec();
    match host_call(host, class, cmd, &mut b) {
        Some(st) => answer_with(st, b, label, format!("{what}: host status {st:#x}")),
        None => answer_with(
            NV_ERR_NOT_SUPPORTED,
            params.to_vec(),
            "synthesized fallback (no host: NOT_SUPPORTED)",
            format!("{what}: no host"),
        ),
    }
}

/// The params sizes of the controls whose id alone has no public layout: what the host's
/// GSP-RM takes. The guest list's size is that of its driver; the firmware of the running host
/// can have another ([`LEGACY_SIZES_620`]) and says so itself.
fn opaque_sizes(cmd: u32) -> impl Iterator<Item = usize> {
    LEGACY
        .iter()
        .map(|&(c, size, _)| (c, size))
        .chain(BINAPI_SIZES.iter().copied())
        .chain(LEGACY_SIZES_620.iter().copied())
        .filter(move |&(c, _)| c == cmd)
        .map(|(_, size)| size)
}

/// The refusal of an opaque control whose params have none of the sizes its id is known
/// with: the host kernel passes the bytes on as they are, so the size is checked before they
/// leave the device. The host's firmware refuses such a request with the same status.
fn wrong_size(has_host: bool, cmd: u32, params: &[u8]) -> Option<Answer> {
    if !has_host || opaque_sizes(cmd).any(|size| size == params.len()) {
        return None;
    }
    let known: Vec<String> = opaque_sizes(cmd).map(|s| s.to_string()).collect();
    let note = format!("control {cmd:#x}: {} bytes of params, known with {}; not sent", params.len(), known.join(" or "));
    crate::guestlog::once("opaque control size", format_args!("{note} (said once)"));
    Some(answer_with(
        NV_ERR_INVALID_ARGUMENT,
        params.to_vec(),
        "refused (params size not the control's, as the host's GSP refuses it)",
        note,
    ))
}

/// The video session open and close of libnvidia-encode and libnvcuvid (no public layout;
/// 4 bytes, zero in every trace): the only opaque controls that change state on the host's
/// GSP. The sessions of all guests and of the host count in the same place, so the device
/// keeps this VM's: at most [`MAX_VIDEO_SESSIONS`] open, a close only for one of its own. What
/// a guest client leaves open (a program that was killed) is closed when the client is freed,
/// the rest at a reset and at the exit ([`close_video_sessions`]).
pub const VIDEO_SESSION_OPEN: u32 = 0x2080_8163;
pub const VIDEO_SESSION_CLOSE: u32 = 0x2080_8164;
/// Far above what the encoder opens: one session at a time in every trace.
pub const MAX_VIDEO_SESSIONS: usize = 64;

/// The sessions the guest has open: its client and their params.
pub type VideoSessions = Vec<(u32, [u8; 4])>;

/// The answer to a video session control, `None` for every other one.
pub fn video_session(
    host: Option<&mut Box<dyn HostRm>>,
    open: &mut VideoSessions,
    client: u32,
    cmd: u32,
    params: &[u8],
) -> Option<Answer> {
    if host.is_none() || !matches!(cmd, VIDEO_SESSION_OPEN | VIDEO_SESSION_CLOSE) {
        return None;
    }
    if let Some(a) = wrong_size(true, cmd, params) {
        return Some(a);
    }
    let session: [u8; 4] = params.try_into().ok()?;
    let at = open
        .iter()
        .rposition(|s| *s == (client, session))
        .or_else(|| open.iter().rposition(|(_, s)| *s == session));
    match (cmd, at) {
        (VIDEO_SESSION_OPEN, _) if open.len() >= MAX_VIDEO_SESSIONS => {
            crate::guestlog::once(
                "video sessions",
                format_args!("the guest has {} video sessions open; more are refused (said once)", open.len()),
            );
            return Some(answer_with(
                NV_ERR_INSUFFICIENT_RESOURCES,
                params.to_vec(),
                "refused (the VM's share of video sessions)",
                format!("video session open: {} open already", open.len()),
            ));
        }
        (VIDEO_SESSION_CLOSE, None) => {
            return Some(answer_with(
                NV_OK,
                params.to_vec(),
                "synthesized (no such session of this VM: nothing to close)",
                "video session close: none open; not sent".into(),
            ));
        }
        _ => {}
    }
    let mut host: Host<'_> = host.map(|b| b.as_mut());
    let what = if cmd == VIDEO_SESSION_OPEN { "open" } else { "close" };
    let mut a = forward(
        &mut host,
        NV20_SUBDEVICE_0,
        cmd,
        params,
        &format!("GSS legacy gpu {:#x} (video session {what})", cmd & 0xFF),
        "host (GSS legacy, forwarded opaquely; command and size from a native host trace)",
    );
    if a.status == NV_OK {
        match at {
            Some(i) if cmd == VIDEO_SESSION_CLOSE => {
                open.remove(i);
            }
            _ => open.push((client, session)),
        }
        a.note.push_str(&format!("; {} open", open.len()));
    }
    Some(a)
}

/// Close what guest client `client` (`None`: any) left open; returns how many.
pub fn close_video_sessions(
    host: Option<&mut Box<dyn HostRm>>,
    open: &mut VideoSessions,
    client: Option<u32>,
) -> usize {
    let (left, kept): (VideoSessions, VideoSessions) =
        std::mem::take(open).into_iter().partition(|(c, _)| client.is_none_or(|x| x == *c));
    *open = kept;
    if let Some(host) = host {
        for (_, mut session) in left.iter().copied() {
            host.control(NV20_SUBDEVICE_0, VIDEO_SESSION_CLOSE, &mut session);
        }
    }
    left.len()
}

/// Opcodes of a THERMAL_SYSTEM_EXECUTE_V2-shaped request (layout in src/ver).
fn thermal_opcodes(p: &[u8]) -> String {
    let count = (get32(p, v::THERMAL_INSN_COUNT) as usize).min(v::THERMAL_MAX_INSNS);
    let ops: Vec<String> = (0..count)
        .map(|i| {
            format!(
                "{:#x}",
                get32(
                    p,
                    v::THERMAL_INSNS + v::THERMAL_INSN_STRIDE * i + v::THERMAL_INSN_OPCODE
                )
            )
        })
        .collect();
    format!(
        "api {}.{} insn size {} ops [{}]",
        get32(p, v::THERMAL_API_VERSION),
        get32(p, v::THERMAL_API_REVISION),
        get32(p, v::THERMAL_INSN_SIZE),
        ops.join(" ")
    )
}

/// Answer an nvidia-smi control, or `None` if `cmd` is not one of them.
/// `class` is the class of the guest object the control names.
pub fn answer(
    chip: &'static ChipData,
    cmd: u32,
    class: u32,
    params: &[u8],
    host: Option<&mut Box<dyn HostRm>>,
    profile: &Profile,
) -> Option<Answer> {
    answer_with_diagnostics(chip, cmd, class, params, host, profile, true)
}

/// The dispatcher can omit successful legacy trace fingerprints when there is no sink.
/// Failure notes, host calls and reply bytes remain unchanged.
pub(crate) fn answer_with_diagnostics(
    chip: &'static ChipData,
    cmd: u32,
    class: u32,
    params: &[u8],
    host: Option<&mut Box<dyn HostRm>>,
    profile: &Profile,
    diagnostics: bool,
) -> Option<Answer> {
    let n = params.len();
    let mut host: Host<'_> = host.map(|b| b.as_mut());
    let host = &mut host;

    if let Some((_, name)) = FORWARD.iter().find(|(c, _)| *c == cmd) {
        // The host object the id addresses (NV0080 the device, NV2080 the subdevice); a
        // row of any other class is never sent (public.rs guard test).
        let Some(target) = crate::hostrm::class_of_control(cmd) else {
            return Some(answer_with(
                NV_ERR_NOT_SUPPORTED,
                params.to_vec(),
                "refused (no host object for this control's class)",
                format!("{name}: not forwarded"),
            ));
        };
        return Some(forward(
            host,
            target,
            cmd,
            params,
            name,
            "host (forwarded as-is, public control)",
        ));
    }
    if HOST_SIZED_LEGACY.contains(&cmd) {
        let mut a = host_sized_legacy(host, crate::hostabi::current(), cmd, params);
        if diagnostics || a.status != NV_OK {
            a.note.push_str(&legacy_hashes(params, &a.params));
        }
        return Some(a);
    }
    if let Some((_, size, name)) = LEGACY.iter().find(|(c, _, _)| *c == cmd) {
        if let Some(a) = wrong_size(host.is_some(), cmd, params) {
            return Some(a);
        }
        let mut a = forward(
            host,
            NV20_SUBDEVICE_0,
            cmd,
            params,
            &format!("GSS legacy {name}"),
            "host (GSS legacy, forwarded opaquely; command and size from a native host trace)",
        );
        if n != *size {
            a.note
                .push_str(&format!(" (params {n} bytes, host trace had {size})"));
        }
        if diagnostics || a.status != NV_OK {
            a.note.push_str(&legacy_hashes(params, &a.params));
        }
        return Some(a);
    }
    if cmd >> 16 == GF100_SUBDEVICE_INFOROM {
        // BBX_GET_TIME_DATA / BBX_GET_LAST_FLUSH_TIME: the host card has no BBX and
        // answered 0x56 in the trace; the device has no InfoROM object on the host.
        return Some(answer_with(
            NV_ERR_NOT_SUPPORTED,
            params.to_vec(),
            "synthesized (NOT_SUPPORTED, as the host card answers; no BBX)",
            format!("inforom {cmd:#x}: not supported"),
        ));
    }

    let a = match cmd {
        CMD_GPU_GET_INFO_V2 => get_info_v2(host, params, profile),
        CMD_INTERNAL_GPU_GET_SMC_MODE if !chip.gr.mig => {
            // K2 (subdevice_ctrl_gpu_kernel.c:255-289): {smcMode}. The chip has no MIG.
            let mut b = vec![0u8; n];
            if n >= 4 {
                put32(&mut b, 0, SMC_MODE_UNSUPPORTED);
            }
            answer_with(NV_OK, b, &chip.gr.smc_label, "smc mode: unsupported".into())
        }
        CMD_THERMAL_SYSTEM_EXECUTE_V2_PHYSICAL => {
            // K5: the physical half of THERMAL_SYSTEM_EXECUTE_V2; same params struct
            // (message id 0x13 in both, ctrl2080thermal.h:135-137). Sent as the public
            // control so the host kernel validates it before its own GSP sees it.
            let ops = thermal_opcodes(params);
            let mut a = forward(
                host,
                NV20_SUBDEVICE_0,
                CMD_THERMAL_SYSTEM_EXECUTE_V2,
                params,
                "thermal system execute v2",
                "host (THERMAL_SYSTEM_EXECUTE_V2 0x20800513, same layout)",
            );
            a.note.push_str(&format!(
                "; {ops}; {} instructions succeeded",
                get32(&a.params, v::THERMAL_SUCCESSFUL_INSNS)
            ));
            a
        }
        CMD_GPU_GET_CHIP_DETAILS => {
            // ctrl2080gpu.h:4289-4294: pciDevId @0, chipSku[4] @4, chipMajor @8, chipMinor @12.
            // The SKU and revision are the host chip's; the PCI id is the device's own.
            let mut a = forward(
                host,
                NV20_SUBDEVICE_0,
                cmd,
                params,
                "chip details",
                "host (GET_CHIP_DETAILS: SKU, major, minor) + card (pciDevId from config space)",
            );
            if a.status == NV_OK && n >= v::CHIP_DETAILS_PCI_DEV_ID + 4 {
                put32(
                    &mut a.params,
                    v::CHIP_DETAILS_PCI_DEV_ID,
                    profile.pci_device_id as u32,
                );
            }
            a
        }
        CMD_NVLINK_GET_PLATFORM_INFO => {
            // ctrl2080nvlink.h:2676-2686: GUIDs and slot numbers; the host returns zeros.
            answer_with(
                NV_OK,
                vec![0u8; n],
                "synthesized (no NVLink platform: zeros, as the host card answers)",
                "nvlink platform info: zeros".into(),
            )
        }
        CMD_FB_GET_INFO_V2 => fb_get_info_v2(host, params, profile),
        CMD_BUS_GET_INFO_V2 => bus_get_info_v2(host, params),
        _ if class == NV2081_BINAPI && BINAPI.contains(&cmd) => wrong_size(host.is_some(), cmd, params).unwrap_or_else(|| forward(
            host,
            NV2081_BINAPI,
            cmd,
            params,
            &format!("binapi {cmd:#x}"),
            "host (BINAPI object of the host client, forwarded opaquely)",
        )),
        CMD_DIAG_GPU_VERIFY_INFOROM if class == NV20_SUBDEVICE_DIAG => {
            // ctrl208fgpu.h:139-147: {result, checksum}. A diagnostic class the device
            // does not open on the host; GeForce boards have no InfoROM checksum to verify.
            answer_with(
                NV_ERR_NOT_SUPPORTED,
                vec![0u8; n],
                "synthesized (NOT_SUPPORTED: no InfoROM verification, diag class not forwarded)",
                "diag verify inforom: not supported".into(),
            )
        }
        _ => return None,
    };
    Some(a)
}

/// FNV-1a over `b`: the request and reply fingerprints of a GSS-legacy forward in the
/// trace, used to compare sampled legacy requests and answers across calls, processes
/// and load (docs/vfio/gsp-transport-classes.md §12 question 1).
pub fn fnv64(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &x| {
        (h ^ u64::from(x)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn legacy_hashes(req: &[u8], reply: &[u8]) -> String {
    format!("; req {:016x} reply {:016x}", fnv64(req), fnv64(reply))
}

/// `RMCTRL_FLAGS_NON_PRIVILEGED` and `RMCTRL_FLAGS_CACHEABLE` (control.h:205, :257 in both
/// 610.57.04 and 615.71.09).
pub const RMCTRL_FLAGS_NON_PRIVILEGED: u32 = 0x0000_0008;
pub const RMCTRL_FLAGS_CACHEABLE: u32 = 0x0000_0400;

/// Experimental GSS-legacy cache candidates from trace fingerprints (`fnv64`) of the
/// 610 guest on the 615.71.09 host
/// (caraxes/runs/rpc-path-2026-09-25/cache-before-610, legacy-forwards.txt): one request
/// and one answer, NV_OK, over 20 `nvidia-smi -q` before and after a CUDA gate, a
/// 20-sample dmon and the NVML gate, from nvidia-smi, NVML and libcuda alike. This
/// sampling does not establish input independence for future requests or other guest
/// versions: the guest cache uses GPU and command only, bypassing later RPCs. The
/// option remains off by default. Only table-sized replies (at least 64 bytes). Excluded,
/// though identical there: the small replies (perf 0x14, 0x60, 0x6e, 0x80, 0x84, clk
/// 0x01, 0x09, gpu 0x62; 1 to 52 bytes), which could be a live value that only held
/// still at the states sampled. Never: the commands whose answer changed (clk 0x04,
/// 0x64, thermal 0x2f, 0x46, perf 0x26, 0x81, 0x97, 0xa8: telemetry or input-keyed) and
/// every failing one (the guest caches only NV_OK).
/// GPU 0x59 (0x20808159) is also excluded: the C144 Windows archive has 14 successful
/// calls with 14 distinct request and reply fingerprints. Their semantic significance
/// is unknown, so serving the first answer to every request is not established safe.
pub const LEGACY_CACHEABLE: &[u32] = &[
    0x2080_852A, // thermal 0x2a, 1784
    0x2080_852C, // thermal 0x2c, 1440
    0x2080_852E, // thermal 0x2e, 1432 (output only)
    0x2080_8542, // thermal 0x42, 504
    0x2080_9019, // clk 0x19, 12336
    0x2080_A079, // perf 0x79, 83972 (25 ms per host call)
    0x2080_A0A4, // perf 0xa4, 67396
    0x2080_A0A7, // perf 0xa7, 17676
    0x2080_A612, // pmgr 0x12, 54352
];

/// The experimental switch that turns the CACHEABLE reply flag on
/// (`CARAXES_LEGACY_CACHEABLE=1`); off by default, where every GSS-legacy reply carries
/// rmctrlFlags 0 as before. Disabling it does not invalidate an existing guest cache;
/// qualification and rollback require a fresh guest boot.
pub const LEGACY_CACHEABLE_ENV: &str = "CARAXES_LEGACY_CACHEABLE";

/// Whether the CACHEABLE reply flag is switched on (`CARAXES_LEGACY_CACHEABLE=1`; off by
/// default).
pub fn legacy_cacheable_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var(LEGACY_CACHEABLE_ENV).is_ok_and(|v| v.trim() == "1"))
}

/// The `rmctrlFlags` of the reply to GSS-legacy control `cmd` answered with `status`.
///
/// The guest kernel caches a GSS-legacy answer when the reply's flags are cacheable and
/// not by input, the access right is 0 and the control succeeded
/// (`rpcRmApiControl_GSP`, src/nvidia/src/kernel/vgpu/rpc.c:10894-10905 of 615.71.09,
/// :10898-10909 of 610.57.04), keyed by GPU and command only, without the request
/// (`_rmapiControlCacheSet`, rmapi_cache.c:481-535; get :407-472, the same file in both
/// versions). A later call, whatever its input, then gets the first answer
/// (rpc.c:10762-10775 of 615), after `rmControlValidateClientPrivilegeAccess`
/// (rmapi/control.c:678-716) checks the stored flags: without NON_PRIVILEGED a user
/// process would fail the check and the cache would never serve it. So: CACHEABLE |
/// NON_PRIVILEGED (the `_LEGACY_NON_PRIVILEGED` categories, ctrl2080base.h) for the
/// measured candidates on NV_OK when the experimental switch is on, 0 otherwise (the
/// value the device sent before).
pub fn legacy_reply_flags(cmd: u32, status: u32) -> u32 {
    legacy_reply_flags_with(cmd, status, legacy_cacheable_enabled())
}

/// [`legacy_reply_flags`] with the switch given.
pub fn legacy_reply_flags_with(cmd: u32, status: u32, enabled: bool) -> u32 {
    if status == NV_OK && enabled && LEGACY_CACHEABLE.contains(&cmd) {
        RMCTRL_FLAGS_CACHEABLE | RMCTRL_FLAGS_NON_PRIVILEGED
    } else {
        0
    }
}

/// A GSS legacy control whose params size depends on the host driver (`hl.legacy`).
/// No open header of either version defines these layouts (matrix/catalog-610.57.04.md:384,
/// :419), so a guest buffer of another size cannot be translated field by field: it is
/// answered NOT_SUPPORTED and not sent (the host would refuse it with 0x1f, as the 610
/// host did for the 615 guest: caraxes/runs/transport-615-2026-09-24/boot/
/// device-events.txt:735, :1151). What the guest loses is that reading (nvidia-smi shows
/// N/A: power draw for pmgr 0x18); docs/caraxes/cutover-615.md (d).
fn host_sized_legacy(host: &mut Host<'_>, hl: &HostLayouts, cmd: u32, params: &[u8]) -> Answer {
    let n = params.len();
    match hl.legacy_size(cmd) {
        Some((size, name)) if size == n => forward(
            host,
            NV20_SUBDEVICE_0,
            cmd,
            params,
            &format!("GSS legacy {name} ({n} bytes, host {})", hl.driver()),
            "host (GSS legacy, forwarded opaquely; the running host driver's size)",
        ),
        Some((size, name)) => answer_with(
            NV_ERR_NOT_SUPPORTED,
            params.to_vec(),
            "synthesized (NOT_SUPPORTED: GSS legacy params differ between guest and host driver, no layout to translate)",
            format!(
                "GSS legacy {name}: guest params {n} bytes, host {} takes {size}; not sent",
                hl.driver()
            ),
        ),
        None => answer_with(
            NV_ERR_NOT_SUPPORTED,
            params.to_vec(),
            "synthesized (NOT_SUPPORTED: no such GSS legacy control measured for the host driver)",
            format!(
                "GSS legacy {cmd:#x} ({n} bytes): not in host {}'s own nvidia-smi; not sent",
                hl.driver()
            ),
        ),
    }
}

/// `NV2080_CTRL_GPU_INFO_INDEX_*` (ctrl2080gpu.h:69-78): the fused id of the chip.
const GPU_INFO_ECID_LO32: u32 = 0x01;
const GPU_INFO_ECID_HI32: u32 = 0x02;

/// The GPU info indices whose answer is the card's: properties of the chip model, none that
/// tells one card from another or what the host does. The guest kernels answer nearly all of
/// them themselves; 0x11 is the one they were seen to leave to the GSP.
const GPU_INFO_FROM_HOST: &[u32] = &[
    0x04, 0x11, 0x12, 0x13, 0x1F, 0x22, 0x25, 0x27, 0x28, 0x29, 0x2A, 0x2B, 0x2C, 0x2D, 0x2F, 0x30,
    0x31, 0x34, 0x35, 0x36, 0x37, 0x3A, 0x3B, 0x3C, 0x3D, 0x3F, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46,
    0x47, 0x48,
];

/// K1: `GPU_GET_INFO_V2` with the indices the guest kernel could not serve marked by
/// bit 31 (subdevice_ctrl_gpu_kernel.c:600-635). Layout: gpuInfoListSize @0, entries
/// {index u32, data u32} @4. Unmarked entries are the kernel's own and stay as sent.
fn get_info_v2(host: &mut Host<'_>, params: &[u8], profile: &Profile) -> Answer {
    let n = params.len();
    let mut b = params.to_vec();
    let count = (get32(params, 0) as usize).min(n.saturating_sub(v::INFO_LIST) / 8);
    let mut to_host: Vec<(usize, u32)> = Vec::new();
    let mut own = Vec::new();
    for i in 0..count {
        let o = v::INFO_LIST + 8 * i;
        let index = get32(&b, o);
        if index & INDEX_FORWARD_TO_PHYSICAL == 0 {
            continue;
        }
        put32(&mut b, o, index & !INDEX_FORWARD_TO_PHYSICAL);
        // The host reads the index from bits 23:0 (`NV2080_CTRL_GPU_INFO_INDEX_INDEX`).
        let idx = index & 0x00FF_FFFF;
        let gid = |k: usize| u32::from_le_bytes(profile.gid[k..k + 4].try_into().unwrap());
        let data = match idx {
            INFO_CHIP_UNIQUE_LO => gid(0),
            INFO_CHIP_UNIQUE_HI => gid(4),
            GPU_INFO_ECID_LO32 => gid(8),
            GPU_INFO_ECID_HI32 => gid(12),
            _ if GPU_INFO_FROM_HOST.contains(&idx) => {
                to_host.push((o, idx));
                continue;
            }
            // The rest of the ECID, the host's uptime, and what no driver was seen to ask.
            _ => 0,
        };
        put32(&mut b, o + 4, data);
        own.push(format!("{idx:#x}"));
    }
    let mut status = NV_OK;
    let mut hostnote = String::new();
    if !to_host.is_empty() {
        let mut q = vec![0u8; n];
        put32(&mut q, 0, to_host.len() as u32);
        for (k, (_, idx)) in to_host.iter().enumerate() {
            put32(&mut q, v::INFO_LIST + 8 * k, *idx);
        }
        match host_call(host, NV20_SUBDEVICE_0, CMD_GPU_GET_INFO_V2, &mut q) {
            Some(NV_OK) => {
                for (k, (o, _)) in to_host.iter().enumerate() {
                    put32(&mut b, o + 4, get32(&q, v::INFO_LIST + 8 * k + 4));
                }
            }
            Some(st) => status = st,
            None => {}
        }
        let idxs: Vec<String> = to_host.iter().map(|(_, i)| format!("{i:#x}")).collect();
        hostnote = format!("host [{}] status {status:#x}", idxs.join(" "));
    }
    let label = match (to_host.is_empty(), own.is_empty()) {
        (true, false) => "profile (chip-unique indices from the device GID, others 0)",
        (false, true) => "host (GPU_GET_INFO_V2, marked indices)",
        (false, false) => {
            "host (GPU_GET_INFO_V2, marked indices) + profile (chip-unique indices from the device GID, others 0)"
        }
        (true, true) => "guest (nothing marked for the physical side; echo)",
    };
    answer_with(
        status,
        b,
        label,
        format!(
            "gpu info v2: {count} entries; {hostnote}; own [{}]",
            own.join(" ")
        ),
    )
}

/// Where the answer to one index of an info list comes from.
enum Info {
    /// The host's: a property of the card's model or of its link.
    Host,
    Own(u32),
}

/// An info list `{count u32, {index u32, data u32}[]}` answered index by index: only the
/// indices `source` leaves to the host are sent, in a list of their own.
fn info_list(
    host: &mut Host<'_>,
    cmd: u32,
    params: &[u8],
    what: &str,
    label: &'static str,
    source: impl Fn(u32) -> Info,
) -> Answer {
    let count = get32(params, 0) as usize;
    if params.len() < 4 || count > (params.len() - 4) / 8 {
        return answer_with(
            NV_ERR_INVALID_ARGUMENT,
            params.to_vec(),
            "refused (more entries than the params hold, as RM refuses it)",
            format!("{what}: {count} entries in {} bytes", params.len()),
        );
    }
    let mut b = params.to_vec();
    let mut q = vec![0u8; params.len()];
    let mut sent = Vec::new();
    let mut own = Vec::new();
    for i in 0..count {
        let o = 4 + 8 * i;
        let index = get32(params, o);
        match source(index) {
            Info::Host => {
                put32(&mut q, 4 + 8 * sent.len(), index);
                sent.push(o);
            }
            Info::Own(data) => {
                put32(&mut b, o + 4, data);
                own.push(format!("{index:#x}"));
            }
        }
    }
    put32(&mut q, 0, sent.len() as u32);
    // Without a host the whole list is left to the recorded answers (recorded.rs).
    let mut a = if sent.is_empty() && host.is_some() {
        answer_with(NV_OK, b, label, format!("{what}: not sent"))
    } else {
        let mut a = forward(host, NV20_SUBDEVICE_0, cmd, &q, what, label);
        if a.status != NV_OK {
            a.params = params.to_vec();
            return a;
        }
        for (k, o) in sent.iter().enumerate() {
            put32(&mut b, o + 4, get32(&a.params, 8 + 8 * k));
        }
        a.params = b;
        a
    };
    if !own.is_empty() {
        a.note.push_str(&format!("; own [{}]", own.join(" ")));
    }
    a
}

/// `FB_GET_INFO_V2` (0x20801303): the guest kernel serves the sizes itself and leaves the
/// card's configuration to the GSP (kern_mem_sys_ctrl.c:140-930); should another index reach
/// the device, it is answered for the guest's own FB and BAR1 (identity-profile.md, the v1
/// `rewrite_fb_info` rule in vhost-user-nvrm/src/vram.rs), so that no figure of the host's
/// heap leaves the host. Layout (ctrl2080fb.h:492-496): fbInfoListSize @0, entries
/// {index u32, data u32} @4, KiB.
fn fb_get_info_v2(host: &mut Host<'_>, params: &[u8], profile: &Profile) -> Answer {
    let kib = |bytes: u64| (bytes / 1024).min(u32::MAX as u64) as u32;
    let mut a = info_list(
        host,
        CMD_FB_GET_INFO_V2,
        params,
        "fb info v2",
        "host (FB_GET_INFO_V2, the card's configuration) + profile (sizes of the guest's FB and BAR1)",
        |index| match index {
            // The size indices (src/ver). The guest's heap is its own, so the device reports
            // it whole; the largest free region is the heap too.
            _ if v::FB_INFO_SIZE_INDICES.contains(&index) => Info::Own(kib(profile.fb_bytes)),
            v::FB_INFO_LARGEST_FREE_REGION_SIZE_KB => Info::Own(kib(profile.fb_bytes)),
            FB_INFO_BAR1_SIZE | FB_INFO_BAR1_AVAIL_SIZE | FB_INFO_BAR1_MAX_CONTIGUOUS => {
                Info::Own(kib(profile.bar1_bytes))
            }
            _ if FB_INFO_FROM_HOST.contains(&index) => Info::Host,
            // Heap bases, reclaimable and offlined host memory, and what is no index.
            _ => Info::Own(0),
        },
    );
    if a.status == NV_OK {
        a.note.push_str(&format!("; guest FB {} MiB", profile.fb_bytes >> 20));
    }
    a
}

/// `NV2080_CTRL_FB_INFO_INDEX_BAR1_*` (ctrl2080fb.h:323, :351, :353), in KiB.
const FB_INFO_BAR1_SIZE: u32 = 0x05;
const FB_INFO_BAR1_AVAIL_SIZE: u32 = 0x1D;
const FB_INFO_BAR1_MAX_CONTIGUOUS: u32 = 0x1F;

/// The FB info indices whose answer is the card's configuration (ctrl2080fb.h:318-392):
/// partitions, FBPs, LTCs, L2, RAM type and width, the P2P mailbox, the compression size and
/// mode (compression.rs adjusts these two), ECC and NUMA facts. No index that moves with what
/// the host allocates.
const FB_INFO_FROM_HOST: &[u32] = &[
    0x00, 0x01, 0x02, 0x03, 0x04, 0x06, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F, 0x10, 0x14, 0x15, 0x17, 0x18,
    0x19, 0x1A, 0x1B, 0x1C, 0x21, 0x22, 0x23, 0x24, 0x25, 0x28, 0x29, 0x2A, 0x2B, 0x2F, 0x30, 0x31,
    0x32, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x43,
];

/// `BUS_GET_INFO_V2` (0x20801823): the link's capabilities, state and error counts are the
/// card's. Not the host's: its PCI address (`BUS_NUMBER`, `DEVICE_NUMBER`, `DOMAIN_NUMBER`: 0,
/// as recorded.rs answers; the guest kernel knows its own and does not ask), and the eight
/// `*_CLEAR` indices (ctrl2080bus.h:365-376), which would clear the counters of the link the
/// whole host uses: answered 0, as the card answers them.
fn bus_get_info_v2(host: &mut Host<'_>, params: &[u8]) -> Answer {
    info_list(
        host,
        CMD_BUS_GET_INFO_V2,
        params,
        "BUS_GET_INFO_V2",
        "host (BUS_GET_INFO_V2, link state) + card (no host PCI address, no counter cleared)",
        |index| match index {
            0x00..=0x0E | 0x11..=0x1F | 0x24..=0x27 | 0x2D..=0x33 => Info::Host,
            _ => Info::Own(0),
        },
    )
}

/// The OEM board information without what tells one board from another: the serial number,
/// the part numbers and the memory's date code (`NV2080_CTRL_GPU_GET_OEM_BOARD_INFO_PARAMS`,
/// ctrl2080gpu.h:1579-1591). The marketing name and the board's type stay.
pub fn anonymous_board_info(b: &mut [u8]) {
    // buildDate, marketingName, serialNumber @28, memoryManufacturer @44, memoryPartID @45,
    // memoryDateCode @65, productPartNumber @71, boardRevision @91, boardType @94,
    // board699PartNumber @95, board965PartNumber @115.
    let n = b.len();
    for r in [0..4, 28..44, 65..91, 95..135] {
        b[r.start.min(n)..r.end.min(n)].fill(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// The reply flags the guest kernel caches by (rpc.c:10899-10905 of 615): CACHEABLE |
    /// NON_PRIVILEGED only for the measured GSS-legacy candidates and only on NV_OK; every
    /// entry is a GSS-legacy command of the forwarded list with a table-sized reply, and
    /// never a command whose answer was seen to change.
    #[test]
    fn cacheable_reply_flags_only_for_measured_candidates() {
        assert_eq!(legacy_reply_flags_with(0x2080_A079, NV_OK, true), 0x408);
        assert_eq!(legacy_reply_flags_with(0x2080_A079, NV_OK, false), 0, "off by default");
        assert_eq!(legacy_reply_flags_with(0x2080_A079, NV_ERR_NOT_SUPPORTED, true), 0);
        for telemetry in [0x2080_9004, 0x2080_9064, 0x2080_852F, 0x2080_8546, 0x2080_A081, 0x2080_A097, 0x2080_A0A8, 0x2080_A026] {
            assert_eq!(legacy_reply_flags_with(telemetry, NV_OK, true), 0, "{telemetry:#x}");
        }
        for &c in LEGACY_CACHEABLE {
            assert_ne!(c & v::CMD_GSS_LEGACY_BIT, 0, "{c:#x} is GSS legacy (IsGssLegacyCall)");
            let (_, size, _) = LEGACY.iter().find(|(l, _, _)| *l == c).expect("forwarded");
            assert!(*size >= 64, "{c:#x}: a table, not a value");
        }
        // Not by input (rpc.c:10902 refuses those), no access right, no privilege check
        // that a user process would fail (rmapi/control.c:678-716).
        let f = RMCTRL_FLAGS_CACHEABLE | RMCTRL_FLAGS_NON_PRIVILEGED;
        assert_eq!(f & 0x0002_0000, 0);
        assert_eq!(fnv64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv64(b"a"), 0xaf63_dc4c_8601_ec8c);
    }

    /// C144 Windows observed varying request and reply fingerprints for GPU 0x59.
    /// Keep normal forwarding, but never promise input-independent guest caching.
    #[test]
    fn gpu_8159_is_forwarded_without_guest_cache_flags() {
        assert!(LEGACY.iter().any(|(cmd, _, _)| *cmd == 0x2080_8159));
        assert_eq!(legacy_reply_flags_with(0x2080_8159, NV_OK, true), 0);
    }
    use crate::ver::common::NV01_DEVICE_0;

    fn chip() -> &'static ChipData {
        crate::fixture::rtx2070().chip.data()
    }

    fn size_of<T>() -> usize {
        std::mem::size_of::<T>()
    }

    /// Fingerprints are trace-only: successful forwarding and cache flags are identical
    /// without them, while failed forwards retain their complete diagnostic note.
    #[test]
    fn legacy_diagnostics_preserve_forwarding_and_failures() {
        struct LegacyHost {
            status: u32,
        }
        impl HostRm for LegacyHost {
            fn control(&mut self, class: u32, cmd: u32, p: &mut [u8]) -> u32 {
                assert_eq!(class, NV20_SUBDEVICE_0);
                assert!(matches!(cmd, 0x2080_A612 | 0x2080_A613));
                p[0] = 0x55;
                self.status
            }
        }
        for cmd in [0x2080_A612, 0x2080_A613] {
            let size = LEGACY.iter().find(|(c, _, _)| *c == cmd).unwrap().1;
            for status in [NV_OK, 0x57] {
                let mut answers = Vec::new();
                for diagnostics in [true, false] {
                    let mut host: Box<dyn HostRm> = Box::new(LegacyHost { status });
                    answers.push(
                        answer_with_diagnostics(
                            chip(),
                            cmd,
                            NV20_SUBDEVICE_0,
                            &vec![0x33; size],
                            Some(&mut host),
                            &profile(),
                            diagnostics,
                        )
                        .unwrap(),
                    );
                }
                let (on, off) = (&answers[0], &answers[1]);
                assert_eq!(
                    (&on.params, on.status, on.label),
                    (&off.params, off.status, off.label)
                );
                assert_eq!(off.params[0], 0x55, "the host still ran");
                for cache in [true, false] {
                    assert_eq!(
                        legacy_reply_flags_with(cmd, on.status, cache),
                        legacy_reply_flags_with(cmd, off.status, cache)
                    );
                }
                if status == NV_OK {
                    assert_eq!(
                        on.note,
                        format!("{}{}", off.note, legacy_hashes(&vec![0x33; size], &off.params))
                    );
                } else {
                    assert_eq!(on.note, off.note, "failed forward diagnostics retained");
                }
            }
        }
    }

    #[test]
    fn layouts_match_the_bindings() {
        assert_eq!(
            size_of::<nvrm_sys::v610::NV2080_CTRL_GPU_GET_INFO_V2_PARAMS>(),
            580
        );
        assert_eq!(
            size_of::<nvrm_sys::NV2080_CTRL_GPU_GET_CHIP_DETAILS_PARAMS>(),
            16
        );
        assert_eq!(
            size_of::<nvrm_sys::NV2080_CTRL_INTERNAL_GPU_GET_SMC_MODE_PARAMS>(),
            4
        );
        assert_eq!(
            size_of::<nvrm_sys::v610::NV2080_CTRL_NVLINK_GET_PLATFORM_INFO_PARAMS>(),
            39
        );
        assert_eq!(
            size_of::<nvrm_sys::NV2080_CTRL_FB_GET_INFO_V2_PARAMS>(),
            1028
        );
    }

    /// Records what reaches the host and answers recognisably.
    #[derive(Default)]
    struct FakeHost {
        seen: std::sync::Arc<std::sync::Mutex<Vec<(u32, u32)>>>,
    }

    impl HostRm for FakeHost {
        fn control(&mut self, class: u32, cmd: u32, p: &mut [u8]) -> u32 {
            self.seen.lock().unwrap().push((class, cmd));
            match cmd {
                CMD_GPU_GET_INFO_V2 => {
                    for i in 0..get32(p, 0) as usize {
                        assert_eq!(get32(p, 4 + 8 * i) & INDEX_FORWARD_TO_PHYSICAL, 0);
                        put32(p, 8 + 8 * i, 0x100 + get32(p, 4 + 8 * i));
                    }
                    NV_OK
                }
                CMD_GPU_GET_CHIP_DETAILS => {
                    put32(p, 0, 0xBEEF);
                    put32(p, 8, 10);
                    NV_OK
                }
                CMD_FB_GET_INFO_V2 => {
                    for i in 0..get32(p, 0) as usize {
                        put32(p, 8 + 8 * i, 8 << 20);
                    }
                    NV_OK
                }
                CMD_THERMAL_SYSTEM_EXECUTE_V2 => {
                    put32(p, 16, 2);
                    NV_OK
                }
                _ => 0x57,
            }
        }
    }

    fn profile() -> Profile {
        let mut gid = [0u8; 16];
        gid[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        Profile {
            fb_bytes: 4 << 30,
            gid,
            pci_device_id: 0x1F02,
            bar1_bytes: 256 << 20,
        }
    }

    /// Answers every info list with a marker per index and keeps what it was asked.
    struct MarkerHost(std::sync::Arc<std::sync::Mutex<Vec<(u32, u32)>>>);
    const MARKER: u32 = 0xABCD_0000;

    impl HostRm for MarkerHost {
        fn control(&mut self, _: u32, cmd: u32, p: &mut [u8]) -> u32 {
            for i in 0..get32(p, 0) as usize {
                let index = get32(p, 4 + 8 * i);
                self.0.lock().unwrap().push((cmd, index));
                put32(p, 8 + 8 * i, MARKER | index & 0xFFFF);
            }
            NV_OK
        }
    }

    /// The answers of `cmd` (`size` bytes of params, `per` entries at a time) for `indices`,
    /// and the indices the host was asked for.
    fn info(cmd: u32, size: usize, indices: &[u32]) -> (BTreeMap<u32, u32>, Vec<u32>) {
        let seen: std::sync::Arc<std::sync::Mutex<Vec<(u32, u32)>>> = Default::default();
        let mut h: Box<dyn HostRm> = Box::new(MarkerHost(seen.clone()));
        let mut out = BTreeMap::new();
        for list in indices.chunks((size - 4) / 8) {
            let mut p = vec![0u8; size];
            put32(&mut p, 0, list.len() as u32);
            for (i, index) in list.iter().enumerate() {
                put32(&mut p, 4 + 8 * i, *index);
                put32(&mut p, 8 + 8 * i, 0x5555_5555);
            }
            let a = answer(chip(), cmd, NV20_SUBDEVICE_0, &p, Some(&mut h), &profile()).unwrap();
            assert_eq!((a.status, a.params.len()), (NV_OK, size), "{}", a.note);
            for (i, index) in list.iter().enumerate() {
                out.insert(*index, get32(&a.params, 8 + 8 * i));
            }
        }
        let asked = seen.lock().unwrap().iter().map(|(c, i)| { assert_eq!(*c, cmd); *i }).collect();
        (out, asked)
    }

    /// The GPU info indices: only the listed ones reach the host, without the type bits a
    /// guest can add, and the chip's ids are the device's.
    #[test]
    fn no_chip_id_of_the_host_in_gpu_info() {
        let marked: Vec<u32> = (0..0x60u32)
            .flat_map(|i| [0x8000_0000 | i, 0x8100_0000 | i, 0xF000_0000 | i])
            .collect();
        let (got, asked) = info(CMD_GPU_GET_INFO_V2, 580, &marked);
        assert!(asked.iter().all(|i| GPU_INFO_FROM_HOST.contains(i)), "{asked:x?}");
        for own in [0x01, 0x02, 0x1B, 0x1C, 0x23, 0x24, 0x49] {
            assert!(!GPU_INFO_FROM_HOST.contains(&own));
            for index in [0x8000_0000 | own, 0x8100_0000 | own] {
                assert_ne!(got[&index] & 0xFFFF_0000, MARKER, "{index:#x}");
            }
        }
        assert_eq!(got[&0x8000_0011], MARKER | 0x11);
        assert_eq!((got[&0x8000_0023], got[&0x8100_0023]), (0x0403_0201, 0x0403_0201));
        assert_eq!((got[&0x8000_0001], got[&0x8000_001B]), (0, 0), "the test's GID ends with zeros");
    }

    /// The FB info indices: the figures of the guest's own FB and BAR1, never the host's heap.
    #[test]
    fn no_host_heap_figure_in_fb_info() {
        let (got, asked) = info(CMD_FB_GET_INFO_V2, 1028, &(0..0x80).collect::<Vec<u32>>());
        let (fb, bar1) = (4 << 20, 256 << 10);
        for (index, own) in [
            (0x05, bar1), (0x07, fb), (0x08, fb), (0x09, fb), (0x0A, fb), (0x11, 0), (0x12, fb),
            (0x13, 0), (0x16, fb), (0x1D, bar1), (0x1E, 0), (0x1F, bar1), (0x20, fb), (0x26, 0),
            (0x27, 0), (0x33, 0), (0x34, 0), (0x44, 0), (0x45, 0), (0x7F, 0),
        ] {
            assert_eq!(got[&index], own, "{index:#x}");
            assert!(!asked.contains(&index), "{index:#x} went to the host");
        }
        // The list every Linux guest sends at its start is the card's, all of it.
        for index in [
            0x01, 0x02, 0x04, 0x0B, 0x0C, 0x0D, 0x14, 0x19, 0x1A, 0x1B, 0x1C, 0x21, 0x22, 0x23, 0x25,
            0x2B, 0x35, 0x37, 0x38, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x43,
        ] {
            assert_eq!(got[&index], MARKER | index, "{index:#x}");
        }
    }

    /// The bus info indices: no PCI address of the host, and no counter of its link cleared.
    #[test]
    fn bus_info_reads_the_link_and_nothing_else() {
        let (got, asked) = info(CMD_BUS_GET_INFO_V2, 420, &(0..0x60).collect::<Vec<u32>>());
        let own = |i: u32| matches!(i, 0x0F | 0x10 | 0x2C | 0x20..=0x23 | 0x28..=0x2B | 0x34..);
        for (index, data) in got {
            assert_eq!(asked.contains(&index), !own(index), "{index:#x}");
            assert_eq!(data, if own(index) { 0 } else { MARKER | index }, "{index:#x}");
        }
    }

    /// A list longer than its params is refused; without a host the recorded answers take over.
    #[test]
    fn an_info_list_past_its_params_is_refused() {
        let seen: std::sync::Arc<std::sync::Mutex<Vec<(u32, u32)>>> = Default::default();
        let mut h: Box<dyn HostRm> = Box::new(MarkerHost(seen.clone()));
        let mut p = vec![0u8; 420];
        for (count, status) in [(52, NV_OK), (53, NV_ERR_INVALID_ARGUMENT), (u32::MAX, NV_ERR_INVALID_ARGUMENT)] {
            put32(&mut p, 0, count);
            let a = answer(chip(), CMD_BUS_GET_INFO_V2, NV20_SUBDEVICE_0, &p, Some(&mut h), &profile()).unwrap();
            assert_eq!(a.status, status, "{count}");
        }
        assert_eq!(seen.lock().unwrap().len(), 52);
        // Shorter than its count, or than one entry of it.
        for n in 0..16 {
            let p = vec![1u8; n];
            for cmd in [CMD_BUS_GET_INFO_V2, CMD_FB_GET_INFO_V2] {
                let a = answer(chip(), cmd, NV20_SUBDEVICE_0, &p, Some(&mut h), &profile()).unwrap();
                assert_eq!((a.status, a.params), (NV_ERR_INVALID_ARGUMENT, p.clone()), "{cmd:#x} {n}");
            }
            answer(chip(), CMD_GPU_GET_INFO_V2, NV20_SUBDEVICE_0, &p, Some(&mut h), &profile()).unwrap();
        }
        let a = answer(chip(), CMD_BUS_GET_INFO_V2, NV20_SUBDEVICE_0, &[0; 420], None, &profile()).unwrap();
        assert!(a.status == NV_ERR_NOT_SUPPORTED && a.label.contains("no host"));
    }

    #[test]
    fn the_board_info_names_no_board() {
        assert_eq!(size_of::<nvrm_sys::NV2080_CTRL_GPU_GET_OEM_BOARD_INFO_PARAMS>(), 136);
        let mut b = [0x41u8; 136];
        anonymous_board_info(&mut b);
        assert_eq!(b[4..28], [0x41; 24], "the marketing name");
        assert_eq!((b[44], b[94]), (0x41, 0x41), "the memory's maker, the board's type");
        assert!(b[..4].iter().chain(&b[28..44]).chain(&b[65..91]).chain(&b[95..135]).all(|x| *x == 0));
        let mut short = [0x41u8; 40];
        anonymous_board_info(&mut short);
        assert_eq!(short[28..], [0; 12], "a block cut short inside the serial number");
        anonymous_board_info(&mut []);
    }

    /// The controls without a public layout are sent with the size they are known with, one
    /// byte less or more is refused in the device.
    #[test]
    fn opaque_controls_have_their_exact_size() {
        let seen: std::sync::Arc<std::sync::Mutex<Vec<(u32, u32)>>> = Default::default();
        let mut h: Box<dyn HostRm> = Box::new(FakeHost { seen: seen.clone() });
        let rows = LEGACY
            .iter()
            .map(|&(c, s, _)| (NV20_SUBDEVICE_0, c, s))
            .chain(LEGACY_SIZES_620.iter().map(|&(c, s)| (NV20_SUBDEVICE_0, c, s)))
            .chain(BINAPI_SIZES.iter().map(|&(c, s)| (NV2081_BINAPI, c, s)));
        for (class, cmd, size) in rows {
            for (n, sent) in [(size, true), (size - 1, false), (size + 1, false), (0, false), (1 << 20, false)] {
                seen.lock().unwrap().clear();
                let a = answer(chip(), cmd, class, &vec![7u8; n], Some(&mut h), &profile()).unwrap();
                assert_eq!(seen.lock().unwrap().len(), usize::from(sent), "{cmd:#x} with {n}");
                assert_eq!(a.status, if sent { 0x57 } else { NV_ERR_INVALID_ARGUMENT }, "{cmd:#x} with {n}");
                assert_eq!(a.params, vec![7u8; n]);
            }
        }
        assert!(BINAPI.iter().all(|c| BINAPI_SIZES.iter().any(|(b, _)| b == c)));
        assert!(LEGACY_SIZES_620.iter().all(|(c, _)| LEGACY.iter().any(|(l, _, _)| l == c)));
    }

    /// The VM's video sessions: up to the limit, a close gives the place back, a close
    /// without an open stays in the device, and a reset closes what is open.
    #[test]
    fn video_sessions_are_counted_per_vm() {
        #[derive(Default)]
        struct Sessions(std::sync::Arc<std::sync::Mutex<(i64, u32)>>);
        impl HostRm for Sessions {
            fn control(&mut self, _: u32, cmd: u32, p: &mut [u8]) -> u32 {
                assert_eq!(p.len(), 4);
                let mut s = self.0.lock().unwrap();
                match cmd {
                    VIDEO_SESSION_OPEN => s.0 += 1,
                    VIDEO_SESSION_CLOSE => s.0 -= 1,
                    _ => unreachable!(),
                }
                s.1
            }
        }
        let host = Sessions::default();
        let state = host.0.clone();
        let mut h: Box<dyn HostRm> = Box::new(host);
        let mut open = VideoSessions::new();
        let mut call = |open: &mut VideoSessions, cmd, p: &[u8]| {
            video_session(Some(&mut h), open, 0xC1, cmd, p).unwrap().status
        };
        assert_eq!(call(&mut open, VIDEO_SESSION_CLOSE, &[0; 4]), NV_OK);
        assert_eq!(state.lock().unwrap().0, 0, "nothing to close: not sent");
        for i in 0..MAX_VIDEO_SESSIONS {
            assert_eq!(call(&mut open, VIDEO_SESSION_OPEN, &[0; 4]), NV_OK, "{i}");
        }
        assert_eq!(call(&mut open, VIDEO_SESSION_OPEN, &[0; 4]), NV_ERR_INSUFFICIENT_RESOURCES);
        assert_eq!(state.lock().unwrap().0, MAX_VIDEO_SESSIONS as i64);
        assert_eq!(call(&mut open, VIDEO_SESSION_CLOSE, &[1, 0, 0, 0]), NV_OK, "another session's params");
        assert_eq!(state.lock().unwrap().0, MAX_VIDEO_SESSIONS as i64);
        assert_eq!(call(&mut open, VIDEO_SESSION_CLOSE, &[0; 4]), NV_OK);
        assert_eq!(call(&mut open, VIDEO_SESSION_OPEN, &[0; 4]), NV_OK);
        assert_eq!(call(&mut open, VIDEO_SESSION_OPEN, &[0; 3]), NV_ERR_INVALID_ARGUMENT);
        // A refused open takes no place, a refused close keeps it.
        assert_eq!(call(&mut open, VIDEO_SESSION_CLOSE, &[0; 4]), NV_OK);
        state.lock().unwrap().1 = 0x56;
        assert_eq!(call(&mut open, VIDEO_SESSION_OPEN, &[0; 4]), 0x56);
        assert_eq!(open.len(), MAX_VIDEO_SESSIONS - 1);
        assert_eq!(call(&mut open, VIDEO_SESSION_CLOSE, &[0; 4]), 0x56);
        assert_eq!(open.len(), MAX_VIDEO_SESSIONS - 1);
        *state.lock().unwrap() = (open.len() as i64, NV_OK);
        // A program that ends without its close: its client's sessions end with the client.
        assert_eq!(video_session(Some(&mut h), &mut open, 0xC2, VIDEO_SESSION_OPEN, &[0; 4]).unwrap().status, NV_OK);
        assert_eq!(close_video_sessions(Some(&mut h), &mut open, Some(0xC3)), 0);
        assert_eq!(close_video_sessions(Some(&mut h), &mut open, Some(0xC2)), 1);
        assert_eq!((state.lock().unwrap().0, open.len()), (MAX_VIDEO_SESSIONS as i64 - 1, MAX_VIDEO_SESSIONS - 1));
        // A close takes the client's own session, and any of the VM's when it has none.
        open = vec![(0xC2, [0; 4]), (0xC1, [0; 4])];
        for left in [vec![(0xC1, [0; 4])], vec![]] {
            video_session(Some(&mut h), &mut open, 0xC2, VIDEO_SESSION_CLOSE, &[0; 4]);
            assert_eq!(open, left);
        }
        open = vec![(0xC1, [0; 4]), (0xC2, [0; 4])];
        state.lock().unwrap().0 = 2;
        assert_eq!(close_video_sessions(Some(&mut h), &mut open, None), 2);
        assert_eq!((state.lock().unwrap().0, open.len()), (0, 0));
        assert!(video_session(Some(&mut h), &mut open, 0xC1, 0x2080_8165, &[0]).is_none());
    }

    #[test]
    fn cuinit_controls_are_forwarded_to_the_host_subdevice() {
        let fake = FakeHost::default();
        let seen = fake.seen.clone();
        let mut h: Box<dyn HostRm> = Box::new(fake);
        for cmd in [0x2080_182A, 0x2080_182B, 0x2080_3801] {
            let a = answer(
                chip(),
                cmd,
                NV20_SUBDEVICE_0,
                &[0u8; 16],
                Some(&mut h),
                &profile(),
            )
            .unwrap();
            // The fake host's status comes back unchanged: the row forwarded it.
            assert_eq!(a.status, 0x57, "{cmd:#x}");
        }
        assert_eq!(
            *seen.lock().unwrap(),
            [
                (NV20_SUBDEVICE_0, 0x2080_182A),
                (NV20_SUBDEVICE_0, 0x2080_182B),
                (NV20_SUBDEVICE_0, 0x2080_3801)
            ]
        );
    }

    #[test]
    fn identity_is_never_forwarded() {
        let fake = FakeHost::default();
        let seen = fake.seen.clone();
        let mut h: Box<dyn HostRm> = Box::new(fake);
        let mut p = vec![0u8; 580];
        put32(&mut p, 0, 4);
        put32(&mut p, 4, 0x8000_0011);
        put32(&mut p, 12, 0x8000_0023);
        put32(&mut p, 20, 0x8000_0024);
        put32(&mut p, 28, 0x2a); // kernel-served, left alone
        put32(&mut p, 32, 2);
        let a = answer(
            chip(),
            CMD_GPU_GET_INFO_V2,
            NV20_SUBDEVICE_0,
            &p,
            Some(&mut h),
            &profile(),
        )
        .unwrap();
        assert_eq!(a.status, NV_OK);
        assert_eq!(get32(&a.params, 4), 0x11);
        assert_eq!(get32(&a.params, 8), 0x111);
        assert_eq!(get32(&a.params, 12), 0x23);
        assert_eq!(get32(&a.params, 16), 0x0403_0201);
        assert_eq!(get32(&a.params, 24), 0x0807_0605);
        assert_eq!((get32(&a.params, 28), get32(&a.params, 32)), (0x2a, 2));
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[(NV20_SUBDEVICE_0, CMD_GPU_GET_INFO_V2)]
        );

        let a = answer(
            chip(),
            CMD_GPU_GET_CHIP_DETAILS,
            NV20_SUBDEVICE_0,
            &[0u8; 16],
            Some(&mut h),
            &profile(),
        )
        .unwrap();
        assert_eq!((get32(&a.params, 0), get32(&a.params, 8)), (0x1F02, 10));

        let mut p = vec![0u8; 1028];
        put32(&mut p, 0, 3);
        put32(&mut p, 4, 0x8); // TOTAL_RAM_SIZE
        put32(&mut p, 12, 0x16); // HEAP_FREE
        put32(&mut p, 20, 0xB); // BUS_WIDTH: host value kept
        let a = answer(
            chip(),
            CMD_FB_GET_INFO_V2,
            NV20_SUBDEVICE_0,
            &p,
            Some(&mut h),
            &profile(),
        )
        .unwrap();
        assert_eq!(get32(&a.params, 8), 4 << 20);
        assert_eq!(get32(&a.params, 16), 4 << 20);
        assert_eq!(get32(&a.params, 24), 8 << 20);
    }

    #[test]
    fn routes_by_class_and_list() {
        let fake = FakeHost::default();
        let seen = fake.seen.clone();
        let mut h: Box<dyn HostRm> = Box::new(fake);
        let pr = profile();
        let a = answer(
            chip(),
            0x0080_0294,
            NV01_DEVICE_0,
            &[0u8; 4],
            Some(&mut h),
            &pr,
        )
        .unwrap();
        assert_eq!(a.status, 0x57);
        let a = answer(
            chip(),
            0x2080_A612,
            NV20_SUBDEVICE_0,
            &[0u8; 54352],
            Some(&mut h),
            &pr,
        )
        .unwrap();
        assert!(a.label.starts_with("host (GSS legacy"));
        let a = answer(
            chip(),
            CMD_THERMAL_SYSTEM_EXECUTE_V2_PHYSICAL,
            NV20_SUBDEVICE_0,
            &[0u8; 1432],
            Some(&mut h),
            &pr,
        )
        .unwrap();
        assert_eq!(a.status, NV_OK);
        answer(
            chip(),
            CMD_BINAPI_0108,
            NV2081_BINAPI,
            &[0u8; 992],
            Some(&mut h),
            &pr,
        )
        .unwrap();
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[
                (NV01_DEVICE_0, 0x0080_0294),
                (NV20_SUBDEVICE_0, 0x2080_A612),
                (NV20_SUBDEVICE_0, CMD_THERMAL_SYSTEM_EXECUTE_V2),
                (NV2081_BINAPI, CMD_BINAPI_0108),
            ]
        );
        // Not ours: unknown legacy numbers stay unanswered so the trace shows them.
        assert!(answer(
            chip(),
            0x2080_A6FF,
            NV20_SUBDEVICE_0,
            &[0u8; 4],
            Some(&mut h),
            &pr
        )
        .is_none());
        assert!(answer(
            chip(),
            0x2080_0A36,
            NV20_SUBDEVICE_0,
            &[0u8; 88],
            Some(&mut h),
            &pr
        )
        .is_none());
    }

    #[test]
    fn unmeasured_r620_and_r621_legacy_controls_stay_local() {
        use crate::hostabi::{HOST_620, HOST_621};
        for hl in [&HOST_620, &HOST_621] {
            for (cmd, n) in [(0x2080_A618, 20512), (0x2080_8536, 24532), (0x2080_A0F1, 9216)] {
                let mut fake = FakeHost::default();
                let mut host: Host<'_> = Some(&mut fake);
                let params = vec![0x5a; n];
                let reply = host_sized_legacy(&mut host, hl, cmd, &params);
                assert_eq!(reply.status, NV_ERR_NOT_SUPPORTED);
                assert_eq!(reply.params, params);
                assert!(fake.seen.lock().unwrap().is_empty());
            }
        }
    }

    /// The host-sized GSS legacy controls on both hosts, with the 610 and the 615
    /// guest's sizes: forwarded exactly when the sizes agree.
    #[test]
    fn host_sized_legacy_follows_the_host() {
        use crate::hostabi::{HOST_610, HOST_615};
        // (command, 610 guest's size, 615 guest's size); 0 = that guest never sends it.
        let rows = [
            (0x2080_A618u32, 20000usize, 20512usize),
            (0x2080_8536, 25552, 24532),
            (0x2080_A0F1, 0, 9216),
        ];
        for (hl, host_is_615) in [(&HOST_610, false), (&HOST_615, true)] {
            for (cmd, g610, g615) in rows {
                for (n, guest_is_615) in [(g610, false), (g615, true)] {
                    if n == 0 {
                        continue;
                    }
                    let fake = FakeHost::default();
                    let seen = fake.seen.clone();
                    let mut h: Box<dyn HostRm> = Box::new(fake);
                    let mut host: Host<'_> = Some(h.as_mut());
                    let a = host_sized_legacy(&mut host, hl, cmd, &vec![0u8; n]);
                    let what = format!("{cmd:#x} {n} bytes on host {}", hl.driver());
                    assert_eq!(a.params.len(), n, "{what}");
                    if guest_is_615 == host_is_615 {
                        // Forwarded: the fake host's status comes back.
                        assert_eq!(a.status, 0x57, "{what}");
                        assert_eq!(*seen.lock().unwrap(), [(NV20_SUBDEVICE_0, cmd)], "{what}");
                        assert!(a.label.starts_with("host (GSS legacy"), "{what}");
                    } else {
                        assert_eq!(a.status, NV_ERR_NOT_SUPPORTED, "{what}");
                        assert!(seen.lock().unwrap().is_empty(), "{what}: sent to the host");
                        assert!(a.label.starts_with("synthesized (NOT_SUPPORTED"), "{what}");
                    }
                }
            }
        }
        // Through `answer`, with the default host selection (610.57.04 in the tests).
        let mut h: Box<dyn HostRm> = Box::new(FakeHost::default());
        let a = answer(chip(), 0x2080_A618, NV20_SUBDEVICE_0, &[0u8; 20000], Some(&mut h), &profile())
            .unwrap();
        assert_eq!(a.status, 0x57);
        let a = answer(chip(), 0x2080_A618, NV20_SUBDEVICE_0, &[0u8; 20512], Some(&mut h), &profile())
            .unwrap();
        assert_eq!(a.status, NV_ERR_NOT_SUPPORTED);
        // Neither host-sized row stays in the guest-ABI LEGACY list.
        for c in HOST_SIZED_LEGACY {
            assert!(!LEGACY.iter().any(|(l, _, _)| l == c), "{c:#x}");
        }
    }

    /// FB_GET_REMAPPED_BANKS is forwarded as-is: the same control and layout on both
    /// host drivers (610 and 615 ctrl2080fb.h, 8208 bytes in both bindings).
    #[test]
    fn remapped_banks_is_forwarded() {
        assert_eq!(
            size_of::<nvrm_sys::v610::NV2080_CTRL_FB_GET_REMAPPED_BANKS_PARAMS>(),
            size_of::<nvrm_sys::v615::NV2080_CTRL_FB_GET_REMAPPED_BANKS_PARAMS>()
        );
        assert_eq!(
            size_of::<nvrm_sys::v615::NV2080_CTRL_FB_GET_REMAPPED_BANKS_PARAMS>(),
            8208
        );
        let fake = FakeHost::default();
        let seen = fake.seen.clone();
        let mut h: Box<dyn HostRm> = Box::new(fake);
        let a = answer(chip(), 0x2080_1361, NV20_SUBDEVICE_0, &[0u8; 8208], Some(&mut h), &profile())
            .unwrap();
        assert_eq!(a.status, 0x57);
        assert_eq!(*seen.lock().unwrap(), [(NV20_SUBDEVICE_0, 0x2080_1361)]);
    }

    #[test]
    fn synthesized_without_host() {
        let pr = profile();
        let a = answer(
            chip(),
            CMD_INTERNAL_GPU_GET_SMC_MODE,
            NV20_SUBDEVICE_0,
            &[9u8; 4],
            None,
            &pr,
        )
        .unwrap();
        assert_eq!(
            (a.status, get32(&a.params, 0)),
            (NV_OK, SMC_MODE_UNSUPPORTED)
        );
        assert_eq!(a.label, "synthesized (SMC/MIG unsupported on TU106)");
        let a = answer(
            chip(),
            CMD_NVLINK_GET_PLATFORM_INFO,
            NV20_SUBDEVICE_0,
            &[7u8; 39],
            None,
            &pr,
        )
        .unwrap();
        assert!(a.params.iter().all(|b| *b == 0));
        let a = answer(
            chip(),
            0x90E7_0102,
            GF100_SUBDEVICE_INFOROM,
            &[0u8; 20],
            None,
            &pr,
        )
        .unwrap();
        assert_eq!(a.status, NV_ERR_NOT_SUPPORTED);
        let a = answer(chip(), 0x2080_2068, NV20_SUBDEVICE_0, &[0u8; 4], None, &pr).unwrap();
        assert_eq!(a.status, NV_ERR_NOT_SUPPORTED);
        assert!(a.label.contains("no host"));
    }
}
