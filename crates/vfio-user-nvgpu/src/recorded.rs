// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Pure-emulation answers for the controls a host RM would answer: a card's own answers
//! from its native control traces (for the RTX 2070 matrix/traces/610.57.04/control,
//! extracted by caraxes/tools/recorded-controls.py into chips/tu106/recorded-controls.tsv),
//! and chip facts for the few the traces do not cover (`[recorded]` of chip.toml).
//!
//! The data are the chip's (decision D14): [`Recorded`] is loaded with the other chip tables
//! into `ChipData::recorded`, and every answer here is built from the presented chip's own.
//! TU106 is the one chip with a recording. A chip without one gets no card answer and no
//! chip fact of another chip: its class list comes from its own class database
//! ([`class_list`]), every other control keeps the dispatcher's refusal, and the refusal's
//! note says so ([`no_recording`]).
//!
//! A costume-ladder chip has its base's recording (chip/derived.rs), sorted three ways
//! (docs/vfio/versatility.md, "Recorded answers of a ladder chip"):
//! - what open sources give for the chip is the chip's own: the class list and the SEC2
//!   classes, from its class database ([`LABEL_CLASSES`]);
//! - what holds no card value is the same for every chip: the acknowledgements and the
//!   answers from the emulated device ([`LABEL_DEVICE`]);
//! - everything else only a capture can give. It stays the base's, and its label says that
//!   it is borrowed ([`Recorded::borrow`]): it never reads as the chip's own.
//!
//! The Windows driver 617.14 in GSP-RM mode (the `EnableGpuFirmware` registry key) sends
//! these from its adapter start where the Linux driver does not
//! (caraxes/runs/win11-2026-09-25/night-2026-09-25/WINDOWS-LOOP.md): without a host the
//! dispatcher answered them NOT_SUPPORTED and the driver unloaded GSP-RM right after the
//! last of them. They only fill answers the dispatcher had no model for (an `unanswered`
//! control or a `no host` fallback); every modelled answer stays as it is.
//!
//! Matching, in order: the exact request bytes of a recorded pair; for the index-list
//! controls (`FB_GET_INFO_V2`, `BUS_GET_INFO_V2`: a count and `{index, data}` pairs) every
//! requested index from all recorded answers, the sizes rewritten to the emulated FB as the
//! host path does (nvml.rs `fb_get_info_v2`); `GRMGR_GET_GR_FS_INFO` per query from the GPC
//! and TPC counts; two controls with an all-zero answer (`GPU_QUERY_FUNCTION_STATUS`: no
//! USB-C or PPC function; `INTERNAL_GET_ENABLED_SEC2_CLASSES`: none of the three SEC2
//! classes, the card's class list has none of them).

use std::collections::{BTreeMap, HashMap};

use serde::Deserialize;

use crate::chip::ChipData;
use crate::ctrl::Answer;
use crate::ver::common as v;

/// `[recorded]` of chip.toml: what goes with the chip's recorded-controls.tsv. The labels
/// are the D9 labels of this module's answers; the numbers are the card facts no capture
/// has, with their provenance in the chip file.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CardFacts {
    /// An answer the card gave: a row of the table, or built from rows.
    pub label: String,
    /// An answer from the chip facts.
    pub label_chip: String,
    /// The GR static info kgr.rs builds through [`EmuGrHost`].
    pub label_emu_gr: String,
    /// A slot of the GfxP pool ([`GR_GFX_POOL_QUERY_SIZE`]).
    pub gfxp_slot_stride: u32,
    /// `[engine id, bytes]`: the GR context buffers the recordings do not have.
    pub gr_ctx_sizes: Vec<[u32; 2]>,
    /// `[index, data]`: FB info no recording has.
    pub fb_topology: Vec<[u32; 2]>,
    /// SUSPEND_RESUME_RSVD_SIZE is the emulated FB over this.
    pub fb_suspend_resume_rsvd_div: u64,
    pub pes_per_gpc: u32,
    pub tpcs_per_pes: u32,
    pub zcull_mask: u32,
}

/// The D9 label of an answer built from the chip's class database.
pub const LABEL_CLASSES: &str = "chip (class database, chip.toml [classes])";
/// The D9 label, on a chip that borrows its recording, of an answer that holds no card
/// value: an acknowledgement, or what the emulated device itself is.
pub const LABEL_DEVICE: &str =
    "device (the same for every chip: acknowledged or the emulated device's own, recorded.rs)";
/// `HOPPER_SEC2_WORK_LAUNCH_A` (g_allclasses.h): the one SEC2 class of
/// [`INTERNAL_GET_ENABLED_SEC2_CLASSES`] that a class list of the open tree names.
const HOPPER_SEC2_WORK_LAUNCH_A: u32 = 0xCBA2;

pub const FB_GET_INFO_V2: u32 = 0x2080_1303;
pub const BUS_GET_INFO_V2: u32 = 0x2080_1823;
pub const GRMGR_GET_GR_FS_INFO: u32 = 0x2080_3801;
pub const GPU_QUERY_FUNCTION_STATUS: u32 = 0x2080_0173;
pub const INTERNAL_GET_ENABLED_SEC2_CLASSES: u32 = 0x2080_0AAF;
pub const FIFO_GET_ENGINE_CONTEXT_PROPERTIES: u32 = 0x0080_1707;
/// `NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2` (`{numClasses u32, classList u32[200]}`,
/// ctrl0080gpu.h): the kernel RM answers it itself, so only a Windows KMD sends it to GSP.
pub const GPU_GET_CLASSLIST_V2: u32 = 0x0080_0292;
const CLASSLIST_MAX: usize = 200;
/// GSS-legacy clock commands (no public layout): `{flags u32, count u32, entries[]}`, each
/// entry keyed by its clock domain. The recordings have one domain per call, the Windows
/// KMD asks several in one; [`ENTRY_LISTS`] answers each entry from its recorded twin.
pub const GSS_LEGACY_CLK_64: u32 = 0x2080_9064;
pub const GSS_LEGACY_CLK_04: u32 = 0x2080_9004;

/// An entry-list layout: `count` u32 at 4, entries from 8, `stride` bytes, the key at `key`.
pub struct EntryList {
    pub cmd: u32,
    pub stride: usize,
    pub key: usize,
}

impl EntryList {
    fn offsets(&self, b: &[u8]) -> Vec<usize> {
        let n = (get32(b, 4) as usize).min(b.len().saturating_sub(8) / self.stride);
        (0..n).map(|i| 8 + self.stride * i).collect()
    }
}

/// clk 0x64: 16-byte entries {domain, three words}; clk 0x04: 48-byte entries {0, domain,
/// frequencies} (1544 bytes = 8 + 32 entries).
pub const ENTRY_LISTS: [EntryList; 2] = [
    EntryList { cmd: GSS_LEGACY_CLK_64, stride: 16, key: 0 },
    EntryList { cmd: GSS_LEGACY_CLK_04, stride: 48, key: 4 },
];
/// `GR_GFX_POOL_QUERY_SIZE` (ctrl2080gr.h:1272-1307): the Windows KMD sizes its graphics
/// preemption (GfxP) pool with it. The card refuses it to a user client, so no capture has
/// its numbers: a slot is the chip's `gfxp_slot_stride`, a control structure of 64 bytes
/// plus 16 per slot in 4 KiB pages, 64 KiB pool alignment.
pub const GR_GFX_POOL_QUERY_SIZE: u32 = 0x2080_121F;
/// `GR_GFX_POOL_INITIALIZE`, `_ADD_SLOTS`, `_REMOVE_SLOTS` (ctrl2080gr.h:1310-1400): the pool
/// and its control structure are the KMD's memory; nothing executes on the emulated GR, so
/// the device acknowledges them (NV_OK, request unchanged).
pub const GR_GFX_POOL_MANAGE: [u32; 3] = [0x2080_1220, 0x2080_1221, 0x2080_1222];

/// A FIFO control of the Windows build only (0x20801111, between CONFIG_CTXSW_TIMEOUT and
/// GET_DEVICE_INFO_TABLE; no public header): the KMD sends it with two handles of its class
/// 0xB297 objects and the handle of an 8-page sysmem allocation (40 bytes) for each pair it
/// creates, and unloads GSP-RM when it is refused (Y9). Acknowledged: nothing executes.
pub const FIFO_WINDOWS_1111: u32 = 0x2080_1111;

/// `NV0080_CTRL_CMD_FB_GET_COMPBIT_STORE_INFO`: refused without compression (D16, the chip
/// table), answered by compression.rs with it. The card's recorded answer (the KMD-block
/// capture) stays a test fixture only: `CARAXES_WIN_COMPBIT=1` gave it to the Windows KMD
/// (Y20: the start stopped at the same place without it), which then allocated compressible
/// kinds the shadow refused (C87/C88). Retired 2026-09-29; the device warns when it is set
/// (settings.rs `REMOVED`).
pub const FB_GET_COMPBIT_STORE_INFO: u32 = 0x0080_1306;

/// `CARAXES_WIN_ACKS=1`: three controls the Linux path refuses on purpose (isolation or
/// host FB addresses) acknowledged for the Windows KMD, which is the kernel and would get
/// NV_OK from GSP-RM: FIFO_CONFIG_CTXSW_TIMEOUT (0x20801110, recorded, nothing applied),
/// BUS_SERVICE_GPU_MULTIFUNC_STATE (0x20801812, the HDA function: nothing to service) and
/// GPU_GET_VPR_CAPS (0x20800160: minStart/maxEnd 0, no VPR in the emulated FB), and
/// SET_RC_RECOVERY (0x2080220D: the KMD sets the robust-channel policy right after creating its
/// channels and unloads when it is refused, Y25; recorded, the device's RC policy stays).
/// `NV0080_CTRL_DMA_SET_DEFAULT_VASPACE` is stateful and is modelled in `ctrl.rs` instead.
pub const WIN_ACKS_ENV: &str = "CARAXES_WIN_ACKS";
pub const WIN_ACKS: [u32; 4] = [0x2080_1110, 0x2080_1812, 0x2080_0160, 0x2080_220D];

/// Controls whose pure-emulation fallback answers NV_OK with nothing in it: the card's recorded
/// answer (an exact request match) is preferred. GET_CONSTRUCTED_FALCON_INFO: the fallback
/// lists no falcons, so the kernel RM has no NVDEC/NVENC engine for the KMD's video channels.
/// Only in pure emulation and with `CARAXES_PREFER_RECORDED=1` (the Linux emu-boot keeps its
/// fallbacks).
pub const PREFER_RECORDED: [u32; 1] = [0x2080_01B0];
pub const PREFER_RECORDED_ENV: &str = "CARAXES_PREFER_RECORDED";

/// `CARAXES_WIN_EXCEPT=<hex>[,<hex>...]` (bisect): controls left to the dispatcher's own
/// answer although a knob here would answer them (the Windows acknowledgements and the
/// ack-all diagnostic in ctrl.rs).
pub fn excepted(cmd: u32) -> bool {
    std::env::var("CARAXES_WIN_EXCEPT").is_ok_and(|l| {
        l.split(',')
            .filter_map(|x| u32::from_str_radix(x.trim().trim_start_matches("0x"), 16).ok())
            .any(|c| c == cmd)
    })
}

/// `CARAXES_WIN_ACK_EXTRA=<hex>[,<hex>...]` (diagnostic): these controls are answered NV_OK
/// with their request back, ahead of every table (e.g. a GSS command the device refuses for a
/// layout-size mismatch).
fn ack_extra(cmd: u32) -> bool {
    std::env::var("CARAXES_WIN_ACK_EXTRA").is_ok_and(|l| {
        l.split(',')
            .filter_map(|x| u32::from_str_radix(x.trim().trim_start_matches("0x"), 16).ok())
            .any(|c| c == cmd)
    })
}

/// Whether `cmd` is answered here ahead of the dispatcher's tables.
pub fn overrides(cmd: u32) -> bool {
    if excepted(cmd) {
        return false;
    }
    if ack_extra(cmd) {
        return true;
    }
    if PREFER_RECORDED.contains(&cmd) {
        return std::env::var(PREFER_RECORDED_ENV).is_ok_and(|v| v == "1");
    }
    (WIN_ACKS.contains(&cmd) && std::env::var(WIN_ACKS_ENV).is_ok_and(|v| v == "1"))
        || OVERRIDES.contains(&cmd)
}

/// Controls answered here before the dispatcher's own tables, which refuse them for the
/// Linux path (no caller there): the Windows KMD's graphics-preemption pool and its FIFO
/// control 0x20801111.
pub const OVERRIDES: [u32; 5] = [
    GR_GFX_POOL_QUERY_SIZE,
    GR_GFX_POOL_MANAGE[0],
    GR_GFX_POOL_MANAGE[1],
    GR_GFX_POOL_MANAGE[2],
    FIFO_WINDOWS_1111,
];
/// A GSS-legacy GPU command (no public layout): the card answered the recorded one (cuInit,
/// subcommand 0x25) NV_OK with the request unchanged.
pub const GSS_LEGACY_GPU_59: u32 = 0x2080_8159;
/// An LPWR control (category 0x28, message 6) absent from every public header; the Windows
/// KMD sends it last before it gives up (4 bytes, zero). Answered NV_OK only with
/// `CARAXES_LPWR_2806_OK=1`, to test whether its refusal is the gate.
pub const LPWR_2806: u32 = 0x2080_2806;
pub const LPWR_2806_ENV: &str = "CARAXES_LPWR_2806_OK";
const NV_ERR_INVALID_ARGUMENT: u32 = 0x1F;
const NV_ERR_INSUFFICIENT_PERMISSIONS: u32 = 0x1B;

/// FB info indices (ctrl2080fb.h:318-390) the device answers from the emulated FB.
const FB_LARGEST_FREE_REGION_SIZE_KB: u32 = 0x12;
const FB_ZERO_BASES: [u32; 3] = [0x11, 0x13, 0x1E];
/// SUSPEND_RESUME_RSVD_SIZE (bytes, not KiB): the chip's share of the emulated FB
/// (`fb_suspend_resume_rsvd_div`), not the card's absolute size.
const FB_SUSPEND_RESUME_RSVD: u32 = 0x29;
/// BUS info indices of the host's PCI address (`BUS_NUMBER`, `DEVICE_NUMBER`,
/// `DOMAIN_NUMBER`; ctrl2080bus.h:348, :349, :377): not the guest's.
const BUS_TOPOLOGY: [u32; 3] = [0x0F, 0x10, 0x2C];

#[derive(Debug)]
struct Entry {
    status: u32,
    answer: Vec<u8>,
    source: String,
}

/// A chip's recorded data: the parsed table and the facts that go with it.
#[derive(Debug)]
pub struct Recorded {
    pub facts: CardFacts,
    /// The chip whose capture this is, when it is not the presented chip's
    /// ([`Recorded::borrow`]); `None` for the chip's own.
    pub borrowed_from: Option<String>,
    exact: HashMap<(u32, Vec<u8>), Entry>,
    /// index → data of the index-list controls, from every recorded answer.
    index: HashMap<u32, BTreeMap<u32, u32>>,
    /// The entry-list controls ([`ENTRY_LISTS`]): cmd → key → the whole recorded entry.
    entries: HashMap<u32, BTreeMap<u32, Vec<u8>>>,
}

/// A hex buffer, or `<len>:<hex>` (the hex, then zeros up to `len` bytes).
fn unhex(s: &str) -> Option<Vec<u8>> {
    if let Some((len, hex)) = s.split_once(':') {
        let mut b = unhex(hex)?;
        let len: usize = len.parse().ok()?;
        (b.len() <= len).then_some(())?;
        b.resize(len, 0);
        return Some(b);
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

fn num(s: &str) -> Option<u32> {
    u32::from_str_radix(s.trim_start_matches("0x"), 16).ok()
}

fn get32(b: &[u8], off: usize) -> u32 {
    b.get(off..off + 4)
        .map_or(0, |s| u32::from_le_bytes(s.try_into().unwrap()))
}

fn put32(b: &mut [u8], off: usize, v: u32) {
    if let Some(s) = b.get_mut(off..off + 4) {
        s.copy_from_slice(&v.to_le_bytes());
    }
}

/// `{count u32, {index u32, data u32}[]}`: the requested entries.
fn list_entries(b: &[u8]) -> usize {
    (get32(b, 0) as usize).min(b.len().saturating_sub(4) / 8)
}

impl Recorded {
    /// Parse a chip's recorded-controls.tsv; `facts` is its `[recorded]` table.
    pub fn parse(text: &str, facts: CardFacts) -> Result<Self, String> {
        if facts.fb_suspend_resume_rsvd_div == 0
            || facts.tpcs_per_pes == 0
            || facts.pes_per_gpc >= 32
        {
            return Err("chip.toml [recorded]: a zero divisor or more than 31 PES per GPC".into());
        }
        let mut r = Recorded {
            facts,
            borrowed_from: None,
            exact: HashMap::new(),
            index: HashMap::new(),
            entries: HashMap::new(),
        };
        for (n, line) in text.lines().enumerate() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let f: Vec<&str> = line.split('\t').collect();
            let bad = || format!("recorded-controls.tsv:{}: malformed", n + 1);
            if f.len() < 5 {
                return Err(bad());
            }
            let (cmd, status) = (num(f[0]).ok_or_else(bad)?, num(f[1]).ok_or_else(bad)?);
            let (req, ans) = (unhex(f[2]).ok_or_else(bad)?, unhex(f[3]).ok_or_else(bad)?);
            // The KMD-block capture ran as an unprivileged user client: its permission
            // refusals (0x1b) and its answers to internal controls (0x20800Axx/Bxx) are not
            // what the kernel caller gets; the device's own answers stay.
            let device_run = f[4].contains("device run");
            if status == NV_ERR_INSUFFICIENT_PERMISSIONS
                || ((cmd & 0xFFFF_FE00) == 0x2080_0A00 && !device_run)
            {
                continue;
            }
            if matches!(cmd, FB_GET_INFO_V2 | BUS_GET_INFO_V2) && status == 0 {
                let m = r.index.entry(cmd).or_default();
                for i in 0..list_entries(&ans) {
                    m.entry(get32(&ans, 4 + 8 * i))
                        .or_insert(get32(&ans, 8 + 8 * i));
                }
            }
            if let Some(l) = ENTRY_LISTS.iter().find(|l| l.cmd == cmd) {
                if status == 0 {
                    for e in l.offsets(&ans) {
                        r.entries
                            .entry(cmd)
                            .or_default()
                            .entry(get32(&ans, e + l.key))
                            .or_insert_with(|| ans[e..e + l.stride].to_vec());
                    }
                }
            }
            r.exact.entry((cmd, req)).or_insert(Entry {
                status,
                answer: ans,
                source: f[4].to_string(),
            });
        }
        Ok(r)
    }

    /// The recorded `(status, answer)` of `cmd` for exactly `req`.
    pub fn exact_answer(&self, cmd: u32, req: &[u8]) -> Option<(u32, &[u8])> {
        self.exact
            .get(&(cmd, req.to_vec()))
            .map(|e| (e.status, e.answer.as_slice()))
    }

    /// The number of recorded requests.
    pub fn len(&self) -> usize {
        self.exact.len()
    }

    pub fn is_empty(&self) -> bool {
        self.exact.is_empty()
    }

    /// Whether the table has a row of `cmd`.
    pub fn has(&self, cmd: u32) -> bool {
        self.exact.keys().any(|(c, _)| *c == cmd)
    }

    /// Drop every row of `cmd`: a ladder chip does not take from its base's recording what
    /// its own tables say otherwise (chip/derived.rs).
    pub fn forget(&mut self, cmd: u32) {
        self.exact.retain(|(c, _), _| *c != cmd);
        self.index.remove(&cmd);
        self.entries.remove(&cmd);
    }

    /// Mark the recording as the capture of `base`, presented by another chip `chip` that
    /// no capture exists of: every label of a card answer or card fact says so from here
    /// on (chip/derived.rs).
    pub fn borrow(&mut self, base: &str, chip: &str) {
        let f = &mut self.facts;
        for label in [&mut f.label, &mut f.label_chip, &mut f.label_emu_gr] {
            *label = format!("borrowed from the {base} capture, not {chip}'s own: {label}");
        }
        self.borrowed_from = Some(base.to_string());
    }
}

/// The note of a refusal on a chip without a recording, or `None` for a chip with one: no
/// answer here ever comes from another chip's card.
pub fn no_recording(chip: &ChipData) -> Option<String> {
    chip.recorded.is_none().then(|| {
        format!(
            "; no recorded answers for {} (chips/{} has no recorded-controls.tsv): refused, never answered from another chip's card",
            chip.short_name, chip.name
        )
    })
}

/// What the chip data hold for this module, for the configuration block.
pub fn describe(chip: &ChipData) -> String {
    match &chip.recorded {
        Some(t) => format!(
            "{} recorded requests answer unmodelled controls [{}]{}",
            t.len(),
            t.facts.label,
            match &chip.classes {
                Some(db) if !t.has(GPU_GET_CLASSLIST_V2) =>
                    format!("; the class list is the chip's own ({} classes)", db.ids.len()),
                _ => String::new(),
            }
        ),
        None => format!(
            "none for {}: an unmodelled control is refused, the class list is {}; {EMU_GR_ENV}, {PREFER_RECORDED_ENV}, {WIN_ACKS_ENV} and {LPWR_2806_ENV} answer nothing",
            chip.short_name,
            match &chip.classes {
                Some(db) => format!("the chip's own ({} classes)", db.ids.len()),
                None => "refused too (no class database)".into(),
            }
        ),
    }
}

/// `CARAXES_RECORD_HOST=<file>`: every answer the host RM gave (label `host...`) is appended
/// to `<file>` as a recorded-controls.tsv line (request and answer with zero tails
/// compressed), so a host-RM run yields the card's answers for the pure-emulation table.
pub const RECORD_HOST_ENV: &str = "CARAXES_RECORD_HOST";

fn hex_trim(b: &[u8]) -> String {
    // Drop whole zero bytes before encoding. Large legacy queries often send all-zero
    // input; formatting each byte first made recording dominate the measured control.
    let kept = b.iter().rposition(|&x| x != 0).map_or(0, |i| i + 1);
    let mut out = if kept == b.len() { String::new() } else { format!("{}:", b.len()) };
    out.reserve(kept * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for &x in &b[..kept] {
        out.push(HEX[(x >> 4) as usize] as char);
        out.push(HEX[(x & 0xf) as usize] as char);
    }
    out
}

pub fn record_host(cmd: u32, status: u32, req: &[u8], ans: &[u8]) {
    use std::io::Write;
    let Ok(path) = std::env::var(RECORD_HOST_ENV) else { return };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(
            f,
            "{cmd:#x}\t{status:#x}\t{}\t{}\thost RM (device run, CARAXES_RECORD_HOST)",
            hex_trim(req),
            hex_trim(ans)
        );
    }
}

/// What the answers need from the emulated card.
#[derive(Clone, Copy, Debug)]
pub struct Facts {
    pub fb_bytes: u64,
    pub gpcs: u32,
    pub tpcs_per_gpc: u32,
}

fn ok(params: Vec<u8>, label: &'static str, note: String) -> Answer {
    Answer {
        status: v::NV_OK,
        params,
        label,
        note,
    }
}

/// The answer of `chip` to `cmd` with request `params`, or `None` when nothing the chip has
/// recorded or knows fits.
pub fn answer(chip: &'static ChipData, cmd: u32, params: &[u8], f: &Facts) -> Option<Answer> {
    let n = params.len();
    if ack_extra(cmd) {
        return Some(ok(
            params.to_vec(),
            "diagnostic (CARAXES_WIN_ACK_EXTRA: NV_OK echo)",
            format!("{cmd:#x}: acknowledged ({n} bytes)"),
        ));
    }
    // No recording of this chip: nothing below is its own but the class database.
    let Some(t) = chip.recorded.as_ref() else {
        return class_list(chip, cmd, params).or_else(|| sec2_classes(chip, cmd, params));
    };
    let (label, label_chip) = (t.facts.label.as_str(), t.facts.label_chip.as_str());
    // An answer without a card value is not borrowed with the rest.
    let label_device = if t.borrowed_from.is_some() {
        LABEL_DEVICE
    } else {
        label_chip
    };
    if let Some(e) = t.exact.get(&(cmd, params.to_vec())) {
        let mut b = e.answer.clone();
        b.resize(n, 0);
        // The FB sizes are the emulated FB's, whatever the card had.
        if cmd == FB_GET_INFO_V2 {
            return Some(list(t, cmd, params, f));
        }
        return Some(Answer {
            status: e.status,
            params: b,
            label,
            note: format!("recorded answer, exact request ({})", e.source),
        });
    }
    match cmd {
        FB_GET_INFO_V2 | BUS_GET_INFO_V2 => Some(list(t, cmd, params, f)),
        GRMGR_GET_GR_FS_INFO => Some(gr_fs_info(t, params, f)),
        GPU_QUERY_FUNCTION_STATUS => Some(ok(
            vec![0; n],
            label_device,
            "gpu query function status: no XUSB or PPC function (statusMask 0)".into(),
        )),
        // A borrowed recording says nothing of this chip's classes: its own database does.
        INTERNAL_GET_ENABLED_SEC2_CLASSES if t.borrowed_from.is_some() => {
            sec2_classes(chip, cmd, params)
        }
        INTERNAL_GET_ENABLED_SEC2_CLASSES => Some(ok(
            vec![0; n],
            label_chip,
            "enabled SEC2 classes: none (the card's class list has no SEC2 class)".into(),
        )),
        FIFO_GET_ENGINE_CONTEXT_PROPERTIES => Some(engine_ctx(t, params)),
        0x2080_0160 => Some(ok(
            vec![0; n],
            label_device,
            "vpr caps: no VPR (minStart/maxEnd 0) in the emulated FB".into(),
        )),
        0x2080_1110 | 0x2080_1812 | 0x2080_220D => Some(ok(
            params.to_vec(),
            label_device,
            format!("{cmd:#x}: acknowledged for the Windows KMD (nothing applied)"),
        )),
        c if ENTRY_LISTS.iter().any(|l| l.cmd == c) => entry_list(t, c, params),
        GR_GFX_POOL_QUERY_SIZE => Some(gfx_pool_query_size(t, params)),
        // The base's recorded class list was dropped for this chip's own database.
        GPU_GET_CLASSLIST_V2 if !t.has(cmd) => class_list(chip, cmd, params),
        FIFO_WINDOWS_1111 => Some(ok(
            params.to_vec(),
            label_device,
            format!(
                "fifo 0x1111 (Windows): acknowledged for objects {:#x}/{:#x}, memory {:#x}",
                get32(params, 0),
                get32(params, 4),
                get32(params, 8)
            ),
        )),
        c if GR_GFX_POOL_MANAGE.contains(&c) => Some(ok(
            params.to_vec(),
            label_device,
            format!("gfx pool {c:#x}: acknowledged (the pool is the KMD's memory; no GR executes)"),
        )),
        GSS_LEGACY_GPU_59 => Some(ok(
            params.to_vec(),
            label,
            "gss legacy gpu 0x59: NV_OK, request unchanged (as the card answered the recorded cuInit one)".into(),
        )),
        LPWR_2806 if std::env::var(LPWR_2806_ENV).is_ok_and(|v| v == "1") => Some(ok(
            vec![0; n],
            label_device,
            format!("lpwr 0x2806: NV_OK, zeros ({LPWR_2806_ENV}=1)"),
        )),
        _ => None,
    }
}

/// [`GPU_GET_CLASSLIST_V2`] from the chip's own class database (chip.toml `[classes]`), in
/// ascending order; `None` for another control, a chip without a database (it is refused,
/// not guessed) or a block too short for the list.
pub fn class_list(chip: &'static ChipData, cmd: u32, params: &[u8]) -> Option<Answer> {
    if cmd != GPU_GET_CLASSLIST_V2 {
        return None;
    }
    let db = chip.classes.as_ref()?;
    let mut ids = db.ids.clone();
    ids.sort_unstable();
    ids.dedup();
    if ids.len() > CLASSLIST_MAX || params.len() < 4 + 4 * ids.len() {
        return None;
    }
    let mut b = vec![0u8; params.len()];
    put32(&mut b, 0, ids.len() as u32);
    for (i, id) in ids.iter().enumerate() {
        put32(&mut b, 4 + 4 * i, *id);
    }
    Some(ok(
        b,
        LABEL_CLASSES,
        format!(
            "class list v2: the {} classes of {} ({})",
            ids.len(),
            chip.short_name,
            db.source
        ),
    ))
}

/// [`INTERNAL_GET_ENABLED_SEC2_CLASSES`] (`{bMaxwellSec2Enabled, bNv95A1TsecEnabled,
/// bHopperSec2WorkLaunchAEnabled}`, ctrl2080internal.h:4089-4093 of 615.71.09) from the
/// chip's own class database: a class the chip does not list cannot be enabled. No class
/// list of the open tree names MAXWELL_SEC2 or NV95A1_TSEC (g_allclasses.h has neither), so
/// a chip without [`HOPPER_SEC2_WORK_LAUNCH_A`] has none of the three. `None` for another
/// control, a chip without a database, and a chip that lists the class: whether it is
/// enabled there is the card's to say.
pub fn sec2_classes(chip: &'static ChipData, cmd: u32, params: &[u8]) -> Option<Answer> {
    if cmd != INTERNAL_GET_ENABLED_SEC2_CLASSES {
        return None;
    }
    let db = chip.classes.as_ref()?;
    if db.ids.contains(&HOPPER_SEC2_WORK_LAUNCH_A) {
        return None;
    }
    Some(ok(
        vec![0; params.len()],
        LABEL_CLASSES,
        format!(
            "enabled SEC2 classes: none (no SEC2 class among the {} classes of {})",
            db.ids.len(),
            chip.short_name
        ),
    ))
}

impl Recorded {
    /// The GR context buffer sizes by `NV0080_CTRL_FIFO_GET_ENGINE_CONTEXT_PROPERTIES_ENGINE_ID_*`
    /// (ctrl0080fifo.h:120-146), 4 KiB aligned: the card's where it is recorded, else the
    /// chip's `gr_ctx_sizes`, the same for the public FIFO and GR controls and the kernel's
    /// context buffer info.
    pub fn gr_ctx_size(&self, id: u32) -> Option<u32> {
        if let Some((_, sz)) = self.recorded_ctx(id) {
            return sz;
        }
        self.facts
            .gr_ctx_sizes
            .iter()
            .find(|e| e[0] == id)
            .map(|e| e[1])
    }

    /// The card's own FIFO_GET_ENGINE_CONTEXT_PROPERTIES answer for `id` (the KMD-block capture
    /// has engines 0-0x10): `Some((alignment, Some(size)))`, or `Some((0, None))` where the card
    /// refused it.
    fn recorded_ctx(&self, id: u32) -> Option<(u32, Option<u32>)> {
        let mut req = vec![0u8; 12];
        put32(&mut req, 0, id);
        let e = self.exact.get(&(FIFO_GET_ENGINE_CONTEXT_PROPERTIES, req))?;
        Some(if e.status == 0 {
            (get32(&e.answer, 4), Some(get32(&e.answer, 8)))
        } else {
            (0, None)
        })
    }

    fn gr_ctx_align(&self, id: u32) -> u32 {
        match self.recorded_ctx(id) {
            Some((a, Some(_))) if a != 0 => a,
            _ => 0x1000,
        }
    }
}

/// `FIFO_GET_ENGINE_CONTEXT_PROPERTIES` ({engineId, alignment, size}, ctrl0080fifo.h:92-135)
/// for an engine the recordings do not have: [`Recorded::gr_ctx_size`]; any other engine
/// INVALID_ARGUMENT, one of the documented statuses.
fn engine_ctx(t: &'static Recorded, params: &[u8]) -> Answer {
    let mut b = params.to_vec();
    b.resize(params.len().max(12), 0);
    let id = get32(&b, 0) & 0x1F;
    let size = t.gr_ctx_size(id);
    let st = match size {
        Some(sz) => {
            put32(&mut b, 4, t.gr_ctx_align(id));
            put32(&mut b, 8, sz);
            v::NV_OK
        }
        None => NV_ERR_INVALID_ARGUMENT,
    };
    b.truncate(params.len());
    Answer {
        status: st,
        params: b,
        label: t.facts.label_chip.as_str(),
        note: format!("engine context properties: engine {id:#x}"),
    }
}

/// An entry-list control, each entry from the recorded one of its key; `None` if a key was
/// never recorded.
fn entry_list(t: &'static Recorded, cmd: u32, params: &[u8]) -> Option<Answer> {
    let l = ENTRY_LISTS.iter().find(|l| l.cmd == cmd)?;
    let m = t.entries.get(&cmd)?;
    let mut b = params.to_vec();
    let mut keys = Vec::new();
    for e in l.offsets(params) {
        let k = get32(params, e + l.key);
        b[e..e + l.stride].copy_from_slice(m.get(&k)?);
        keys.push(format!("{k:#x}"));
    }
    Some(ok(
        b,
        t.facts.label.as_str(),
        format!("entry list {cmd:#x}: keys [{}] from the recordings", keys.join(" ")),
    ))
}

/// `{maxSlots u32, slotStride u32, ctrlStructSize u64, ctrlStructAlign u64, poolSize u64,
/// poolAlign u64}`; `maxSlots` must be non-zero.
fn gfx_pool_query_size(t: &'static Recorded, params: &[u8]) -> Answer {
    let stride = t.facts.gfxp_slot_stride;
    let mut b = params.to_vec();
    b.resize(params.len().max(40), 0);
    let slots = get32(&b, 0);
    let st = if slots == 0 {
        NV_ERR_INVALID_ARGUMENT
    } else {
        let ctrl = (64 + 16 * slots as u64).div_ceil(0x1000) * 0x1000;
        put32(&mut b, 4, stride);
        b[8..16].copy_from_slice(&ctrl.to_le_bytes());
        b[16..24].copy_from_slice(&0x1000u64.to_le_bytes());
        b[24..32].copy_from_slice(&(slots as u64 * stride as u64).to_le_bytes());
        b[32..40].copy_from_slice(&0x1_0000u64.to_le_bytes());
        v::NV_OK
    };
    b.truncate(params.len());
    Answer {
        status: st,
        params: b,
        label: t.facts.label_chip.as_str(),
        note: format!("gfx pool query size: maxSlots {slots}, slot stride {stride:#x}"),
    }
}

/// An index-list control: every requested index from the recordings, sizes from `f`.
fn list(t: &'static Recorded, cmd: u32, params: &[u8], f: &Facts) -> Answer {
    let mut b = params.to_vec();
    let empty = BTreeMap::new();
    let m = t.index.get(&cmd).unwrap_or(&empty);
    let kib = (f.fb_bytes / 1024).min(u32::MAX as u64) as u32;
    let mut unknown = Vec::new();
    for i in 0..list_entries(params) {
        let o = 4 + 8 * i;
        let idx = get32(params, o);
        let data = match cmd {
            FB_GET_INFO_V2 if v::FB_INFO_SIZE_INDICES.contains(&idx) => kib,
            FB_GET_INFO_V2 if idx == FB_LARGEST_FREE_REGION_SIZE_KB => kib,
            FB_GET_INFO_V2 if FB_ZERO_BASES.contains(&idx) => 0,
            FB_GET_INFO_V2 if idx == FB_SUSPEND_RESUME_RSVD => {
                (f.fb_bytes / t.facts.fb_suspend_resume_rsvd_div).min(u32::MAX as u64) as u32
            }
            FB_GET_INFO_V2 if t.facts.fb_topology.iter().any(|e| e[0] == idx) => {
                t.facts.fb_topology.iter().find(|e| e[0] == idx).unwrap()[1]
            }
            BUS_GET_INFO_V2 if BUS_TOPOLOGY.contains(&idx) => 0,
            _ => match m.get(&idx) {
                Some(&d) => d,
                None => {
                    unknown.push(format!("{idx:#x}"));
                    0
                }
            },
        };
        put32(&mut b, o + 4, data);
    }
    let what = if cmd == FB_GET_INFO_V2 { "fb info v2" } else { "bus info v2" };
    ok(
        b,
        t.facts.label.as_str(),
        format!(
            "{what}: {} entries from the recordings (sizes: {} MiB FB){}",
            list_entries(params),
            f.fb_bytes >> 20,
            if unknown.is_empty() {
                String::new()
            } else {
                format!("; not recorded, answered 0: [{}]", unknown.join(" "))
            }
        ),
    )
}

/// `GRMGR_GET_GR_FS_INFO` (ctrl2080grmgr.h:257-297): `numQueries` u16 at 0, the queries at
/// 8, 20 bytes each (`queryType` u16, `status` u32 at +4, the 12-byte union at +8; the
/// recorded answer is laid out so: 96 queries in 1928 bytes).
fn gr_fs_info(t: &'static Recorded, params: &[u8], f: &Facts) -> Answer {
    const Q: usize = 8;
    const STRIDE: usize = 20;
    let mut b = params.to_vec();
    let count = (u16::from_le_bytes([
        params.first().copied().unwrap_or(0),
        params.get(1).copied().unwrap_or(0),
    ]) as usize)
        .min(params.len().saturating_sub(Q) / STRIDE);
    let gpc_mask = (1u32 << f.gpcs) - 1;
    let tpc_mask = (1u32 << f.tpcs_per_gpc) - 1;
    let mut types = Vec::new();
    for i in 0..count {
        let q = Q + STRIDE * i;
        let ty = u16::from_le_bytes([b[q], b[q + 1]]);
        let d = q + 8;
        let gpc = get32(&b, d);
        // The card's answer to this query alone (the KMD-block capture asks each type and
        // GPC in a one-query request), else the chip facts below.
        let mut one = vec![0u8; params.len()];
        one[0] = 1;
        one[Q..Q + STRIDE].copy_from_slice(&params[q..q + STRIDE]);
        if let Some(e) = t.exact.get(&(GRMGR_GET_GR_FS_INFO, one)) {
            if e.status == 0 && e.answer.len() >= Q + STRIDE {
                b[q..q + STRIDE].copy_from_slice(&e.answer[Q..Q + STRIDE]);
                types.push(format!("{ty}*"));
                continue;
            }
        }
        let status = match ty {
            1 => {
                put32(&mut b, d, f.gpcs);
                v::NV_OK
            }
            // CHIPLET_GPC_MAP, TPC_MASK, PPC_MASK: {gpcId in, value out}; no floorsweeping.
            2..=4 if gpc >= f.gpcs => NV_ERR_INVALID_ARGUMENT,
            2 => {
                put32(&mut b, d + 4, gpc);
                v::NV_OK
            }
            3 => {
                put32(&mut b, d + 4, tpc_mask);
                v::NV_OK
            }
            // Every PES of the GPC (the chip's `pes_per_gpc`).
            4 => {
                put32(&mut b, d + 4, (1u32 << t.facts.pes_per_gpc) - 1);
                v::NV_OK
            }
            // CHIPLET_SYSPIPE_MASK, CHIPLET_GRAPHICS_SYSPIPE_MASK: the one GR.
            6 | 11 => {
                put32(&mut b, d, 1);
                v::NV_OK
            }
            // PARTITION_CHIPLET_SYSPIPE_IDS: {swizzId u16, count u16, ids u8[8]}.
            7 => {
                b[d + 2..d + 4].copy_from_slice(&1u16.to_le_bytes());
                b[d + 4] = 0;
                v::NV_OK
            }
            // PROFILER_MON_GPC_MASK, GFX_CAPABLE_GPC_MASK: {swizzId, grIdx, mask out}.
            8 | 12 => {
                put32(&mut b, d + 8, gpc_mask);
                v::NV_OK
            }
            // PARTITION_SYSPIPE_ID: 0.
            9 => {
                put32(&mut b, d, 0);
                v::NV_OK
            }
            // ROP_MASK (GPC ROPs are GA10x on; Turing's are in the FBPs) and the rest.
            _ => v::NV_ERR_NOT_SUPPORTED,
        };
        put32(&mut b, q + 4, status);
        types.push(format!("{ty}"));
    }
    ok(
        b,
        t.facts.label_chip.as_str(),
        format!(
            "gr fs info: {count} queries (types {}; * the card's): {} GPCs, TPC mask {tpc_mask:#x}",
            types.join(","),
            f.gpcs
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const F: Facts = Facts {
        fb_bytes: 1 << 30,
        gpcs: 3,
        tpcs_per_gpc: 6,
    };

    fn tu106() -> &'static ChipData {
        crate::chip::by_name("tu106").unwrap().data()
    }

    /// The TU106's recording (chips/tu106/recorded-controls.tsv and `[recorded]`).
    fn card() -> &'static Recorded {
        tu106().recorded.as_ref().unwrap()
    }

    /// The module's answer on the TU106.
    fn answer(cmd: u32, params: &[u8], f: &Facts) -> Option<Answer> {
        super::answer(tu106(), cmd, params, f)
    }

    #[test]
    fn host_answers_are_recorded_in_the_table_format() {
        assert_eq!(hex_trim(&[1, 2, 0, 0]), "4:0102");
        assert_eq!(hex_trim(&[1, 2]), "0102");
        assert_eq!(unhex(&hex_trim(&[0x10, 0, 0])).unwrap(), vec![0x10, 0, 0]);
    }

    #[test]
    fn recording_preserves_zero_tails_and_both_hex_nibbles() {
        assert_eq!(hex_trim(&[]), "");
        assert_eq!(hex_trim(&[0, 0]), "2:");
        assert_eq!(hex_trim(&[0x10]), "10");
        assert_eq!(hex_trim(&[0x10, 0]), "2:10");
        assert_eq!(hex_trim(&[0, 1, 0]), "3:0001");
        // Preserve every byte value, including a final low zero nibble, through the
        // actual table parser; a large all-zero request keeps its announced length.
        for last in 0u8..=255 {
            let bytes = [0, 0xa5, last, 0, 0];
            assert_eq!(unhex(&hex_trim(&bytes)).unwrap(), bytes);
        }
        let zeros = vec![0; 54352];
        assert_eq!(hex_trim(&zeros), "54352:");
        assert_eq!(unhex(&hex_trim(&zeros)).unwrap(), zeros);
    }

    #[test]
    fn the_embedded_table_parses() {
        let t = card();
        assert!(t.exact.len() >= 15);
        // The card's bus type is PCIe (3) and its RAM type GDDR6 (0x11 recorded).
        assert_eq!(t.index[&BUS_GET_INFO_V2].get(&0), Some(&3));
        assert_eq!(t.index[&FB_GET_INFO_V2].get(&0xD), Some(&0x11));
    }

    /// The class list (0x800292, 804 bytes, all-zero request) is the card's (host RM 615: 96
    /// classes; the 610 traces have 95),
    /// among them TURING_A (0xc597) and TURING_DMA_COPY_A (0xc5b5).
    #[test]
    fn classlist_v2_is_the_cards() {
        let a = answer(0x0080_0292, &[0u8; 804], &F).unwrap();
        assert_eq!((a.status, a.params.len(), a.label), (0, 804, card().facts.label.as_str()));
        assert_eq!(get32(&a.params, 0), 96);
        let classes: Vec<u32> = (0..96).map(|i| get32(&a.params, 4 + 4 * i)).collect();
        assert!(classes.contains(&0xC597) && classes.contains(&0xC5B5));
        // A request that matches no recording is not answered here.
        assert!(answer(0x0080_0292, &[1u8; 804], &F).is_none());
    }

    /// The Windows acknowledgements: only with CARAXES_WIN_ACKS=1 ahead of the tables; the
    /// VPR caps answer is an empty range.
    #[test]
    fn windows_acks() {
        assert_eq!(overrides(0x2080_0160), std::env::var(WIN_ACKS_ENV).is_ok_and(|v| v == "1"));
        let a = answer(0x2080_0160, &[0xAAu8; 16], &F).unwrap();
        assert_eq!((a.status, a.params), (0, vec![0u8; 16]));
        assert!(answer(0x0080_1812, &[3u8; 4], &F).is_none());
        let a = answer(0x2080_1110, &[7u8; 8], &F).unwrap();
        assert_eq!((a.status, a.params), (0, vec![7u8; 8]));
    }

    /// The capture's user-client refusals do not replace the device's answers.
    #[test]
    fn permission_refusals_are_not_the_cards_answer() {
        let mut q = vec![0u8; 40];
        q[0] = 4;
        let label_chip = card().facts.label_chip.as_str();
        let a = answer(GR_GFX_POOL_QUERY_SIZE, &q, &F).unwrap();
        assert_eq!((a.status, a.label), (0, label_chip));
        let a = answer(INTERNAL_GET_ENABLED_SEC2_CLASSES, &[0u8; 3], &F).unwrap();
        assert_eq!((a.status, a.label), (0, label_chip));
    }

    #[test]
    fn engine_context_properties() {
        // The recorded zcull request (engine 8) is the card's answer.
        let mut p = vec![0u8; 12];
        p[0] = 8;
        let a = answer(FIFO_GET_ENGINE_CONTEXT_PROPERTIES, &p, &F).unwrap();
        assert_eq!((a.status, get32(&a.params, 4), get32(&a.params, 8)), (0, 0x1000, 0x78600));
        // The main GR context (what the Windows KMD asks).
        let a = answer(FIFO_GET_ENGINE_CONTEXT_PROPERTIES, &[0u8; 12], &F).unwrap();
        assert_eq!((a.status, get32(&a.params, 4), get32(&a.params, 8)), (0, 0x1000, 0xA_D400));
        p[0] = 0xB;
        let a = answer(FIFO_GET_ENGINE_CONTEXT_PROPERTIES, &p, &F).unwrap();
        assert_eq!((a.status, get32(&a.params, 8)), (0, 0x10_F300));
        p[0] = 3;
        let a = answer(FIFO_GET_ENGINE_CONTEXT_PROPERTIES, &p, &F).unwrap();
        assert!(card().gr_ctx_size(0x1A).is_none());
        assert_eq!(a.status, v::NV_ERR_NOT_SUPPORTED, "the card refuses engine 3");
        p[0] = 0x11;
        let a = answer(FIFO_GET_ENGINE_CONTEXT_PROPERTIES, &p, &F).unwrap();
        assert_eq!((a.status, get32(&a.params, 4), get32(&a.params, 8)), (0, 0x100, 0x3000), "the card's bundle CB");
        let mut q = vec![0u8; 40];
        q[0] = 8;
        let a = answer(GR_GFX_POOL_QUERY_SIZE, &q, &F).unwrap();
        assert_eq!(a.status, 0);
        let stride = card().facts.gfxp_slot_stride;
        assert_eq!((stride, get32(&a.params, 4)), (0x11_0000, stride));
        assert_eq!(u64::from_le_bytes(a.params[24..32].try_into().unwrap()), 8 * stride as u64);
        assert_eq!(answer(GR_GFX_POOL_QUERY_SIZE, &[0u8; 40], &F).unwrap().status, NV_ERR_INVALID_ARGUMENT);
        let mut g = vec![0u8; 332];
        g[0] = 1;
        g[4] = 0xA;
        let a = answer(GSS_LEGACY_GPU_59, &g, &F).unwrap();
        assert_eq!((a.status, a.params), (0, g));
        if std::env::var(LPWR_2806_ENV).is_err() {
            assert!(answer(LPWR_2806, &[0u8; 4], &F).is_none());
        }
    }

    /// The Windows KMD's three-domain request (Y0 trace) from the one-domain recordings.
    #[test]
    fn gss_clk64_combines_the_recorded_domains() {
        let mut p = vec![0u8; 520];
        put32(&mut p, 4, 3);
        for (i, d) in [1u32, 4, 8].into_iter().enumerate() {
            put32(&mut p, 8 + 16 * i, d);
        }
        let a = answer(GSS_LEGACY_CLK_64, &p, &F).unwrap();
        assert_eq!(a.status, 0);
        let w = |i: usize, k: usize| get32(&a.params, 8 + 16 * i + 4 + 4 * k);
        assert_eq!([w(0, 0), w(1, 0), w(2, 0)], [1, 0x10, 0x10_0000]);
        assert_eq!([w(0, 1), w(0, 2)], [1, 0x64]);
        put32(&mut p, 8, 2);
        assert!(answer(GSS_LEGACY_CLK_64, &p, &F).is_none());
        // clk 0x04: 48-byte entries keyed by the domain at +4.
        let mut p = vec![0u8; 1544];
        put32(&mut p, 4, 2);
        put32(&mut p, 12, 0x10);
        put32(&mut p, 60, 1);
        let a = answer(GSS_LEGACY_CLK_04, &p, &F).unwrap();
        // The frequencies are the card's at recording time (the first recording wins).
        assert_eq!(get32(&a.params, 12), 0x10);
        assert_ne!(get32(&a.params, 16), 0);
        assert_eq!(get32(&a.params, 60), 1);
        assert_ne!(get32(&a.params, 64), 0);
    }

    #[test]
    fn fb_info_sizes_are_the_emulated_fb() {
        // RAM_SIZE 7, BUS_WIDTH 0xb, RAM_TYPE 0xd, an unrecorded 0x2f, NUMA 0x3b.
        let mut p = vec![0u8; 1028];
        put32(&mut p, 0, 5);
        for (i, idx) in [7u32, 0xB, 0xD, 0x2F, 0x3B].into_iter().enumerate() {
            put32(&mut p, 4 + 8 * i, idx);
            put32(&mut p, 8 + 8 * i, 0xAAAA);
        }
        let a = answer(FB_GET_INFO_V2, &p, &F).unwrap();
        assert_eq!(a.status, 0);
        let data = |i: usize| get32(&a.params, 8 + 8 * i);
        assert_eq!(data(0), 0x10_0000, "1 GiB in KiB");
        assert_eq!(data(1), 0x100);
        assert_eq!(data(2), 0x11);
        assert_eq!(data(3), 1, "FORCED_BAR1_64KB_MAPPING_ENABLED, the card's");
        assert_eq!(data(4), 0xFFFF_FFFF);
        assert!(!a.note.contains("not recorded"), "{}", a.note);
        put32(&mut p, 0, 1);
        put32(&mut p, 4, FB_SUSPEND_RESUME_RSVD);
        let a = answer(FB_GET_INFO_V2, &p, &F).unwrap();
        assert_eq!(get32(&a.params, 8), 64 << 20, "a sixteenth of 1 GiB");
    }

    #[test]
    fn bus_info_is_pcie_without_the_hosts_topology() {
        let mut p = vec![0u8; 420];
        put32(&mut p, 0, 3);
        for (i, idx) in [0u32, 0xF, 0xB].into_iter().enumerate() {
            put32(&mut p, 4 + 8 * i, idx);
        }
        let a = answer(BUS_GET_INFO_V2, &p, &F).unwrap();
        assert_eq!(
            (get32(&a.params, 8), get32(&a.params, 16), get32(&a.params, 24)),
            (3, 0, 5)
        );
    }

    #[test]
    fn gr_fs_info_answers_every_query() {
        let mut p = vec![0u8; 1928];
        p[0] = 5;
        for (i, (ty, gpc)) in [(1u16, 0u32), (2, 2), (3, 1), (3, 3), (10, 0)]
            .into_iter()
            .enumerate()
        {
            let q = 8 + 20 * i;
            p[q..q + 2].copy_from_slice(&ty.to_le_bytes());
            put32(&mut p, q + 8, gpc);
        }
        let a = answer(GRMGR_GET_GR_FS_INFO, &p, &F).unwrap();
        let q = |i: usize, o: usize| get32(&a.params, 8 + 20 * i + o);
        assert_eq!((q(0, 4), q(0, 8)), (0, 3));
        assert_eq!((q(1, 4), q(1, 12)), (0, 2));
        assert_eq!((q(2, 4), q(2, 12)), (0, 0x3F));
        assert_eq!(q(3, 4), NV_ERR_INVALID_ARGUMENT);
        assert_eq!(q(4, 4), v::NV_ERR_NOT_SUPPORTED);
        // The recorded CUDA request (three chiplet GPC maps) gives the card's answer.
        let t = card();
        let (req, e) = t
            .exact
            .iter()
            .find(|((c, r), _)| *c == GRMGR_GET_GR_FS_INFO && r[0] == 3)
            .map(|((_, r), e)| (r.clone(), e))
            .unwrap();
        let a = answer(GRMGR_GET_GR_FS_INFO, &req, &F).unwrap();
        assert_eq!(a.params, e.answer);
        let s = gr_fs_info(t, &req, &F);
        assert_eq!(s.params, e.answer, "the synthesized answer equals the card's");
    }
}

/// `CARAXES_EMU_GR=1`: in pure emulation the kernel's GR static info (kgr.rs) comes from
/// [`EmuGrHost`] instead of the empty-GPU fallbacks (gpcMask 0). A kernel RM that allocates a
/// GR object needs `numGpcs > 0` (`_kgrAlloc`, kernel_graphics_object.c:192: otherwise
/// NV_ERR_INSUFFICIENT_RESOURCES, which is the Windows adapter start's
/// STATUS_INSUFFICIENT_RESOURCES). Off by default: with GPCs the Linux RM builds its golden
/// context channel at load, which pure emulation does not execute.
pub const EMU_GR_ENV: &str = "CARAXES_EMU_GR";

pub fn emu_gr() -> bool {
    std::env::var(EMU_GR_ENV).is_ok_and(|v| v == "1")
}

/// A stand-in for the host RM that kgr.rs asks for the public GR controls: the card's
/// recorded answers (GPC and TPC masks, global SM order, caps), the chip facts for the rest
/// (TPCs per GPC, the zcull mask, the PES per GPC, the graphics GPC/TPC info), and
/// [`Recorded::gr_ctx_size`] for the context buffers. Anything else is NOT_SUPPORTED, which
/// kgr.rs treats as it treats a host that lacks the control. Only a chip with a recording
/// has one (ctrl.rs): the label of what it builds is the chip's `label_emu_gr`.
pub struct EmuGrHost {
    pub facts: Facts,
    pub recorded: &'static Recorded,
}

impl crate::ctrl::HostRm for EmuGrHost {
    fn control(&mut self, _class: u32, cmd: u32, params: &mut [u8]) -> u32 {
        use crate::ver::common as v;
        let t = self.recorded;
        if let Some(e) = t.exact.get(&(cmd, params.to_vec())) {
            let n = params.len().min(e.answer.len());
            params[..n].copy_from_slice(&e.answer[..n]);
            return e.status;
        }
        let f = &self.facts;
        let gpc = get32(params, 0);
        match cmd {
            v::CMD_GR_GET_NUM_TPCS_FOR_GPC if gpc < f.gpcs => put32(params, 4, f.tpcs_per_gpc),
            v::CMD_GR_GET_ZCULL_MASK if gpc < f.gpcs => put32(params, 4, t.facts.zcull_mask),
            v::CMD_GPU_GET_PES_INFO if gpc < f.gpcs => {
                let hl = crate::hostabi::current();
                put32(params, hl.pes_info_num_pes, t.facts.pes_per_gpc);
                // The chip's TPCs per PES, in order.
                for tpc in 0..(f.tpcs_per_gpc as usize).min(hl.pes_info_map_len) {
                    put32(params, hl.pes_info_tpc_to_pes_map + 4 * tpc, tpc as u32 / t.facts.tpcs_per_pes);
                }
            }
            v::CMD_GR_GET_GFX_GPC_AND_TPC_INFO => {
                put32(params, v::GR_ROUTED_ARG, (1 << f.gpcs) - 1);
                put32(params, v::GR_ROUTED_OUT, f.gpcs * f.tpcs_per_gpc);
            }
            v::CMD_GR_GET_ENGINE_CONTEXT_PROPERTIES => {
                match t.gr_ctx_size(get32(params, v::PUB_CTX_PROPS_ENGINE_ID)) {
                    Some(sz) => {
                        put32(params, v::PUB_CTX_PROPS_SIZE, sz);
                        put32(params, v::PUB_CTX_PROPS_ALIGNMENT, t.gr_ctx_align(get32(params, v::PUB_CTX_PROPS_ENGINE_ID)));
                    }
                    None => return v::NV_ERR_NOT_SUPPORTED,
                }
            }
            _ => return v::NV_ERR_NOT_SUPPORTED,
        }
        v::NV_OK
    }
}

#[cfg(test)]
mod emu_gr_tests {
    use super::*;
    use crate::ver::common as v;

    /// kgr.rs through the stand-in: 3 GPCs of 6 TPCs, 36 SMs in the card's order, context
    /// buffer sizes, and FECS_EVENT not NV_U32_MAX.
    #[test]
    fn kgr_static_info_is_a_whole_tu106() {
        for g in [crate::ver::GuestAbi::V610, crate::ver::GuestAbi::V615] {
            let _g = crate::ver::TestGuest::set(g);
            kgr_static_info_case();
        }
    }

    fn kgr_static_info_case() {
        let chip = crate::fixture::rtx2070().chip.data();
        let facts = Facts { fb_bytes: 1 << 30, gpcs: 3, tpcs_per_gpc: 6 };
        let recorded = chip.recorded.as_ref().unwrap();
        let mut h: Box<dyn crate::ctrl::HostRm> = Box::new(EmuGrHost { facts, recorded });
        let l = crate::ver::layouts();
        let fs = &l.fs;
        let a = crate::kgr::answer(chip, v::CMD_INTERNAL_STATIC_KGR_GET_FLOORSWEEPING_MASKS, &vec![0; fs.params], Some(&mut h)).unwrap();
        assert_eq!(a.status, 0);
        assert_eq!(a.params.len(), fs.params);
        assert_eq!(get32(&a.params, fs.gpc_mask), 7, "{}", a.note);
        assert_eq!(get32(&a.params, fs.tpc_mask + 8), 0x3F);
        assert_eq!(get32(&a.params, fs.tpc_count + 4), 6);
        assert_eq!(get32(&a.params, fs.num_pes_per_gpc), 3);
        assert_eq!(get32(&a.params, fs.num_gfx_tpc), 18);
        let a = crate::kgr::answer(chip, v::CMD_INTERNAL_STATIC_KGR_GET_GLOBAL_SM_ORDER, &vec![0; l.sm_order_params], Some(&mut h)).unwrap();
        assert_eq!(a.params.len(), l.sm_order_params);
        assert!(a.note.contains("36 SMs"), "{}", a.note);
        let a = crate::kgr::answer(chip, v::CMD_INTERNAL_STATIC_KGR_GET_CONTEXT_BUFFERS_INFO, &vec![0; v::CTX_PARAMS], Some(&mut h)).unwrap();
        assert_eq!(get32(&a.params, 0), 0xA_D400, "the card's main context, {}", a.note);
        assert_eq!(get32(&a.params, 8 * v::CTX_ENGINE_FECS_EVENT), 0x1_0000);
    }
}

/// The TU106 answers of this module, pinned before the recorded data moved behind the chip
/// (2026-10-13): `chips/tu106/recorded-golden.tsv` was written once by the code of commit
/// df30ffd3, and [`golden::tu106_answers_are_the_pinned_ones`] compares today's answers with
/// it. Pinned per control: every row of the recorded table with its own request and the
/// synthesized answers over their inputs ([`golden::synthetic`]), for three sets of facts,
/// through `answer` and through the GR stand-in, and (`guest:` lines) through the dispatcher
/// of the RTX 2070 in pure emulation; status, parameter bytes, label and note of all of a
/// control's requests go into one FNV-1a digest.
#[cfg(test)]
mod golden {
    use super::*;
    use std::collections::BTreeMap;

    const GOLDEN: &str = include_str!("../chips/tu106/recorded-golden.tsv");
    const TSV: &str = include_str!("../chips/tu106/recorded-controls.tsv");

    fn tu106() -> &'static ChipData {
        crate::chip::by_name("tu106").unwrap().data()
    }

    pub(super) const FACTS: [Facts; 3] = [
        Facts {
            fb_bytes: 1 << 30,
            gpcs: 3,
            tpcs_per_gpc: 6,
        },
        Facts {
            fb_bytes: 8 << 30,
            gpcs: 3,
            tpcs_per_gpc: 6,
        },
        Facts {
            fb_bytes: 4 << 30,
            gpcs: 1,
            tpcs_per_gpc: 1,
        },
    ];

    fn fnv(h: u64, b: &[u8]) -> u64 {
        b.iter()
            .fold(h, |h, &x| (h ^ x as u64).wrapping_mul(0x100_0000_01b3))
    }
    const FNV_START: u64 = 0xcbf2_9ce4_8422_2325;

    /// The module's answer to one request, as the device asks for it.
    fn ask(cmd: u32, req: &[u8], f: &Facts) -> Option<Answer> {
        answer(tu106(), cmd, req, f)
    }

    fn emu_gr(facts: Facts) -> EmuGrHost {
        EmuGrHost {
            facts,
            recorded: tu106().recorded.as_ref().unwrap(),
        }
    }

    fn ctx_size(id: u32) -> Option<u32> {
        tu106().recorded.as_ref().unwrap().gr_ctx_size(id)
    }

    /// Requests the recorded table does not hold: every synthesized answer over its inputs.
    fn synthetic() -> Vec<(u32, Vec<u8>)> {
        let mut out = Vec::new();
        let words = |n: usize, w: &[(usize, u32)]| {
            let mut b = vec![0u8; n];
            for &(o, x) in w {
                put32(&mut b, o, x);
            }
            b
        };
        for id in 0..0x20 {
            out.push((FIFO_GET_ENGINE_CONTEXT_PROPERTIES, words(12, &[(0, id)])));
        }
        out.push((FIFO_GET_ENGINE_CONTEXT_PROPERTIES, words(8, &[(0, 8)])));
        for slots in [0, 1, 4, 8, 64, 1024] {
            out.push((GR_GFX_POOL_QUERY_SIZE, words(40, &[(0, slots)])));
        }
        out.push((GR_GFX_POOL_QUERY_SIZE, words(16, &[(0, 4)])));
        // The index lists: every index a request of the recorded size can name.
        for (cmd, n) in [(FB_GET_INFO_V2, 1028), (BUS_GET_INFO_V2, 420)] {
            let count = (n - 4) / 8;
            let mut b = vec![0xAAu8; n];
            put32(&mut b, 0, count as u32);
            for i in 0..count {
                put32(&mut b, 4 + 8 * i, i as u32);
            }
            out.push((cmd, b));
        }
        // GR floorsweeping: every query type for GPC 0 to 7, 96 queries.
        let mut b = vec![0u8; 1928];
        b[0] = 96;
        for i in 0..96usize {
            let q = 8 + 20 * i;
            b[q..q + 2].copy_from_slice(&((1 + i % 12) as u16).to_le_bytes());
            put32(&mut b, q + 8, (i / 12) as u32);
        }
        out.push((GRMGR_GET_GR_FS_INFO, b));
        out.push((
            GSS_LEGACY_CLK_64,
            words(520, &[(4, 3), (8, 1), (24, 4), (40, 8)]),
        ));
        out.push((GSS_LEGACY_CLK_64, words(520, &[(4, 1), (8, 2)])));
        out.push((
            GSS_LEGACY_CLK_04,
            words(1544, &[(4, 2), (12, 0x10), (60, 1)]),
        ));
        out.push((GSS_LEGACY_CLK_04, words(1544, &[(4, 1), (12, 0x77)])));
        for (cmd, n) in [
            (GPU_QUERY_FUNCTION_STATUS, 12),
            (INTERNAL_GET_ENABLED_SEC2_CLASSES, 3),
            (0x2080_0160, 16),
            (0x2080_1110, 8),
            (0x2080_1812, 4),
            (0x2080_220D, 8),
            (FIFO_WINDOWS_1111, 40),
            (GR_GFX_POOL_MANAGE[0], 24),
            (GR_GFX_POOL_MANAGE[1], 24),
            (GR_GFX_POOL_MANAGE[2], 24),
            (GSS_LEGACY_GPU_59, 332),
            (LPWR_2806, 4),
            (FB_GET_COMPBIT_STORE_INFO, 88),
            (0x0080_0292, 804),
            (0x0080_0201, 16),
            (0x2080_FFFF, 16),
        ] {
            out.push((cmd, (0..n).map(|i| 0x40 + (i % 7) as u8).collect()));
        }
        // The stand-in host of CARAXES_EMU_GR: the public GR controls kgr.rs asks.
        for gpc in 0..4 {
            out.push((v::CMD_GR_GET_NUM_TPCS_FOR_GPC, words(8, &[(0, gpc)])));
            out.push((v::CMD_GR_GET_ZCULL_MASK, words(8, &[(0, gpc)])));
            out.push((v::CMD_GPU_GET_PES_INFO, words(64, &[(0, gpc)])));
        }
        out.push((
            v::CMD_GR_GET_GFX_GPC_AND_TPC_INFO,
            vec![0u8; v::GR_ROUTED_SIZE],
        ));
        for id in 0..0x20 {
            out.push((
                v::CMD_GR_GET_ENGINE_CONTEXT_PROPERTIES,
                words(64, &[(v::PUB_CTX_PROPS_ENGINE_ID, id)]),
            ));
        }
        out
    }

    /// Every request of the pin, in order: the table's rows (also the rows the parser
    /// skips), then the synthetic ones.
    pub(super) fn requests() -> Vec<(u32, Vec<u8>)> {
        let mut out: Vec<(u32, Vec<u8>)> = TSV
            .lines()
            .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
            .map(|l| {
                let f: Vec<&str> = l.split('\t').collect();
                (num(f[0]).unwrap(), unhex(f[2]).unwrap())
            })
            .collect();
        out.extend(synthetic());
        out
    }

    /// The pin: per control (and `ctx-size` for [`gr_ctx_size`]) the number of requests and
    /// the digest of what they were answered.
    fn pin() -> BTreeMap<String, (usize, u64)> {
        use crate::ctrl::HostRm;
        let mut out: BTreeMap<String, (usize, u64)> = BTreeMap::new();
        let mut add = |key: String, parts: &[&[u8]]| {
            let e = out.entry(key).or_insert((0, FNV_START));
            e.0 += 1;
            for p in parts {
                // The length first: two buffers never run into each other.
                e.1 = fnv(fnv(e.1, &(p.len() as u64).to_le_bytes()), p);
            }
        };
        for (cmd, req) in &requests() {
            for f in &FACTS {
                let key = format!("{cmd:#010x}");
                match ask(*cmd, req, f) {
                    Some(a) => add(
                        key.clone(),
                        &[
                            req,
                            &a.status.to_le_bytes(),
                            &a.params,
                            a.label.as_bytes(),
                            a.note.as_bytes(),
                        ],
                    ),
                    None => add(key.clone(), &[req, b"none"]),
                }
                let mut p = req.clone();
                let st = emu_gr(*f).control(0x2080, *cmd, &mut p);
                add(key, &[req, &st.to_le_bytes(), &p]);
            }
        }
        for id in 0..0x40u32 {
            add(
                "ctx-size".into(),
                &[format!("{id} {:?}", ctx_size(id)).as_bytes()],
            );
        }
        // What the guest gets: each request through a fresh dispatcher of the RTX 2070 in
        // pure emulation, on the internal subdevice (a 0x2080 control) or device.
        let fx = crate::fixture::rtx2070();
        for (cmd, req) in &requests() {
            let mut d = crate::ctrl::Dispatcher::new(fx.chip.data(), &fx.identity(4 << 30), None);
            let object = if cmd >> 16 == 0x2080 {
                crate::ctrl::INTERNAL_SUBDEVICE
            } else {
                crate::ctrl::INTERNAL_DEVICE
            };
            let a = d.control(crate::ctrl::INTERNAL_CLIENT, object, *cmd, req);
            add(
                format!("guest:{cmd:#010x}"),
                &[
                    req,
                    &a.status.to_le_bytes(),
                    &a.params,
                    a.label.as_bytes(),
                    a.note.as_bytes(),
                ],
            );
        }
        out
    }

    /// Prints the pin (`cargo test -p vfio-user-nvgpu write_the_pin -- --ignored --nocapture`,
    /// the lines after `PIN`). Only for a deliberate change of the TU106 answers: the pin is
    /// the proof that a refactor changed none.
    #[test]
    #[ignore]
    fn write_the_pin() {
        for (key, (n, digest)) in pin() {
            println!("PIN\t{key}\t{n}\t{digest:016x}");
        }
    }

    #[test]
    fn tu106_answers_are_the_pinned_ones() {
        let now = pin();
        let mut pinned = 0;
        for l in GOLDEN
            .lines()
            .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        {
            let f: Vec<&str> = l.split('\t').collect();
            let (n, digest) = now
                .get(f[0])
                .unwrap_or_else(|| panic!("{}: no longer asked", f[0]));
            assert_eq!(
                (n.to_string().as_str(), format!("{digest:016x}").as_str()),
                (f[1], f[2]),
                "{}: the TU106 answers changed",
                f[0]
            );
            pinned += 1;
        }
        assert_eq!(pinned, now.len(), "every control asked is pinned");
        assert!(pinned >= 200, "{pinned} lines pinned");
    }
}

/// The chips that are not the TU106: one without a recording takes nothing from the
/// TU106's, a ladder chip takes its base's and answers the class list from its own database.
#[cfg(test)]
mod other_chips {
    use super::*;
    use crate::ctrl::{Dispatcher, INTERNAL_CLIENT, INTERNAL_DEVICE, INTERNAL_SUBDEVICE};

    fn chip(name: &str) -> &'static ChipData {
        crate::chip::by_name(name).unwrap().data()
    }

    fn classes(a: &Answer) -> Vec<u32> {
        (0..get32(&a.params, 0) as usize)
            .map(|i| get32(&a.params, 4 + 4 * i))
            .collect()
    }

    /// GB206 has no recording, and neither has GH100 on top of it: of everything the TU106
    /// is asked in the pin, only the class list is answered, from the chip's own database.
    #[test]
    fn a_chip_without_a_recording_takes_nothing_from_the_tu106() {
        for name in ["gb206", "gh100"] {
            let c = chip(name);
            assert!(c.recorded.is_none(), "{name}");
            assert!(no_recording(c).unwrap().contains(&c.short_name), "{name}");
            let mut answered = 0;
            for (cmd, req) in golden::requests() {
                for f in &golden::FACTS {
                    let Some(a) = answer(c, cmd, &req, f) else {
                        continue;
                    };
                    assert_eq!(
                        (cmd, a.label),
                        (GPU_GET_CLASSLIST_V2, LABEL_CLASSES),
                        "{name}"
                    );
                    let mut own = c.classes.as_ref().unwrap().ids.clone();
                    own.sort_unstable();
                    assert_eq!((a.status, classes(&a)), (v::NV_OK, own), "{name}");
                    assert!(a.params[4 + 4 * classes(&a).len()..]
                        .iter()
                        .all(|b| *b == 0));
                    answered += 1;
                }
            }
            // The three class list requests of the pin (the table's two rows, the synthetic
            // one), for a chip with a class database.
            let want = if c.classes.is_some() {
                3 * golden::FACTS.len()
            } else {
                0
            };
            assert_eq!(answered, want, "{name}");
            assert!(
                class_list(c, GPU_GET_CLASSLIST_V2, &[0u8; 8]).is_none(),
                "a short block"
            );
        }
        assert!(no_recording(chip("tu106")).is_none());
    }

    /// The same through the dispatcher: no answer of a GB206 carries a label of the TU106's
    /// recording, and what stays unanswered says why in its note.
    #[test]
    fn the_gb206_guest_is_refused_not_answered_from_the_tu106() {
        let fx = crate::fixture::rtx5060ti();
        let tu = &chip("tu106").recorded.as_ref().unwrap().facts;
        let (mut refused, mut asked) = (0, 0);
        for (cmd, req) in golden::requests() {
            let mut d = Dispatcher::new(fx.chip.data(), &fx.identity(4 << 30), None);
            let object = if cmd >> 16 == 0x2080 {
                INTERNAL_SUBDEVICE
            } else {
                INTERNAL_DEVICE
            };
            let a = d.control(INTERNAL_CLIENT, object, cmd, &req);
            for l in [&tu.label, &tu.label_chip, &tu.label_emu_gr] {
                assert_ne!(a.label, l.as_str(), "{cmd:#x}");
            }
            assert!(
                !a.note.contains("recorded answer,") && !a.note.contains("from the recordings"),
                "{cmd:#x}: {}",
                a.note
            );
            asked += 1;
            if a.note.contains("no recorded answers for GB206") {
                assert_eq!(a.status, v::NV_ERR_NOT_SUPPORTED, "{cmd:#x}");
                refused += 1;
            }
        }
        assert!(
            refused * 2 > asked,
            "{refused} of {asked} refused with the note"
        );
        // The class list the guest reads is GB206's own: the 128 classes of its database.
        let mut d = Dispatcher::new(fx.chip.data(), &fx.identity(4 << 30), None);
        let a = d.control(
            INTERNAL_CLIENT,
            INTERNAL_DEVICE,
            GPU_GET_CLASSLIST_V2,
            &[0u8; 804],
        );
        let list = classes(&a);
        assert_eq!(
            (a.status, a.label, list.len()),
            (v::NV_OK, LABEL_CLASSES, 128),
            "{}",
            a.note
        );
        assert!(list.contains(&0xCA6F) && !list.contains(&0xC597) && list.is_sorted());
        assert!(describe(fx.chip.data()).starts_with("none for GB206"));
        assert!(describe(chip("tu106")).contains("recorded requests"));
    }

    /// The ladder chips over the TU106, request by request of the pin: every chip answers
    /// what the TU106 answers, and each answer says whose it is. The class list and the SEC2
    /// classes are the chip's own (its class database); what holds no card value is the
    /// device's; everything else is the TU106 capture's and labelled as borrowed, except on
    /// the TU106 as a virtual function, which is the captured chip.
    #[test]
    fn a_ladder_chip_says_what_is_its_own_and_what_is_borrowed() {
        let tu = chip("tu106");
        let own = &tu.recorded.as_ref().unwrap().facts;
        for (name, count, borrows) in [
            ("tu104", 101, true),
            ("tu106vf", 101, false),
            ("ga106", 116, true),
            ("ad106", 117, true),
            ("ga100", 103, true),
        ] {
            let c = chip(name);
            let t = c.recorded.as_ref().unwrap();
            assert_eq!(
                t.borrowed_from.as_deref(),
                borrows.then_some("TU106"),
                "{name}"
            );
            assert!(!t.has(GPU_GET_CLASSLIST_V2), "{name}");
            // The class list's two rows carry one request.
            assert_eq!(t.len() + 1, tu.recorded.as_ref().unwrap().len(), "{name}");
            let borrowed = format!(
                "borrowed from the TU106 capture, not {}'s own: ",
                c.short_name
            );
            for l in [&t.facts.label, &t.facts.label_chip, &t.facts.label_emu_gr] {
                assert_eq!(l.starts_with(&borrowed), borrows, "{name}: {l}");
            }
            let (mut device, mut classes_own, mut card) = (Vec::new(), Vec::new(), 0);
            for (cmd, req) in golden::requests() {
                for f in &golden::FACTS {
                    let (theirs, base) = (answer(c, cmd, &req, f), answer(tu, cmd, &req, f));
                    if cmd == GPU_GET_CLASSLIST_V2 {
                        // Its own list for any request; the TU106 answers the recorded one.
                        let a = theirs.unwrap();
                        assert_eq!(
                            (a.label, classes(&a).len()),
                            (LABEL_CLASSES, count),
                            "{name}"
                        );
                        let turing = name.starts_with("tu");
                        assert!(classes(&a).contains(&c.channel.gpfifo), "{name}");
                        assert_eq!(classes(&a).contains(&0xC597), turing, "{name}: TURING_A");
                        continue;
                    }
                    let (Some(a), Some(b)) = (theirs, base) else {
                        assert!(
                            answer(c, cmd, &req, f).is_none() && answer(tu, cmd, &req, f).is_none()
                        );
                        continue;
                    };
                    assert_eq!(
                        (a.status, &a.params),
                        (b.status, &b.params),
                        "{name} {cmd:#x}"
                    );
                    if !borrows {
                        assert_eq!((a.label, &a.note), (b.label, &b.note), "{name} {cmd:#x}");
                    } else if a.label == LABEL_DEVICE {
                        assert_eq!(b.label, own.label_chip, "{name} {cmd:#x}");
                        device.push(cmd);
                    } else if a.label == LABEL_CLASSES {
                        classes_own.push(cmd);
                    } else {
                        assert_eq!(a.label, format!("{borrowed}{}", b.label), "{name} {cmd:#x}");
                        card += 1;
                    }
                }
            }
            if borrows {
                device.sort_unstable();
                device.dedup();
                classes_own.dedup();
                assert_eq!(
                    device,
                    [
                        0x2080_0160, // GPU_GET_VPR_CAPS
                        0x2080_0173, // GPU_QUERY_FUNCTION_STATUS
                        0x2080_1110, // FIFO_CONFIG_CTXSW_TIMEOUT
                        FIFO_WINDOWS_1111,
                        GR_GFX_POOL_MANAGE[0],
                        GR_GFX_POOL_MANAGE[1],
                        GR_GFX_POOL_MANAGE[2],
                        0x2080_1812, // BUS_SERVICE_GPU_MULTIFUNC_STATE
                        0x2080_220D, // SET_RC_RECOVERY
                    ],
                    "{name}"
                );
                assert_eq!(classes_own, [INTERNAL_GET_ENABLED_SEC2_CLASSES], "{name}");
                assert!(card > 1000, "{name}: {card} borrowed answers");
            }
        }
    }

    /// The same through the dispatcher and the GR stand-in: a GA106 guest reads the RTX
    /// 2070's answer under a label that says it is borrowed.
    #[test]
    fn the_ga106_guest_reads_borrowed_answers_as_borrowed() {
        let (c, tu) = (chip("ga106"), chip("tu106"));
        let fx = crate::fixture::rtx2070();
        // FB_GET_INFO_V2 RAM_TYPE: the card's GDDR6, which only a capture gives.
        let mut p = vec![0u8; 1028];
        put32(&mut p, 0, 1);
        put32(&mut p, 4, 0xD);
        let mut answers = Vec::new();
        for chip in [c, tu] {
            let mut d = Dispatcher::new(chip, &fx.identity(4 << 30), None);
            answers.push(d.control(INTERNAL_CLIENT, INTERNAL_SUBDEVICE, FB_GET_INFO_V2, &p));
        }
        assert_eq!(answers[0].params, answers[1].params);
        assert_eq!(
            answers[0].label,
            format!(
                "borrowed from the TU106 capture, not GA106's own: {}",
                answers[1].label
            )
        );
        assert!(describe(c).contains("borrowed from the TU106 capture"));
        assert!(describe(c).contains("the class list is the chip's own (116 classes)"));
        // The SEC2 classes come from the GA106 class database; a chip that lists
        // HOPPER_SEC2_WORK_LAUNCH_A (GB206) is not answered.
        let a = answer(
            c,
            INTERNAL_GET_ENABLED_SEC2_CLASSES,
            &[0xAA; 3],
            &golden::FACTS[0],
        )
        .unwrap();
        assert_eq!(
            (a.status, a.params.as_slice(), a.label),
            (0, &[0u8; 3][..], LABEL_CLASSES)
        );
        assert!(a.note.contains("116 classes of GA106"), "{}", a.note);
        assert!(sec2_classes(chip("gb206"), INTERNAL_GET_ENABLED_SEC2_CLASSES, &[0; 3]).is_none());
    }

    /// The recording and its facts come together (chip/mod.rs).
    #[test]
    fn a_recording_needs_its_facts() {
        use crate::chip::{tu106, ChipFiles};
        let e = ChipData::load(&ChipFiles {
            recorded: None,
            ..tu106::FILES
        })
        .unwrap_err();
        assert!(e.contains("no recorded-controls.tsv"), "{e}");
        let bare = tu106::FILES.chip.split("\n[recorded]").next().unwrap();
        let e = ChipData::load(&ChipFiles {
            chip: bare,
            ..tu106::FILES
        })
        .unwrap_err();
        assert!(e.contains("needs the [recorded] table"), "{e}");
        let bad = ChipFiles {
            recorded: Some("0x1\t0x0\tzz\t00\tx"),
            ..tu106::FILES
        };
        assert!(ChipData::load(&bad)
            .unwrap_err()
            .contains("recorded-controls.tsv:1"));
    }
}
