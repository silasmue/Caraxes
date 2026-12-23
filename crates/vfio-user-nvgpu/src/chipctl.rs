// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The two table-driven rules of the GSP control surface (docs/caraxes/gsp-surface.md §3):
//!
//! * **Category E, one refusal per feature family.** The controls a stock client never
//!   sends to this chip (NVLink, vGPU, MIG, Confidential Computing, ...) are listed per
//!   family in the driver version's generated surface table (`src/ver/v<major>/surface.rs`,
//!   caraxes/tools/gsp-tables.py); the chip file names the families the chip lacks
//!   (`chips/<chip>/chip.toml` `[features]`, decision D14), and their controls are answered
//!   NOT_SUPPORTED with the D9 label [`REFUSED`]. Where the real card answers one of them
//!   NV_OK with an empty result instead, the chip file lists it under `empty_ok` and the
//!   answer is a zeroed block with the chip file's label.
//! * **Category A, pure chip data.** `chips/<chip>/controls.toml` lists controls whose
//!   answer is a fixed parameter block; fields are named, and resolved to offsets through
//!   the version's compiler-measured layout table (`src/ver/v<major>/ctrl_layouts.rs`,
//!   caraxes/tools/ctrl-layouts.py), never typed as numbers.
//!
//! Both rules run in `Dispatcher::control` (ctrl.rs) after the display, kgr, cuda, uvm and
//! nvml handlers and before the match of ctrl.rs; the tables are checked at load against
//! the generated surface, so neither rule takes a control another handler answers.
//!
//! A third table answers nothing: `gsp/<image>-controls-<driver>.tsv` ([`GspControls`])
//! lists the controls a GSP-RM image exports with their parameter sizes and flags, one table
//! per image for every chip the image serves (`gsp_image` of chip.toml), and a refusal of
//! ctrl.rs names what the chip's firmware has for the control.
//!
//! The category D controls that belong to E or A (docs/caraxes/gsp-plan/d-device-model.md
//! §7) join both rules: their families (`Abi::d_families`, generated from d-controls.tsv
//! into `src/ver/v<major>/dmodel.rs`) are named in `[features]` like the others, and
//! controls.toml takes the D rows the plan moves to A.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::ctrl::Answer;
use crate::ver::{common as v, Abi};

/// The D9 label of a category E refusal.
pub const REFUSED: &str = "refused (feature absent on this chip)";
/// The D9 label of a control of an absent family the plan acknowledges (the kernel asserts
/// on a failure or ignores the status; `Abi::d_e_ack`).
pub const ACKED: &str = "synthesized (acknowledged, no effect; feature absent on this chip)";

// ---------------------------------------------------------------------------------
// Category E: the feature families.

/// `[features]` of chip.toml.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeaturesFile {
    /// Families the chip lacks: their controls are refused.
    pub absent: Vec<String>,
    /// Families the chip has: their controls go to the other handlers (and today end
    /// unanswered). Every family of the driver version is in exactly one of the lists.
    #[serde(default)]
    pub present: Vec<String>,
    /// Controls of absent families the real card answers NV_OK with an empty result.
    #[serde(default)]
    pub empty_ok: Vec<EmptyOkFile>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmptyOkFile {
    pub name: String,
    pub label: String,
}

/// The resolved feature families of a chip for the guest ABI in force.
#[derive(Clone, Debug, Default)]
pub struct Features {
    pub absent: Vec<&'static str>,
    /// Control id -> (family, control name), for the controls answered [`REFUSED`].
    pub refused: BTreeMap<u32, (&'static str, &'static str)>,
    /// Control id -> (family, control name, label), answered NV_OK with zeros.
    pub empty_ok: BTreeMap<u32, (&'static str, &'static str, String)>,
    /// Control id -> (family, control name), answered NV_OK with the request echoed.
    pub acked: BTreeMap<u32, (&'static str, &'static str)>,
}

impl Features {
    /// Resolve `f` against the families of `abi`: every family must be named absent or
    /// present, no unknown name, and every `empty_ok` control must belong to an absent
    /// family.
    pub fn resolve(abi: &'static Abi, f: &FeaturesFile) -> Result<Features, String> {
        let families = || abi.families.iter().chain(abi.d_families);
        for n in f.absent.iter().chain(&f.present) {
            if !families().any(|fam| fam.name == n) {
                return Err(format!(
                    "[features]: {n:?} is no feature family of driver {} ({})",
                    abi.driver,
                    families().map(|f| f.name).collect::<Vec<_>>().join(", ")
                ));
            }
        }
        let mut out = Features::default();
        for fam in families() {
            let a = f.absent.iter().any(|n| n == fam.name);
            let p = f.present.iter().any(|n| n == fam.name);
            if a == p {
                return Err(format!(
                    "[features]: family {:?} must be named in exactly one of absent and present",
                    fam.name
                ));
            }
            if a {
                out.absent.push(fam.name);
                for &(id, name) in fam.controls {
                    out.refused.insert(id, (fam.name, name));
                }
            }
        }
        for e in &f.empty_ok {
            let (id, (fam, name)) = out
                .refused
                .iter()
                .find(|(_, (_, n))| *n == e.name)
                .map(|(id, x)| (*id, *x))
                .ok_or_else(|| {
                    format!("[features] empty_ok: {:?} is in no absent family", e.name)
                })?;
            out.refused.remove(&id);
            out.empty_ok.insert(id, (fam, name, e.label.clone()));
        }
        for id in abi.d_e_ack {
            if let Some(x) = out.refused.remove(id) {
                out.acked.insert(*id, x);
            }
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------------
// Category A: the chip-data table.

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlsFile {
    #[serde(default)]
    control: Vec<ControlFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlFile {
    name: String,
    params: String,
    label: String,
    #[serde(default)]
    inputs: Vec<String>,
    #[serde(default)]
    fields: BTreeMap<String, Value>,
    #[serde(default)]
    case: Vec<CaseFile>,
    /// "NOT_SUPPORTED" where the chip's RM refuses the control; default NV_OK.
    status: Option<String>,
    /// The guest ABIs the entry applies to; default all.
    abi: Option<Vec<String>>,
    /// The inventory's category of a control the GSP plan found to be chip or board data
    /// (docs/caraxes/gsp-plan/b-host-forwardable.md §3 S: "B"); the entry must name it.
    moved_from: Option<String>,
    /// An open row: the control belongs here, but its value is in neither the chip files
    /// nor the card's captured facts yet; the text names the source that would supply it.
    /// Checked (the name must be a control this table may take), not answered.
    open: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseFile {
    when: BTreeMap<String, u64>,
    #[serde(default)]
    fields: BTreeMap<String, Value>,
    label: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Value {
    Int(u64),
    /// "ENUM:NAME" of a driver enum the version module knows.
    Name(String),
}

/// A scalar in the parameter block: (offset, size).
type Slot = (usize, usize);

#[derive(Clone, Debug)]
struct Case {
    when: Vec<(Slot, u64)>,
    fields: Vec<(Slot, u64)>,
    label: Option<String>,
}

/// One resolved table entry.
#[derive(Clone, Debug)]
pub struct ControlEntry {
    pub id: u32,
    pub name: &'static str,
    pub params: &'static str,
    pub size: usize,
    inputs: Vec<Slot>,
    fields: Vec<(Slot, u64)>,
    cases: Vec<Case>,
    status: u32,
    label: String,
}

/// A chip's category A table for one guest ABI.
#[derive(Clone, Debug, Default)]
pub struct ControlTable {
    pub entries: BTreeMap<u32, ControlEntry>,
    /// The open rows (id, name): listed, not answered.
    pub open: Vec<(u32, &'static str)>,
}

fn enum_value(name: &str) -> Result<u64, String> {
    let (table, key) = name
        .split_once(':')
        .ok_or_else(|| format!("value {name:?} is neither a number nor ENUM:NAME"))?;
    let t = match table {
        "NV2080_ENGINE_TYPE" => v::NV2080_ENGINE_TYPES,
        "RM_ENGINE_TYPE" => v::RM_ENGINE_TYPES,
        "MC_ENGINE_IDX" => v::MC_ENGINE_IDX,
        "NV2080_INTR_CATEGORY" => v::INTR_CATEGORIES,
        other => {
            return Err(format!(
                "{other:?} is no driver enum the version module knows"
            ))
        }
    };
    v::lookup(t, key)
        .map(u64::from)
        .ok_or_else(|| format!("{table} has no {key:?} in driver {}", crate::ver::layouts().driver))
}

fn slot_value(
    layout: &crate::ver::CtrlLayout,
    path: &str,
    val: &Value,
) -> Result<(Slot, u64), String> {
    let slot = layout.resolve(path)?;
    let x = match val {
        Value::Int(i) => *i,
        Value::Name(n) => enum_value(n)?,
    };
    if slot.1 < 8 && x >> (8 * slot.1) != 0 {
        return Err(format!(
            "{}: {x:#x} does not fit the {} bytes of {path}",
            layout.name, slot.1
        ));
    }
    Ok((slot, x))
}

impl ControlTable {
    /// Parse and resolve a chip's controls.toml against the tables of `abi`. Every entry
    /// must name a routed category A control no other handler answers, a parameter struct
    /// the ABI lays out, and only fields that struct has.
    pub fn resolve(abi: &'static Abi, text: &str) -> Result<ControlTable, String> {
        let file: ControlsFile = toml::from_str(text).map_err(|e| format!("controls.toml: {e}"))?;
        let mut out = ControlTable::default();
        for c in file.control {
            if c.abi
                .as_ref()
                .is_some_and(|a| !a.iter().any(|x| x == abi.name))
            {
                continue;
            }
            let err = |e: String| format!("controls.toml {} (guest ABI {}): {e}", c.name, abi.name);
            let r = abi
                .routed(&c.name)
                .ok_or_else(|| err("not a control that reaches GSP".into()))?;
            let moved = c
                .moved_from
                .as_deref()
                .is_some_and(|m| m == "B" && r.category == 'B');
            if c.moved_from.is_some() && !moved {
                return Err(err(format!(
                    "moved_from {:?}, but the inventory says category {}",
                    c.moved_from, r.category
                )));
            }
            // The category D rows the plan moves to A (d-controls.tsv `reclass`).
            let d_to_a = r.category == 'D' && abi.d_rule(r.id).is_some_and(|d| d.reclass == 'A');
            if (r.category != 'A' && !moved && !d_to_a) || r.other {
                return Err(err(format!(
                    "category {}{}, not an unanswered category A control",
                    r.category,
                    if r.other {
                        ", answered by another handler"
                    } else {
                        ""
                    }
                )));
            }
            if let Some(src) = &c.open {
                if src.trim().is_empty() {
                    return Err(err("an open row must name the source of its value".into()));
                }
                out.open.push((r.id, r.name));
                continue;
            }
            let layout = abi
                .layout(&c.params)
                .ok_or_else(|| err(format!("no layout of {} (rerun ctrl-layouts.py)", c.params)))?;
            let fields = |m: &BTreeMap<String, Value>| {
                m.iter()
                    .map(|(p, x)| slot_value(layout, p, x))
                    .collect::<Result<Vec<_>, String>>()
            };
            let cases = c
                .case
                .iter()
                .map(|k| {
                    Ok(Case {
                        when: k
                            .when
                            .iter()
                            .map(|(p, x)| slot_value(layout, p, &Value::Int(*x)))
                            .collect::<Result<_, String>>()?,
                        fields: fields(&k.fields)?,
                        label: k.label.clone(),
                    })
                })
                .collect::<Result<Vec<_>, String>>()
                .map_err(err)?;
            let status = match c.status.as_deref() {
                None | Some("OK") => v::NV_OK,
                Some("NOT_SUPPORTED") => v::NV_ERR_NOT_SUPPORTED,
                Some(s) => {
                    return Err(err(format!("status {s:?} is neither OK nor NOT_SUPPORTED")))
                }
            };
            let entry = ControlEntry {
                id: r.id,
                name: r.name,
                params: layout.name,
                size: layout.size,
                inputs: c
                    .inputs
                    .iter()
                    .map(|p| layout.resolve(p))
                    .collect::<Result<_, _>>()
                    .map_err(err)?,
                fields: fields(&c.fields).map_err(err)?,
                cases,
                status,
                label: c.label,
            };
            if out.entries.insert(r.id, entry).is_some() {
                return Err(err("listed twice".into()));
            }
        }
        Ok(out)
    }

    /// The table's answer to `cmd`: (status, parameter block of the request's size,
    /// label), or `None` when the table has no entry or no case matches the request.
    pub fn answer(&self, cmd: u32, params: &[u8]) -> Option<(u32, Vec<u8>, &str)> {
        let e = self.entries.get(&cmd)?;
        let n = params.len();
        if e.status != v::NV_OK {
            return Some((e.status, params.to_vec(), &e.label));
        }
        let read = |(off, size): Slot| -> Option<u64> {
            let b = params.get(off..off + size)?;
            let mut w = [0u8; 8];
            w[..size].copy_from_slice(b);
            Some(u64::from_le_bytes(w))
        };
        let case = if e.cases.is_empty() {
            None
        } else {
            Some(
                e.cases
                    .iter()
                    .find(|k| k.when.iter().all(|&(s, x)| read(s) == Some(x)))?,
            )
        };
        let mut b = vec![0u8; n.max(e.size)];
        for &(off, size) in &e.inputs {
            if let Some(src) = params.get(off..off + size) {
                b[off..off + size].copy_from_slice(src);
            }
        }
        for &((off, size), x) in e.fields.iter().chain(case.iter().flat_map(|k| &k.fields)) {
            b[off..off + size].copy_from_slice(&x.to_le_bytes()[..size]);
        }
        b.truncate(n);
        let label = case.and_then(|k| k.label.as_deref()).unwrap_or(&e.label);
        Some((v::NV_OK, b, label))
    }
}

// ---------------------------------------------------------------------------------
// The chip's GSP-RM control table.

/// One control the chip's GSP-RM image exports: the interface facts of its
/// `NVOC_EXPORTED_METHOD_DEF` (src/nvidia/inc/libraries/nvoc/runtime.h of the open tree).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GspControl {
    /// `paramSize`.
    pub size: usize,
    /// `flags`: RMCTRL_FLAGS_* (src/nvidia/inc/kernel/rmapi/control.h).
    pub flags: u32,
    /// `accessRight`.
    pub access: u32,
}

/// `gsp/<image>-controls-<driver>.tsv` (caraxes/tools/gsp-controls.py): every RM control
/// one GSP-RM image of one driver version exports. It answers nothing; it says of a control
/// the device refuses whether the chip's firmware has it and with which parameter size
/// ([`firmware_note`]).
#[derive(Clone, Debug)]
pub struct GspControls {
    /// The image, as chip.toml `gsp_image` names it: `gsp_<image>.bin`.
    pub image: &'static str,
    /// The driver version of the image.
    pub driver: &'static str,
    pub controls: BTreeMap<u32, GspControl>,
}

/// The images the device has tables of: (image, [(driver, table)]). Which chip loads which
/// image is the open tree's chip-family table (nv_firmware_get_chip_family and
/// nv_firmware_for_chip_family, src/nvidia/arch/nvalloc/common/inc of 615.71.09); each
/// chip.toml names its image with the lines that say so.
const GSP_IMAGES: &[(&str, &[(&str, &str)])] = &[
    (
        "tu10x",
        &[
            ("615.71.09", include_str!("../gsp/tu10x-controls-615.71.09.tsv")),
            ("620.85.02", include_str!("../gsp/tu10x-controls-620.85.02.tsv")),
        ],
    ),
    (
        "ga10x",
        &[
            ("615.71.09", include_str!("../gsp/ga10x-controls-615.71.09.tsv")),
            ("620.85.02", include_str!("../gsp/ga10x-controls-620.85.02.tsv")),
        ],
    ),
];

impl GspControls {
    /// The tables of image `name`, one per driver version, parsed once and shared by the
    /// chips the image serves.
    pub fn of_image(name: &str) -> Result<&'static [GspControls], String> {
        type Tables = Vec<Result<Vec<GspControls>, String>>;
        static TABLES: std::sync::OnceLock<Tables> = std::sync::OnceLock::new();
        let i = GSP_IMAGES
            .iter()
            .position(|(image, _)| *image == name)
            .ok_or_else(|| {
                format!(
                    "gsp_image {name:?}: no control table of that image ({})",
                    GSP_IMAGES
                        .iter()
                        .map(|(image, _)| *image)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;
        let tables = TABLES.get_or_init(|| {
            GSP_IMAGES
                .iter()
                .map(|(image, versions)| {
                    versions
                        .iter()
                        .map(|(driver, text)| GspControls::parse(image, driver, text))
                        .collect()
                })
                .collect()
        });
        tables[i].as_deref().map_err(String::clone)
    }

    /// Parse the table: `id size flags access name` rows, `#` comments.
    pub fn parse(image: &'static str, driver: &'static str, text: &str) -> Result<Self, String> {
        let mut controls = BTreeMap::new();
        for (n, line) in text.lines().enumerate() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let bad = || format!("gsp/{image}-controls-{driver}.tsv:{}: malformed", n + 1);
            let hex = |s: &str| u32::from_str_radix(s.trim_start_matches("0x"), 16).ok();
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() != 5 {
                return Err(bad());
            }
            let c = GspControl {
                size: f[1].parse().map_err(|_| bad())?,
                flags: hex(f[2]).ok_or_else(bad)?,
                access: hex(f[3]).ok_or_else(bad)?,
            };
            if controls.insert(hex(f[0]).ok_or_else(bad)?, c).is_some() {
                return Err(format!(
                    "gsp/{image}-controls-{driver}.tsv:{}: listed twice",
                    n + 1
                ));
            }
        }
        Ok(GspControls {
            image,
            driver,
            controls,
        })
    }

    /// What the chip's firmware says of `cmd`, for the note of a refusal: its parameter
    /// size and flags, a size the request does not have, or that it has no such control.
    fn note(&self, chip: &str, cmd: u32, len: usize) -> String {
        match self.controls.get(&cmd) {
            Some(c) => format!(
                "; the {chip} GSP-RM (gsp_{}.bin of {}) has this control: {} bytes{}, flags {:#x}, access right {:#x}",
                self.image,
                self.driver,
                c.size,
                if c.size == len { String::new() } else { format!(" (the request has {len})") },
                c.flags,
                c.access
            ),
            None => format!(
                "; the {chip} GSP-RM (gsp_{}.bin of {}) has no control {cmd:#x}",
                self.image, self.driver
            ),
        }
    }
}

/// [`GspControls::note`] of the table of the guest's driver. `None` when the device has no
/// table of it: its ids may name other controls.
pub fn firmware_note(tables: &[GspControls], chip: &str, cmd: u32, len: usize) -> Option<String> {
    let driver = crate::ver::layouts().driver;
    tables.iter().find(|t| t.driver == driver).map(|t| t.note(chip, cmd, len))
}

// ---------------------------------------------------------------------------------
// The dispatch hook.

/// Why a family stays refused on every chip, where the reason is not the chip's silicon
/// (docs/caraxes/limits-mig-ecc-vgpu.md, vGPU).
fn why_absent(family: &str) -> &'static str {
    match family {
        // Only a vGPU host (the vgpu-kvm build) or a vGPU guest sends these; the open
        // driver compiles both out (os_is_vgx_hyper and os_is_grid_supported are FALSE
        // without NV_VGX_HYPER / NV_GRID_BUILD, kernel-open/nvidia/os-interface.c:1517-1552
        // of 615.71.09), and the guest's device is no SR-IOV physical function a host
        // could split (the device isolation rules, docs/caraxes/README.md).
        "vgpu" | "vgpu_paths" => {
            "; vGPU host and SR-IOV paths: the open driver builds neither a vGPU host nor a \
             vGPU guest (os-interface.c:1517-1552 of 615), and this device is no PF to split"
        }
        _ => "",
    }
}

/// The answer of the two rules to `cmd`, or `None` when neither takes it.
pub fn answer(chip: &'static crate::chip::ChipData, cmd: u32, params: &[u8]) -> Option<Answer> {
    if let Some(&(family, name)) = chip.features().refused.get(&cmd) {
        return Some(Answer {
            status: v::NV_ERR_NOT_SUPPORTED,
            params: params.to_vec(),
            label: REFUSED,
            note: format!(
                "{name} ({cmd:#x}): feature family {family} absent on {}{}",
                chip.name,
                why_absent(family)
            ),
        });
    }
    if let Some(&(family, name)) = chip.features().acked.get(&cmd) {
        return Some(Answer {
            status: v::NV_OK,
            params: params.to_vec(),
            label: ACKED,
            note: format!(
                "{name} ({cmd:#x}): family {family} absent on {}, acknowledged (d-controls.tsv ACK)",
                chip.name
            ),
        });
    }
    if let Some((family, name, label)) = chip.features().empty_ok.get(&cmd) {
        return Some(Answer {
            status: v::NV_OK,
            params: vec![0u8; params.len()],
            label: label.as_str(),
            note: format!(
                "{name} ({cmd:#x}): family {family} absent, NV_OK empty as the card answers"
            ),
        });
    }
    let (status, b, label) = chip.controls().answer(cmd, params)?;
    let e = &chip.controls().entries[&cmd];
    Some(Answer {
        status,
        params: b,
        label,
        note: format!("{} ({cmd:#x}): chip table, {}", e.name, e.params),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctrl::{Dispatcher, HostRm, INTERNAL_CLIENT, INTERNAL_SUBDEVICE};
    use crate::ver::ABIS;

    const TU106_CONTROLS: &str = include_str!("../chips/tu106/controls.toml");

    fn tu106() -> &'static crate::chip::ChipData {
        crate::chip::by_name("tu106").unwrap().data()
    }

    /// The chip loads before a guest shows its ABI, so its category E and A tables are
    /// resolved for every guest ABI and read for the one in force.
    #[test]
    fn chip_tables_follow_the_guest_abi() {
        use crate::ver::{Abi, GuestAbi, TestGuest};
        for chip in ["tu106", "gb206"] {
            let c = crate::chip::by_name(chip).unwrap().data();
            for g in GuestAbi::ALL {
                let _g = TestGuest::set(g);
                assert!(std::ptr::eq(c.features(), c.features_by_abi.of(Abi::of(g))), "{chip} {g:?}");
                assert!(std::ptr::eq(c.controls(), c.controls_by_abi.of(Abi::of(g))), "{chip} {g:?}");
            }
            assert!(!std::ptr::eq(
                c.controls_by_abi.of(&ABIS[0]),
                c.controls_by_abi.of(&ABIS[1])
            ));
        }
    }

    fn features_file() -> FeaturesFile {
        let t: toml::Table = toml::from_str(include_str!("../chips/tu106/chip.toml")).unwrap();
        t["features"].clone().try_into().unwrap()
    }

    /// Records every control that reaches the host.
    struct Rec(std::sync::Arc<std::sync::Mutex<Vec<u32>>>);
    impl HostRm for Rec {
        fn control(&mut self, _: u32, cmd: u32, _: &mut [u8]) -> u32 {
            self.0.lock().unwrap().push(cmd);
            v::NV_OK
        }
    }

    fn dispatcher(
        chip: &'static crate::chip::ChipData,
        host: Option<Box<dyn HostRm>>,
    ) -> Dispatcher {
        let f = crate::fixture::rtx2070();
        Dispatcher::new(chip, &f.identity(4 << 30), host)
    }

    /// The family table covers exactly the inventory's category E count of the tree it
    /// was generated from, without an id twice, for every guest ABI.
    #[test]
    fn families_cover_the_inventory_e_count() {
        for abi in ABIS {
            let ids: Vec<u32> = abi
                .families
                .iter()
                .flat_map(|f| f.controls.iter().map(|c| c.0))
                .collect();
            let set: std::collections::BTreeSet<u32> = ids.iter().copied().collect();
            assert_eq!(set.len(), ids.len(), "{}: an id in two families", abi.name);
            assert_eq!(ids.len(), abi.e_inventory, "{}", abi.name);
            for f in abi.families {
                assert!(
                    !f.headers.is_empty(),
                    "{}: {} cites no header",
                    abi.name,
                    f.name
                );
                for &(id, name) in f.controls {
                    let r = abi.routed(name).unwrap();
                    assert_eq!((r.id, r.category, r.other), (id, 'E', false), "{name}");
                }
            }
        }
        assert_eq!((ABIS[0].e_inventory, ABIS[1].e_inventory), (189, 200));
        // TU106 lacks every family, so the chip's rule covers the whole E count and the
        // D rows that belong to E.
        let f = &tu106().features();
        let abi = Abi::active();
        let d_e = abi
            .d_families
            .iter()
            .map(|f| f.controls.len())
            .sum::<usize>();
        assert_eq!(
            f.refused.len() + f.empty_ok.len() + f.acked.len(),
            abi.e_inventory + d_e
        );
        assert_eq!(f.acked.len(), abi.d_e_ack.len());
    }

    /// Every id of the family list resolves to the rule through the dispatcher, and none
    /// of them reaches the host.
    #[test]
    fn every_family_id_is_refused() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut d = dispatcher(tu106(), Some(Box::new(Rec(seen.clone()))));
        let f = &tu106().features();
        for fam in Abi::active().families {
            for &(id, name) in fam.controls {
                let a = d.control(INTERNAL_CLIENT, INTERNAL_SUBDEVICE, id, &[0xA5; 24]);
                if let Some((_, _, label)) = f.empty_ok.get(&id) {
                    assert_eq!(
                        (a.status, a.label, &a.params[..]),
                        (v::NV_OK, label.as_str(), &[0u8; 24][..]),
                        "{name}"
                    );
                } else {
                    assert_eq!(
                        (a.status, a.label),
                        (v::NV_ERR_NOT_SUPPORTED, REFUSED),
                        "{name}"
                    );
                    assert_eq!(a.params, [0xA5; 24], "{name}: a refusal echoes the request");
                }
            }
        }
        assert!(
            seen.lock().unwrap().is_empty(),
            "{:x?}",
            seen.lock().unwrap()
        );
    }

    /// No handled or host-forwarded control is caught by either rule: the rules take no
    /// id another handler answers, and with every family present each family id falls
    /// through every other handler unanswered (and never to the host).
    #[test]
    fn rules_take_nothing_another_handler_answers() {
        let chip = tu106();
        for r in Abi::active().routed.iter().filter(|r| r.other) {
            assert!(
                answer(chip, r.id, &[0u8; 16]).is_none(),
                "{} is answered elsewhere",
                r.name
            );
        }
        for (id, name) in crate::ver::common::FORWARD {
            assert!(
                answer(chip, *id, &[0u8; 16]).is_none(),
                "{name} is host-forwarded"
            );
        }
        let all: Vec<toml::Value> = Abi::active()
            .families
            .iter()
            .chain(Abi::active().d_families)
            .map(|f| toml::Value::String(f.name.into()))
            .collect();
        let mut t: toml::Table = toml::from_str(include_str!("../chips/tu106/chip.toml")).unwrap();
        let feats = t.get_mut("features").unwrap().as_table_mut().unwrap();
        feats.insert("absent".into(), toml::Value::Array(vec![]));
        feats.insert("present".into(), toml::Value::Array(all));
        feats.insert("empty_ok".into(), toml::Value::Array(vec![]));
        let text = toml::to_string(&t).unwrap();
        let files = crate::chip::ChipFiles {
            chip: &text,
            ..crate::chip::tu106::FILES
        };
        let present: &'static crate::chip::ChipData =
            Box::leak(Box::new(crate::chip::ChipData::load(&files).unwrap()));
        assert!(present.features().refused.is_empty() && present.features().empty_ok.is_empty());
        assert!(present.features().acked.is_empty());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut d = dispatcher(present, Some(Box::new(Rec(seen.clone()))));
        for fam in Abi::active().families {
            for &(id, name) in fam.controls {
                let a = d.control(INTERNAL_CLIENT, INTERNAL_SUBDEVICE, id, &[0u8; 24]);
                assert_eq!(
                    a.label, "unanswered",
                    "{name} ({id:#x}) has another handler"
                );
            }
        }
        assert!(
            seen.lock().unwrap().is_empty(),
            "{:x?}",
            seen.lock().unwrap()
        );
        // The A table answers its controls ahead of the rest (a zeroed request matches
        // every entry without cases).
        for e in chip
            .controls()
            .entries
            .values()
            .filter(|e| e.cases.is_empty())
        {
            let a = d.control(
                INTERNAL_CLIENT,
                INTERNAL_SUBDEVICE,
                e.id,
                &vec![0u8; e.size],
            );
            assert_ne!(a.label, "unanswered", "{}", e.name);
        }
    }

    #[test]
    fn features_are_checked() {
        let abi = Abi::active();
        let mut f = features_file();
        f.absent.push("warp_drive".into());
        assert!(Features::resolve(abi, &f)
            .unwrap_err()
            .contains("warp_drive"));
        let mut f = features_file();
        f.absent.retain(|n| n != "nvlink");
        assert!(Features::resolve(abi, &f).unwrap_err().contains("nvlink"));
        let mut f = features_file();
        f.present.push("mig".into());
        assert!(Features::resolve(abi, &f).is_err());
        let mut f = features_file();
        f.empty_ok.push(EmptyOkFile {
            name: "NV2080_CTRL_CMD_GR_CTXSW_ZCULL_BIND".into(),
            label: "card".into(),
        });
        assert!(Features::resolve(abi, &f).is_err());
        // A chip with NVLink (TU102) turns the family on: its controls are not refused.
        let mut f = features_file();
        f.absent.retain(|n| n != "nvlink");
        f.present.push("nvlink".into());
        let r = Features::resolve(abi, &f).unwrap();
        assert!(!r.refused.values().any(|(fam, _)| *fam == "nvlink"));
        assert!(r.refused.values().any(|(fam, _)| *fam == "mig"));
    }

    /// The vGPU host paths stay refused on every chip, the data-center rungs too, and the
    /// refusal names the reason (the open driver has no vGPU host or guest).
    #[test]
    fn vgpu_host_paths_are_refused_with_the_reason() {
        for name in ["tu106", "ga100", "gh100"] {
            let chip = crate::chip::by_name(name).unwrap().data();
            // NV2080_CTRL_CMD_VGPU_MGR_INTERNAL_BOOTLOAD_GSP_VGPU_PLUGIN_TASK (vgpu family).
            let a = answer(chip, 0x2080_4001, &[0u8; 16]).unwrap();
            assert_eq!((a.status, a.label), (v::NV_ERR_NOT_SUPPORTED, REFUSED), "{name}");
            assert!(a.note.contains("os-interface.c:1517-1552"), "{name}: {}", a.note);
        }
        assert_eq!(why_absent("nvlink"), "");
    }

    /// The real card answers NVENC_SW_SESSION_STATS NV_OK with zeros (native nvml trace);
    /// NVLINK_GET_PLATFORM_INFO, which it also answers NV_OK, stays with nvml.rs.
    #[test]
    fn the_cards_empty_answers_are_kept() {
        let f = &tu106().features();
        assert!(f.empty_ok.values().any(|(_, n, l)| *n
            == "NV2080_CTRL_GPU_GET_NVENC_SW_SESSION_STATS"
            && l.starts_with("card")));
        let mut d = dispatcher(tu106(), None);
        let a = d.control(
            INTERNAL_CLIENT,
            INTERNAL_SUBDEVICE,
            v::CMD_NVLINK_GET_PLATFORM_INFO,
            &[0u8; 64],
        );
        assert_eq!(a.status, v::NV_OK);
        assert_ne!(a.label, REFUSED);
    }

    /// Every entry of the table names only fields that exist in each ABI it targets.
    #[test]
    fn table_fields_exist_in_every_abi() {
        for abi in ABIS {
            let t = ControlTable::resolve(abi, TU106_CONTROLS).unwrap();
            // 8 category A entries, the 5 of b-host-forwardable.md §3 S, the 3 D rows the
            // plan moves to A (d-device-model.md §3 and §7) and the 14 sweep getters of
            // 2026-09-25 (coverage-map.md §3).
            assert_eq!(t.entries.len(), 30, "{}", abi.name);
            // The D rows moved to A whose value has no source in the files yet.
            assert_eq!(t.open.len(), 4, "{}", abi.name);
        }
        // An open row must name its source.
        let blank = TU106_CONTROLS.replace(
            "open = \"the device's GSP heap regions of src/fb.rs (reserved, reserved heap, heap free) with a zero owner table\"",
            "open = \" \"",
        );
        assert_ne!(blank, TU106_CONTROLS);
        assert!(ControlTable::resolve(Abi::active(), &blank)
            .unwrap_err()
            .contains("source"));
        let abi = Abi::active();
        let bad = TU106_CONTROLS.replace("firstAsyncCEIdx", "firstAsyncCeIndex");
        assert!(ControlTable::resolve(abi, &bad)
            .unwrap_err()
            .contains("firstAsyncCeIndex"));
        let bad = TU106_CONTROLS.replace("\"capsTbl[4]\"", "\"capsTbl[8]\"");
        assert!(ControlTable::resolve(abi, &bad)
            .unwrap_err()
            .contains("out of"));
        let bad = TU106_CONTROLS.replace("NV2080_ENGINE_TYPE:COPY4", "NV2080_ENGINE_TYPE:COPY99");
        assert!(ControlTable::resolve(abi, &bad).is_err());
        // Handled elsewhere (GR_CTXSW_ZCULL_BIND is a match arm of ctrl.rs).
        let bad = TU106_CONTROLS.replace(
            "name = \"NV2080_CTRL_CMD_GPU_GET_FIRST_ASYNC_CE_IDX\"",
            "name = \"NV2080_CTRL_CMD_GR_CTXSW_ZCULL_BIND\"",
        );
        assert!(ControlTable::resolve(abi, &bad).is_err());
        let limited = TU106_CONTROLS.replace(
            "name = \"NV2080_CTRL_CMD_GPU_GET_FIRST_ASYNC_CE_IDX\"",
            "abi = [\"999\"]\nname = \"NV2080_CTRL_CMD_GPU_GET_FIRST_ASYNC_CE_IDX\"",
        );
        assert_eq!(
            ControlTable::resolve(abi, &limited).unwrap().entries.len(),
            29
        );
        // A B control without `moved_from` is refused, and so is a wrong `moved_from`.
        let bad = TU106_CONTROLS.replace(
            "name = \"NV2080_CTRL_GPU_GET_FIPS_STATUS\"\nparams = \"NV2080_CTRL_GPU_GET_FIPS_STATUS_PARAMS\"\nmoved_from = \"B\"",
            "name = \"NV2080_CTRL_GPU_GET_FIPS_STATUS\"\nparams = \"NV2080_CTRL_GPU_GET_FIPS_STATUS_PARAMS\"",
        );
        assert_ne!(bad, TU106_CONTROLS);
        assert!(ControlTable::resolve(abi, &bad).unwrap_err().contains("category B"));
        let bad = TU106_CONTROLS.replace(
            "name = \"NV2080_CTRL_CMD_GPU_GET_FIRST_ASYNC_CE_IDX\"",
            "moved_from = \"B\"\nname = \"NV2080_CTRL_CMD_GPU_GET_FIRST_ASYNC_CE_IDX\"",
        );
        assert!(ControlTable::resolve(abi, &bad).unwrap_err().contains("moved_from"));
    }

    /// The 21 user-callable getters the guest control sweep of 2026-09-25 left unanswered
    /// (coverage-map.md §3): seven reach the host through `FORWARD` and nothing else does,
    /// the fourteen others are answered by the chip table without the host, and none is
    /// `unanswered` any more. Values are checked for the rows that write one.
    #[test]
    fn sweep_getters_of_2026_09_25_are_answered() {
        const FORWARDED: [&str; 7] = [
            "NV0080_CTRL_CMD_FIFO_GET_LATENCY_BUFFER_SIZE",
            "NV2080_CTRL_CMD_GPU_GET_IP_VERSION",
            "NV2080_CTRL_CMD_FIFO_OBJSCHED_GET_CAPS",
            "NV2080_CTRL_CMD_GR_GET_GPC_TILE_MAP",
            "NV2080_CTRL_CMD_FB_GET_FS_INFO",
            "NV2080_CTRL_CMD_PMGR_GET_MODULE_INFO",
            "NV2080_CTRL_CMD_FLCN_GET_ENGINE_ARCH",
        ];
        // (control, answered NV_OK)
        const TABLE: [(&str, bool); 14] = [
            ("NV0080_CTRL_CMD_GR_GET_TPC_PARTITION_MODE", true),
            ("NV0080_CTRL_CMD_FB_GET_COMPBIT_STORE_INFO", false),
            ("NV0080_CTRL_CMD_NVJPG_GET_CAPS_V2", false),
            ("NV2080_CTRL_CMD_GPU_GET_VPR_CAPS", false),
            ("NV2080_CTRL_CMD_GPU_GET_VPR_INFO", false),
            ("NV2080_CTRL_CMD_GPU_GET_OEM_INFO", true),
            ("NV2080_CTRL_CMD_GET_P2P_CAPS", false),
            ("NV2080_CTRL_CMD_FB_GET_COMPBITCOPY_CONSTRUCT_INFO", false),
            ("NV2080_CTRL_CMD_FB_GET_CARVEOUT_REGION_INFO", false),
            ("NV2080_CTRL_CMD_FB_GET_WPR_REGION_INFO", false),
            ("NV2080_CTRL_CMD_GET_RC_INFO", true),
            ("NV2080_CTRL_CMD_CE_GET_HUB_PCE_MASK_V2", true),
            ("NV2080_CTRL_CMD_GPU_GET_DIELET_INFO", false),
            ("NV402C_CTRL_CMD_I2C_TABLE_GET_DEV_INFO", true),
        ];
        let abi = Abi::active();
        // (id, parameter size): the chip table's size for its rows, 64 bytes for a forward.
        let size = |n: &str| {
            let id = abi.routed(n).unwrap_or_else(|| panic!("{n}")).id;
            (id, tu106().controls().entries.get(&id).map_or(64, |e| e.size))
        };
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut d = dispatcher(tu106(), Some(Box::new(Rec(seen.clone()))));
        for n in FORWARDED {
            let (id, _) = size(n);
            assert!(crate::ver::common::FORWARD.iter().any(|(c, _)| *c == id), "{n}");
            assert!(answer(tu106(), id, &[0u8; 16]).is_none(), "{n} is in the chip table too");
            seen.lock().unwrap().clear();
            let a = d.control(INTERNAL_CLIENT, INTERNAL_SUBDEVICE, id, &[0u8; 64]);
            assert_eq!(a.label, "host (forwarded as-is, public control)", "{n}");
            assert_eq!(seen.lock().unwrap().as_slice(), &[id], "{n}");
        }
        for (n, ok) in TABLE {
            let (id, sz) = size(n);
            seen.lock().unwrap().clear();
            let a = d.control(INTERNAL_CLIENT, INTERNAL_SUBDEVICE, id, &vec![0u8; sz]);
            assert_ne!(a.label, "unanswered", "{n}");
            let want = if ok { v::NV_OK } else { v::NV_ERR_NOT_SUPPORTED };
            assert_eq!(a.status, want, "{n}: {}", a.label);
            assert_eq!(a.params.len(), sz, "{n}");
            assert!(seen.lock().unwrap().is_empty(), "{n} reached the host");
        }
        // The values, resolved through the version's layouts.
        let slot = |params: &str, path: &str| abi.layout(params).unwrap().resolve(path).unwrap();
        let get = |b: &[u8], (o, s): (usize, usize)| {
            let mut w = [0u8; 8];
            w[..s].copy_from_slice(&b[o..o + s]);
            u64::from_le_bytes(w)
        };
        let run = |d: &mut Dispatcher, n: &str, req: &[u8]| {
            d.control(INTERNAL_CLIENT, INTERNAL_SUBDEVICE, abi.routed(n).unwrap().id, req)
        };
        // HUB_PCE_MASK_V2: FBHUB 0xF for shim 0, no HSHUB PCE; another shim is not answered.
        let p = "NV2080_CTRL_CE_GET_HUB_PCE_MASK_V2_PARAMS";
        let sz = abi.layout(p).unwrap().size;
        let a = run(&mut d, "NV2080_CTRL_CMD_CE_GET_HUB_PCE_MASK_V2", &vec![0u8; sz]);
        assert_eq!(get(&a.params, slot(p, "fbhubPceMask")), 0xF);
        assert_eq!(get(&a.params, slot(p, "connectingHubPceMasks[0]")), 0);
        let mut req = vec![0u8; sz];
        let s = slot(p, "shimInstance");
        req[s.0] = 1;
        let a = run(&mut d, "NV2080_CTRL_CMD_CE_GET_HUB_PCE_MASK_V2", &req);
        assert_eq!((a.status, a.label), (v::NV_ERR_NOT_SUPPORTED, "unanswered"));
        // RC_INFO: recovery on, break off.
        let p = "NV2080_CTRL_CMD_RC_INFO_PARAMS";
        let a = run(&mut d, "NV2080_CTRL_CMD_GET_RC_INFO", &[0xEE; 8]);
        assert_eq!(
            (get(&a.params, slot(p, "rcMode")), get(&a.params, slot(p, "rcBreak"))),
            (1, 0)
        );
        // TPC partition mode: NONE, whatever mode the request carries; the handle is echoed.
        let p = "NV0080_CTRL_GR_TPC_PARTITION_MODE_PARAMS";
        let sz = abi.layout(p).unwrap().size;
        let mut req = vec![0u8; sz];
        let h = slot(p, "hChannelGroup");
        req[h.0..h.0 + 4].copy_from_slice(&0xCAFE_0001u32.to_le_bytes());
        req[slot(p, "mode").0] = 2;
        let a = run(&mut d, "NV0080_CTRL_CMD_GR_GET_TPC_PARTITION_MODE", &req);
        assert_eq!(get(&a.params, h), 0xCAFE_0001);
        assert_eq!(get(&a.params, slot(p, "mode")), 0);
        // The OEM object is present and empty: no board identity reaches the guest.
        let a = run(&mut d, "NV2080_CTRL_CMD_GPU_GET_OEM_INFO", &[0x5A; 504]);
        assert!(a.params.iter().all(|&x| x == 0));
        // A refusal echoes the request.
        let a = run(&mut d, "NV2080_CTRL_CMD_GET_P2P_CAPS", &[0x11; 1672]);
        assert_eq!(a.params, vec![0x11; 1672]);
    }

    fn put32(b: &mut [u8], off: usize, x: u32) {
        b[off..off + 4].copy_from_slice(&x.to_le_bytes());
    }

    /// The handler against hand-built expected blocks for three controls, on both ABIs:
    /// NVDEC caps (a byte table and an input kept), the engine notification vectors (an
    /// array of structs with enum values) and the ZBC table size (cases on an input).
    #[test]
    fn three_controls_on_both_abis() {
        use core::mem::{offset_of, size_of};
        type Nvdec610 = nvrm_sys::v610::NV0080_CTRL_NVDEC_GET_CAPS_PARAMS_V2;
        type Nvdec615 = nvrm_sys::v615::NV0080_CTRL_NVDEC_GET_CAPS_PARAMS_V2;
        type Vectors = nvrm_sys::NV2080_CTRL_MC_GET_ENGINE_NOTIFICATION_INTR_VECTORS_PARAMS;
        type Entry = nvrm_sys::NV2080_CTRL_MC_ENGINE_NOTIFICATION_INTR_VECTOR_ENTRY;
        for abi in ABIS {
            let t = ControlTable::resolve(abi, TU106_CONTROLS).unwrap();
            let id = |n: &str| abi.routed(n).unwrap().id;

            // NVDEC caps: capsTbl[0] = 0x01, capsTbl[4] = 0x16, instanceId echoed.
            let (size, caps, inst) = match abi.name {
                "610" => (
                    size_of::<Nvdec610>(),
                    offset_of!(Nvdec610, capsTbl),
                    offset_of!(Nvdec610, instanceId),
                ),
                _ => (
                    size_of::<Nvdec615>(),
                    offset_of!(Nvdec615, capsTbl),
                    offset_of!(Nvdec615, instanceId),
                ),
            };
            let mut req = vec![0xEEu8; size];
            put32(&mut req, inst, 1);
            let mut want = vec![0u8; size];
            want[caps] = 0x01;
            want[caps + 4] = 0x16;
            put32(&mut want, inst, 1);
            let (st, got, label) = t
                .answer(id("NV0080_CTRL_CMD_NVDEC_GET_CAPS_V2"), &req)
                .unwrap();
            assert_eq!(
                (st, &got, label.starts_with("card")),
                (v::NV_OK, &want, true),
                "{}",
                abi.name
            );

            // Engine notification vectors: GR0 4, COPY2-4 5-7.
            let size = size_of::<Vectors>();
            let e0 = offset_of!(Vectors, entries);
            let es = size_of::<Entry>();
            let mut want = vec![0u8; size];
            put32(&mut want, offset_of!(Vectors, numEntries), 4);
            for (i, (eng, vec)) in [(1u32, 4u32), (0x0B, 5), (0x0C, 6), (0x0D, 7)]
                .into_iter()
                .enumerate()
            {
                put32(
                    &mut want,
                    e0 + i * es + offset_of!(Entry, nv2080EngineType),
                    eng,
                );
                put32(
                    &mut want,
                    e0 + i * es + offset_of!(Entry, notificationIntrVector),
                    vec,
                );
            }
            let (st, got, _) = t
                .answer(
                    id("NV2080_CTRL_CMD_MC_GET_ENGINE_NOTIFICATION_INTR_VECTORS"),
                    &vec![0u8; size],
                )
                .unwrap();
            assert_eq!((st, &got), (v::NV_OK, &want), "{}", abi.name);

            // ZBC table size {indexStart, indexEnd, tableType} (ctrl9096.h): 1..15 for
            // colour, depth and stencil, as the card answered; an empty range for type 0.
            let zbc = id("NV9096_CTRL_CMD_GET_ZBC_CLEAR_TABLE_SIZE");
            for ty in 1u8..=3 {
                let req = [0, 0, 0, 0, 0, 0, 0, 0, ty, 0, 0, 0];
                let want = [1, 0, 0, 0, 15, 0, 0, 0, ty, 0, 0, 0];
                let (st, got, _) = t.answer(zbc, &req).unwrap();
                assert_eq!(
                    (st, &got[..]),
                    (v::NV_OK, &want[..]),
                    "{} type {ty}",
                    abi.name
                );
            }
            let (st, got, _) = t.answer(zbc, &[0u8; 12]).unwrap();
            assert_eq!((st, got), (v::NV_OK, vec![0u8; 12]), "{}", abi.name);
        }
    }

    /// The MC entries repeat chips/tu106/interrupts.toml; they must agree with it.
    #[test]
    fn mc_entries_agree_with_the_interrupt_table() {
        let chip = tu106();
        let id = |n: &str| Abi::active().routed(n).unwrap().id;
        let (_, b, _) = chip
            .controls()
            .answer(
                id("NV2080_CTRL_CMD_MC_GET_INTR_CATEGORY_SUBTREE_MAP"),
                &[0u8; 56],
            )
            .unwrap();
        for c in 0..7usize {
            let got = u64::from_le_bytes(b[8 * c..8 * c + 8].try_into().unwrap());
            let want = chip
                .interrupts
                .subtrees
                .iter()
                .find(|s| s.0 == c)
                .map_or(0, |s| s.1);
            assert_eq!(got, want, "category {c}");
        }
        let (_, b, _) = chip
            .controls()
            .answer(
                id("NV2080_CTRL_CMD_MC_GET_ENGINE_NOTIFICATION_INTR_VECTORS"),
                &[0u8; 2052],
            )
            .unwrap();
        let w = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let mc = |n: &str| v::lookup(v::MC_ENGINE_IDX, n).unwrap() as u16;
        for (i, name) in ["GR0", "CE2", "CE3", "CE4"].into_iter().enumerate() {
            let e = chip
                .interrupts
                .entries
                .iter()
                .find(|e| e.mc_idx == mc(name))
                .unwrap();
            assert_eq!(w(4 + 8 * i + 4), e.vector_nonstall, "{name}");
        }
        let (_, b, _) = chip
            .controls()
            .answer(id("NV2080_CTRL_CMD_MC_GET_STATIC_INTR_TABLE"), &[0u8; 516])
            .unwrap();
        let w = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        for (i, name) in [
            "NON_REPLAYABLE_FAULT",
            "REPLAYABLE_FAULT",
            "ACCESS_CNTR",
            "TMR",
        ]
        .into_iter()
        .enumerate()
        {
            let e = chip
                .interrupts
                .entries
                .iter()
                .find(|e| e.mc_idx == mc(name))
                .unwrap();
            assert_eq!(
                (w(4 + 16 * i + 8), w(4 + 16 * i + 12)),
                (e.vector_stall, e.vector_nonstall),
                "{name}"
            );
        }
    }
}

/// The control tables of the two GSP-RM images (gsp/*-controls-*.tsv) against the open
/// trees' controls and the device's own tables, which chip has which, and what a table adds
/// to a refusal.
#[cfg(test)]
mod gsp_controls_tests {
    use super::*;
    use crate::ctrl::{Dispatcher, INTERNAL_CLIENT, INTERNAL_SUBDEVICE};
    use crate::ver::{Abi, GuestAbi, TestGuest};

    /// The open trees' controls (caraxes/tools/gsp-abi.py snapshot).
    const OPEN_615: &str = include_str!("../../../caraxes/abi/gsp-615.71.09/controls.tsv");
    const OPEN_620: &str = include_str!("../../../caraxes/abi/gsp-620.85.02/controls.tsv");

    fn chip(name: &str) -> &'static crate::chip::ChipData {
        crate::chip::by_name(name).unwrap().data()
    }

    fn image(name: &str, driver: &str) -> &'static GspControls {
        let tables = GspControls::of_image(name).unwrap();
        tables.iter().find(|t| t.driver == driver).unwrap()
    }

    /// The tables of an image are shared by the chips the image serves: the open tree's chip
    /// families (nv-firmware-chip-family-select.h:33-75, nv-firmware.h:86-130 of 615.71.09)
    /// give Turing up to TU106 and GA100 the tu10x image, every later chip the ga10x image.
    #[test]
    fn every_chip_has_the_table_of_its_image() {
        let (tu, ga) = (
            GspControls::of_image("tu10x").unwrap(),
            GspControls::of_image("ga10x").unwrap(),
        );
        let served = [
            ("tu106", tu),
            ("tu104", tu),
            ("tu106vf", tu),
            ("ga100", tu),
            ("ga106", ga),
            ("ad106", ga),
            ("gh100", ga),
            ("gb206", ga),
        ];
        for (name, tables) in served {
            let c = chip(name);
            assert_eq!(c.gsp_image.as_deref(), Some(tables[0].image), "{name}");
            assert!(
                std::ptr::eq(c.gsp_controls.unwrap(), tables),
                "{name}: not the shared tables"
            );
        }
        // Every chip of the build is in the list above.
        let ladder = crate::chip::derived::DERIVED.iter().map(|d| d.name);
        for name in crate::chip::CHIPS.iter().copied().chain(ladder) {
            assert!(
                served.iter().any(|(n, _)| *n == name),
                "{name} names no image"
            );
        }
        // The subdevice's controls are the same in both images, row for row; the tu10x image
        // has 41 controls more: NV_CE_UTILS and the vGPU host's two classes.
        for (driver, all, sub) in [("615.71.09", 2037, 1182), ("620.85.02", 2045, 1170)] {
            let (tu, ga) = (image("tu10x", driver), image("ga10x", driver));
            assert_eq!((tu.controls.len(), ga.controls.len()), (all, all - 41));
            let subdevice = |t: &GspControls| -> Vec<(u32, GspControl)> {
                t.controls
                    .iter()
                    .filter(|(id, _)| *id >> 16 == 0x2080)
                    .map(|(id, c)| (*id, *c))
                    .collect()
            };
            assert_eq!(subdevice(tu).len(), sub, "{driver}");
            assert_eq!(subdevice(tu), subdevice(ga), "{driver}");
            let only_tu: Vec<u32> = tu
                .controls
                .keys()
                .filter(|id| !ga.controls.contains_key(id))
                .map(|id| id >> 16)
                .collect();
            assert_eq!(only_tu.len(), 41, "{driver}");
            assert!(only_tu.iter().all(|c| [0x0050, 0xA081, 0xA084].contains(c)));
            assert!(ga
                .controls
                .iter()
                .all(|(id, c)| tu.controls.get(id) == Some(c)));
            assert_eq!(
                ga.controls[&0x2080_2A0E],
                GspControl {
                    size: 136,
                    flags: 0x44,
                    access: 0
                },
                "CE_GET_HUB_PCE_MASK_V2"
            );
        }
        assert!(GspControls::of_image("gk110")
            .unwrap_err()
            .contains("tu10x, ga10x"));
        assert!(GspControls::parse("x", "1", "0x1\t4\t0x0\t0x0").is_err());
        assert!(GspControls::parse("x", "1", "0x1\t4\t0x0\t0x0\t-\n0x1\t4\t0x0\t0x0\t-").is_err());
    }

    /// Every control of the open tree that reaches GSP and has a parameter struct is in
    /// both images with the open tree's size, but a few neither image exports: in 620 the
    /// NVLink ones, too, but for those the images of Turing and Ampere still have.
    #[test]
    fn the_images_have_the_open_trees_controls_at_their_sizes() {
        const ABSENT_615: &[&str] = &[
            "NV0073_CTRL_CMD_SPECIFIC_GET_REGIONAL_CRCS",
            "NV00F8_CTRL_CMD_DESCRIBE",
            "NV2080_CTRL_CMD_GPU_VALIDATE_MEM_MAP_REQUEST",
            "NV9072_CTRL_CMD_NOTIFY_ON_VBLANK",
            "NVC763_CTRL_CMD_VIDMEM_ACCESS_BIT_DUMP",
        ];
        const ABSENT_620: &[&str] = &[
            "NV0073_CTRL_CMD_SPECIFIC_GET_REGIONAL_CRCS",
            "NV00F8_CTRL_CMD_DESCRIBE",
        ];
        for (abi, driver, open, same, absent, rules) in [
            (GuestAbi::V615, "615.71.09", OPEN_615, 798, ABSENT_615, (292, 296)),
            (GuestAbi::V620, "620.85.02", OPEN_620, 780, ABSENT_620, (295, 296)),
        ] {
            open_tree_against_the_images(abi, driver, open, same, absent, rules);
        }
    }

    /// One driver: its open controls (`open`) against both images and against the device's
    /// own rule table; `same` have the open size, `absent` are in neither image.
    fn open_tree_against_the_images(
        abi: GuestAbi,
        driver: &str,
        open: &str,
        same_size: usize,
        not_there: &[&str],
        rules: (usize, usize),
    ) {
        let rows: Vec<Vec<&str>> = open
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(|l| l.split('\t').collect())
            .collect();
        let col = |name: &str| rows[0].iter().position(|c| *c == name).unwrap();
        let (id, name, params, size, route) = (
            col("id"),
            col("name"),
            col("params"),
            col("size"),
            col("route"),
        );
        for t in [image("tu10x", driver), image("ga10x", driver)] {
            let (mut same, mut absent) = (0, Vec::new());
            for r in rows[1..].iter().filter(|r| r[route] == "gsp") {
                let cmd = u32::from_str_radix(r[id].trim_start_matches("0x"), 16).unwrap();
                match t.controls.get(&cmd) {
                    None => absent.push(r[name]),
                    Some(c) if r[params] != "-" => {
                        assert_eq!(c.size, r[size].parse::<usize>().unwrap(), "{}", r[name]);
                        same += 1;
                    }
                    Some(_) => {}
                }
            }
            assert_eq!(same, same_size, "{} {driver}", t.image);
            let (nvlink, other): (Vec<&str>, Vec<&str>) =
                absent.into_iter().partition(|n| n.contains("_NVLINK_"));
            assert_eq!(other, not_there, "{} {driver}", t.image);
            assert_eq!(nvlink.len(), if abi == GuestAbi::V620 { 28 } else { 0 });
            // The device's own rule table (category D) agrees wherever the image has the id.
            let abi = Abi::of(abi);
            let known: Vec<_> = abi
                .d_rules
                .iter()
                .filter_map(|r| t.controls.get(&r.id).map(|c| (r, c)))
                .collect();
            for (r, c) in &known {
                assert_eq!(c.size, r.size, "{} {driver}", r.name);
            }
            assert_eq!((known.len(), abi.d_rules.len()), rules, "{} {driver}", t.image);
        }
    }

    /// A refusal says what the chip's firmware has, for a guest of the table's driver.
    #[test]
    fn a_refusal_names_the_firmwares_control() {
        let t = GspControls::of_image("ga10x").unwrap();
        let note = |cmd, len| firmware_note(t, "GB206", cmd, len);
        {
            let _g = TestGuest::set(GuestAbi::V615);
            let n = note(0x2080_2A0E, 136).unwrap();
            assert!(
                n.contains("gsp_ga10x.bin of 615.71.09) has this control: 136 bytes, flags 0x44")
                    && !n.contains("request has"),
                "{n}"
            );
            assert!(note(0x2080_2A0E, 8)
                .unwrap()
                .contains("136 bytes (the request has 8)"));
            assert!(note(0x2080_FFFF, 4)
                .unwrap()
                .contains("has no control 0x2080ffff"));
            // Through the dispatcher: an unanswered control of GB206 carries both notes,
            // one of the TU106 names its own image.
            for (fx, expect) in [
                (
                    crate::fixture::rtx5060ti(),
                    "the GB206 GSP-RM (gsp_ga10x.bin of 615.71.09) has no control 0x2080ffff",
                ),
                (
                    crate::fixture::rtx2070(),
                    "the TU106 GSP-RM (gsp_tu10x.bin of 615.71.09) has no control 0x2080ffff",
                ),
            ] {
                let mut d = Dispatcher::new(fx.chip.data(), &fx.identity(4 << 30), None);
                let a = d.control(INTERNAL_CLIENT, INTERNAL_SUBDEVICE, 0x2080_FFFF, &[0u8; 4]);
                assert_eq!(a.status, v::NV_ERR_NOT_SUPPORTED);
                assert!(a.note.contains(expect), "{}", a.note);
                assert_eq!(
                    a.note.contains("no recorded answers for"),
                    fx.chip.data().recorded.is_none(),
                    "{}",
                    a.note
                );
            }
        }
        {
            // A 620 guest gets its own driver's table: the control grew.
            let _g = TestGuest::set(GuestAbi::V620);
            assert!(note(0x2080_1112, 3468)
                .unwrap()
                .contains("gsp_ga10x.bin of 620.85.02) has this control: 3468 bytes, flags"));
        }
        // Another driver's ids may name other controls: nothing is said.
        let _g = TestGuest::set(GuestAbi::V610);
        assert_eq!(note(0x2080_2A0E, 136), None);
        let fx = crate::fixture::rtx2070();
        let mut d = Dispatcher::new(fx.chip.data(), &fx.identity(4 << 30), None);
        let a = d.control(INTERNAL_CLIENT, INTERNAL_SUBDEVICE, 0x2080_FFFF, &[0u8; 4]);
        assert!(!a.note.contains("GSP-RM ("), "{}", a.note);
    }
}
