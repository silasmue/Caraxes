// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Which `GSP_RM_ALLOC` classes the device refuses (docs/caraxes/gsp-plan/classes.md
//! §5, §8): fail closed, with the status GSP-RM's resource server gives, instead of
//! acknowledging every class.
//!
//! Paths are relative to the open-gpu-kernel-modules tree at tag 615.71.09.
//!
//! GSP-RM runs the same resource server as the kernel RM. A class outside the GPU's
//! class database is refused with `NV_ERR_NOT_SUPPORTED` for a GPU-parented class
//! (`resservResourceFactory`, src/nvidia/src/kernel/rmapi/alloc_free.c:1393-1398) and
//! with `NV_ERR_INVALID_CLASS` under a channel (the class and engine lookup of
//! src/nvidia/src/kernel/gpu/fifo/channel_descendant.c:185-233). The database is the
//! chip's (`[classes]` of chip.toml: the union of the generic list and the chip's two
//! lists of g_gpu_class_list.c, which caraxes/tools/gsp-classlist.py derives from the open
//! tree and checks). A stock kernel applies the same check first, on its own narrower
//! run-time list, so a correct guest never sends such a class; the refusal keeps a
//! modified or confused guest from creating phantom objects.
//!
//! Some classes of the database are refused as well, because a GSP client never sends
//! them or because they reach host-global state (classes.md §3 and §8):
//!
//! - `NV01_ROOT_NON_PRIV` 0x0001 and `NV01_ROOT_CLIENT` 0x0041: the kernel sends the
//!   root of a client only as `NV01_ROOT` (src/nvidia/inc/kernel/vgpu/rpc.h:84-87,
//!   src/nvidia/src/kernel/vgpu/rpc.c:10985-10988);
//! - `NV50_P2P` 0x503B, `NVENC_SW_SESSION` 0xA0BC, `NVFBC_SW_SESSION` 0xA0BD: their
//!   constructor RPC is taken only in a vGPU guest (p2p_api.c:650, nvencsession.c:67,
//!   nvfbc_session.c:84);
//! - `GF100_PROFILER` 0x90CC, `MAXWELL_PROFILER_CONTEXT` 0xB1CC, `MAXWELL_PROFILER_DEVICE`
//!   0xB2CC, `G84_PERFBUFFER` 0x844C: the HWPM and PMA units of the physical card are
//!   host-global; refused until the device models a profiler.

use crate::chip::ChipData;
use crate::gspmem::{NV_ERR_INVALID_CLASS, NV_ERR_NOT_SUPPORTED};
use crate::msgq::NV_ERR_INVALID_PARAM_STRUCT;

/// Classes of the database the device refuses, with the status and the reason.
pub const REFUSED: &[(u32, u32, &str)] = &[
    (0x0001, NV_ERR_INVALID_CLASS, "NV01_ROOT_NON_PRIV never reaches GSP (rpc.h:84-87)"),
    (0x0041, NV_ERR_INVALID_CLASS, "NV01_ROOT_CLIENT never reaches GSP (rpc.h:84-87)"),
    (0x503B, NV_ERR_NOT_SUPPORTED, "NV50_P2P is sent by a vGPU guest only (p2p_api.c:650)"),
    (0xA0BC, NV_ERR_NOT_SUPPORTED, "NVENC_SW_SESSION is sent by a vGPU guest only (nvencsession.c:67)"),
    (0xA0BD, NV_ERR_NOT_SUPPORTED, "NVFBC_SW_SESSION is sent by a vGPU guest only (nvfbc_session.c:84)"),
    (0x90CC, NV_ERR_NOT_SUPPORTED, "GF100_PROFILER: host-global HWPM, no profiler model"),
    (0xB1CC, NV_ERR_NOT_SUPPORTED, "MAXWELL_PROFILER_CONTEXT: host-global HWPM/PMA, no profiler model"),
    (0xB2CC, NV_ERR_NOT_SUPPORTED, "MAXWELL_PROFILER_DEVICE: host-global HWPM/PMA, no profiler model"),
    (0x844C, NV_ERR_NOT_SUPPORTED, "G84_PERFBUFFER: host-global perf buffer, no profiler model"),
];

/// Classes outside the Linux class database that the Windows driver's kernel RM allocates
/// (its class database is the Windows build's, so a stock Windows guest sends them): the
/// device records them like any GPU-parented object. 0xB297 (no public header): the 617.14
/// KMD allocates it under its subdevice with 12 bytes of parameters at adapter start, and
/// unloads GSP-RM when it is refused (caraxes/runs/win11-2026-09-25/night-2026-09-25/
/// WINDOWS-LOOP.md, Y8).
pub const WINDOWS_ONLY: &[u32] = &[0xB297];

/// The refusal of `class` on `chip`, if any: (status, reason). `under_channel` says
/// whether the parent is a channel the device knows (a channel descendant).
pub fn refusal(chip: &ChipData, class: u32, under_channel: bool) -> Option<(u32, String)> {
    if let Some(&(_, st, why)) = REFUSED.iter().find(|(c, _, _)| *c == class) {
        return Some((st, format!("class {class:#x} refused {st:#x}: {why}")));
    }
    let db = chip.classes.as_ref()?;
    if db.ids.contains(&class) || (!under_channel && WINDOWS_ONLY.contains(&class)) {
        return None;
    }
    let (st, what) = if under_channel {
        (NV_ERR_INVALID_CLASS, "channel descendant, channel_descendant.c:185-233")
    } else {
        (NV_ERR_NOT_SUPPORTED, "resservResourceFactory, alloc_free.c:1393-1398")
    };
    Some((
        st,
        format!(
            "class {class:#x} refused {st:#x}: not in the {} class database ({what})",
            chip.short_name
        ),
    ))
}

/// Bytes of the parameter block the host RM reads for an engine object of `class` under a
/// channel: RM takes the size from the class and is not told the caller's
/// (rmapi/param_copy.c:302-323, resource_list.h of 620.85.02). `None`: no class the mirror
/// allocates on a host channel for the guest.
fn engine_params_size(class: u32) -> Option<usize> {
    match (class, class & 0xFF) {
        // FERMI_TWOD_A, KEPLER_ and BLACKWELL_INLINE_TO_MEMORY: NV_GR_ALLOCATION_PARAMETERS.
        (0x902D | 0xA140 | 0xCD40, _) => Some(16),
        // GF100_DISP_SW (NV9072_ALLOCATION_PARAMETERS), GF100_TIMED_SEMAPHORE_SW (none),
        // NV50_DEFERRED_API_CLASS (NV5080_ALLOC_PARAMS).
        (0x9072, _) => Some(12),
        (0x9074, _) => Some(0),
        (0x5080, _) => Some(1),
        // Every generation numbers its engines alike. 3D and compute: NV_GR_ALLOCATION_PARAMETERS;
        // copy: NVB0B5_ALLOCATION_PARAMETERS; NVDEC, NVENC, NVJPG and OFA: three words each.
        (0xB000.., 0x97 | 0xC0) => Some(16),
        (0xB000.., 0xB5) => Some(8),
        (0xB000.., 0xB0 | 0xB7 | 0xD1 | 0xFA) | (0xCED0, _) => Some(12),
        _ => None,
    }
}

/// The guest's parameters of an engine object as the host RM reads them: the class's whole
/// block, zeros after a shorter one; none stay none (RM takes its defaults). A class that is
/// no engine object, and a block longer than the class's, is refused.
pub fn engine_params(class: u32, guest: &[u8]) -> Result<Vec<u8>, u32> {
    let size = engine_params_size(class).ok_or(NV_ERR_INVALID_CLASS)?;
    if guest.len() > size {
        return Err(NV_ERR_INVALID_PARAM_STRUCT);
    }
    let mut p = guest.to_vec();
    if !p.is_empty() {
        p.resize(size, 0);
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parameter block handed to the host RM is always the class's size.
    #[test]
    fn engine_parameters_have_the_class_size() {
        for (class, size) in [
            (0xC597, 16), (0xC5C0, 16), (0x902D, 16), (0xA140, 16), (0xC5B5, 8), (0xC4B0, 12),
            (0xC4B7, 12), (0x9072, 12), (0x5080, 1), (0xCEC0, 16), (0xCAB5, 8), (0xCFFA, 12),
        ] {
            assert_eq!(engine_params(class, &[]), Ok(vec![]), "{class:#x}");
            let full = vec![7u8; size];
            assert_eq!(engine_params(class, &full), Ok(full.clone()), "{class:#x}");
            let short = engine_params(class, &full[..size.div_ceil(2)]).unwrap();
            assert_eq!(short.len(), size, "{class:#x}");
            assert!(short[size.div_ceil(2)..].iter().all(|b| *b == 0));
            assert_eq!(
                engine_params(class, &vec![7u8; size + 1]),
                Err(NV_ERR_INVALID_PARAM_STRUCT),
                "{class:#x}"
            );
        }
        assert_eq!(engine_params(0x9074, &[]), Ok(vec![]));
        assert_eq!(engine_params(0x9074, &[0]), Err(NV_ERR_INVALID_PARAM_STRUCT));
        // Context DMAs, events, memory, the software test class: no engine objects.
        for class in [0x0002, 0x0005, 0x0078, 0x0079, 0x007D, 0x007E, 0x0040, 0x90CC, 0xA06C, 0xC46F, 0xC076] {
            assert_eq!(engine_params(class, &[0; 8]), Err(NV_ERR_INVALID_CLASS), "{class:#x}");
        }
    }

    fn tu106() -> &'static ChipData {
        crate::fixture::rtx2070().chip.data()
    }

    #[test]
    fn the_windows_kmd_class_is_recorded() {
        assert!(refusal(tu106(), 0xB297, false).is_none());
        assert!(refusal(tu106(), 0xB297, true).is_some());
        assert!(refusal(tu106(), 0xB298, false).is_some());
    }

    /// Every class a stock TU106 Linux stack allocates (classes.md §6, "TU106 Linux
    /// client allocates") plus the two the 615 event import allocates stays accepted.
    #[test]
    fn the_stock_stack_keeps_its_classes() {
        const STOCK: &[u32] = &[
            0x0000, 0x0080, 0x2080, 0x2081, 0x208F, 0x83DE, 0xC46F, 0xC574, 0x9067, 0xA06C,
            0x0070, 0x90F1, 0x90E6, 0x90E7, 0x402C, 0x9096, 0x0004, 0x90EC, 0xC570, 0xC372,
            0x0073, 0xC57A, 0xC57B, 0xC57D, 0xC57E, 0x9072, 0x9074, 0x5080, 0xC076, 0xC5B5,
            0xC4B0, 0xC4B7, 0xC597, 0xC5C0, 0x902D, 0xA140, 0x0005, 0x0078, 0x0079, 0x007E,
            0x2082, 0x90CD, 0x90D0,
        ];
        for &c in STOCK {
            assert_eq!(refusal(tu106(), c, false), None, "{c:#x}");
            assert_eq!(refusal(tu106(), c, true), None, "{c:#x} under a channel");
        }
        assert_eq!(tu106().classes.as_ref().unwrap().ids.len(), 101);
    }

    fn gb206() -> &'static ChipData {
        crate::fixture::rtx5060ti().chip.data()
    }

    /// GB206's database is the open RM's (chips/gb206/chip.toml, caraxes/tools/
    /// gsp-classlist.py): what the N gate's guest allocates and the chip's own channel
    /// classes are accepted, a class of another chip is refused as GSP-RM refuses it.
    #[test]
    fn gb206_accepts_its_classes_and_refuses_the_others() {
        let db = gb206().classes.as_ref().unwrap();
        assert_eq!(db.ids.len(), 128);
        assert!(db.source.contains("615.71.09") && db.source.contains("GB206"));
        let ch = gb206().channel;
        // The N gate (caraxes/runs/blackwell-2026-09-24/n4d/device-events.txt), the channel
        // classes, the other Blackwell channel class, the 3D class and the usermode class.
        for c in [
            0x0000, 0x0080, 0x2080, 0x90F1, 0xA06C, ch.gpfifo, ch.uvm_sw, 0xC96F, 0xCE97, 0xC761,
        ] {
            assert_eq!(refusal(gb206(), c, false), None, "{c:#x}");
        }
        for c in [ch.copy, ch.compute, ch.uvm_sw] {
            assert_eq!(refusal(gb206(), c, true), None, "{c:#x} under a channel");
        }
        // The Turing classes: the channel, 3D, compute and copy classes, NVDEC and NVENC.
        for c in [0xC597, 0xC5C0, 0xC5B5, 0xC4B0, 0xC4B7] {
            assert_eq!(
                refusal(gb206(), c, false).unwrap().0,
                NV_ERR_NOT_SUPPORTED,
                "{c:#x}"
            );
            assert_eq!(
                refusal(gb206(), c, true).unwrap().0,
                NV_ERR_INVALID_CLASS,
                "{c:#x}"
            );
            assert_eq!(refusal(tu106(), c, false), None, "{c:#x} on TU106");
        }
        // A class no chip has, and the refusals that hold on every chip.
        assert!(refusal(gb206(), 0xB298, false)
            .unwrap()
            .1
            .contains("GB206 class database"));
        assert_eq!(
            refusal(gb206(), 0x0041, false).unwrap().0,
            NV_ERR_INVALID_CLASS
        );
    }

    /// What the open RM lists and the cards do not report (docs/vfio/versatility.md, "The
    /// class database"): the tables carry the union, the cards' own lists are subsets, and
    /// the difference is the same on both but for FABRIC_VASPACE_A, which only GB206 lists.
    #[test]
    fn the_cards_own_lists_are_subsets_of_the_tables() {
        let ids = |c: &ChipData| -> std::collections::BTreeSet<u32> {
            c.classes.as_ref().unwrap().ids.iter().copied().collect()
        };
        // RTX 5060 Ti: the lab capture's GPU_GET_CLASSLIST.
        let capture = include_str!("../../../caraxes/reference/gb206/rm-tools/lab-rm-query.txt");
        let card: std::collections::BTreeSet<u32> = capture
            .lines()
            .filter_map(|l| l.strip_prefix("class 0x"))
            .map(|h| u32::from_str_radix(h, 16).unwrap())
            .collect();
        assert_eq!(card.len(), 122);
        let over: Vec<u32> = ids(gb206()).difference(&card).copied().collect();
        assert!(card.is_subset(&ids(gb206())));
        assert_eq!(over, [0x00F2, 0x00FC, 0x506F, 0x90EC, 0xA083, 0xB0CC]);
        // RTX 2070: the recorded GPU_GET_CLASSLIST_V2 (chips/tu106/recorded-controls.tsv).
        let (st, a) = tu106()
            .recorded
            .as_ref()
            .unwrap()
            .exact_answer(crate::recorded::GPU_GET_CLASSLIST_V2, &[0u8; 804])
            .unwrap();
        let word = |i: usize| u32::from_le_bytes(a[4 * i..4 * i + 4].try_into().unwrap());
        let card: std::collections::BTreeSet<u32> = (1..=word(0) as usize).map(word).collect();
        assert_eq!((st, card.len()), (0, 96));
        let over: Vec<u32> = ids(tu106()).difference(&card).copied().collect();
        assert!(card.is_subset(&ids(tu106())));
        assert_eq!(over, [0x00F2, 0x506F, 0x90EC, 0xA083, 0xB0CC]);
    }

    #[test]
    fn foreign_and_host_global_classes_are_refused() {
        // AMPERE_COMPUTE_A under a channel, AMPERE_SMC_PARTITION_REF under the subdevice.
        assert_eq!(refusal(tu106(), 0xC6C0, true).unwrap().0, NV_ERR_INVALID_CLASS);
        assert_eq!(refusal(tu106(), 0xC637, false).unwrap().0, NV_ERR_NOT_SUPPORTED);
        // A Blackwell channel, a Hopper copy engine.
        assert_eq!(refusal(tu106(), 0xCA6F, false).unwrap().0, NV_ERR_NOT_SUPPORTED);
        assert_eq!(refusal(tu106(), 0xC8B5, true).unwrap().0, NV_ERR_INVALID_CLASS);
        assert_eq!(refusal(tu106(), 0xB2CC, false).unwrap().0, NV_ERR_NOT_SUPPORTED);
        assert_eq!(refusal(tu106(), 0x0041, false).unwrap().0, NV_ERR_INVALID_CLASS);
    }
}
