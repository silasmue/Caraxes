// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Driver 620.85.02 as the guest's driver: the 615.71.09 module with the items that differ
//! overridden here. An item defined in this file shadows the glob import.
//!
//! Paths are relative to the open-gpu-kernel-modules tree at tag 620.85.02; `sdk/` is
//! `src/common/sdk/nvidia/inc`. The list of differences is the delta of the two GSP ABI
//! snapshots (`caraxes/tools/gsp-abi.py diff`), not a reading of the headers.
//!
//! - The transport and the init handshake are 615's (message queue v2, GMCAPI init).
//!   `GSP_ARGUMENTS_CACHED` grew from 184 to 200 bytes at its end; the queue arguments
//!   stayed where they were. The new NVKV keys are optional.
//! - Answers the device lays out: the FIFO device info table and the GR floorsweeping masks
//!   (overridden below). The controls that only grew at their end follow the size the guest
//!   sends: `INTR_GET_KERNEL_TABLE` (one more category and `disabledGinMessage`),
//!   `GET_PCIE_P2P_CAPS` (`bPcieP2PFuseDisabled`), `NVLINK_GET_PLATFORM_INFO`.
//! - RPC payloads: `ALLOC_MEMORY` is `rpc_alloc_memory_v30_0A` now and `RC_TRIGGERED` has
//!   `bHangDebugDumpStaged` before the journal size.

use core::mem::{offset_of, size_of};

// The 620.85.02 bindings, named explicitly as in v610.rs.
use nvrm_sys::v620 as ffi;

pub use super::v615::*;

/// `NV_VERSION_STRING` of this driver.
pub const DRIVER_VERSION: &str = "620.85.02";

/// The guest's `ChannelAllocParams` layout (channel.rs), through `nvrm-sys`.
pub type RmAbi = nvrm_sys::V620;

/// `NV2080_CTRL_CMD_INTERNAL_GPU_SYNC_FABRIC_PROBE_INFO_PARAMS`: the NVLink mask got a second
/// word (`NV2080_CTRL_NVLINK_LINK_MASK`, 16 to 24 bytes). The device only acknowledges it.
pub const FABRIC_PROBE_INFO_SIZE: usize =
    size_of::<ffi::NV2080_CTRL_CMD_INTERNAL_GPU_SYNC_FABRIC_PROBE_INFO_PARAMS>();

/// `NV2080_CTRL_FIFO_GET_DEVICE_INFO_TABLE_PARAMS` (sdk/ctrl/ctrl2080/ctrl2080fifo.h):
/// `engineData` grew from 17 to 18 words (`ENGINE_INFO_TYPE_IS_KERNEL_MANAGED`,
/// src/nvidia/inc/kernel/gpu/fifo/engine_info.h:104-113; 0 without the
/// `RMKernelRunlistsMask` registry key). The indices of the other data types are unchanged.
pub const DEVINFO_PARAMS_SIZE: usize =
    size_of::<ffi::NV2080_CTRL_FIFO_GET_DEVICE_INFO_TABLE_PARAMS>();
pub const DEVINFO_NUM_ENTRIES: usize = offset_of!(
    ffi::NV2080_CTRL_FIFO_GET_DEVICE_INFO_TABLE_PARAMS,
    numEntries
);
pub const DEVINFO_B_MORE: usize =
    offset_of!(ffi::NV2080_CTRL_FIFO_GET_DEVICE_INFO_TABLE_PARAMS, bMore);
pub const DEVINFO_ENTRIES: usize =
    offset_of!(ffi::NV2080_CTRL_FIFO_GET_DEVICE_INFO_TABLE_PARAMS, entries);
pub const DEVINFO_ENTRY_SIZE: usize = size_of::<ffi::NV2080_CTRL_FIFO_DEVICE_ENTRY>();
pub const DEVINFO_ENGINE_DATA: usize = offset_of!(ffi::NV2080_CTRL_FIFO_DEVICE_ENTRY, engineData);
pub const DEVINFO_PBDMA_IDS: usize = offset_of!(ffi::NV2080_CTRL_FIFO_DEVICE_ENTRY, pbdmaIds);
pub const DEVINFO_PBDMA_FAULT_IDS: usize =
    offset_of!(ffi::NV2080_CTRL_FIFO_DEVICE_ENTRY, pbdmaFaultIds);
pub const DEVINFO_NUM_PBDMAS: usize = offset_of!(ffi::NV2080_CTRL_FIFO_DEVICE_ENTRY, numPbdmas);
pub const DEVINFO_ENGINE_NAME: usize = offset_of!(ffi::NV2080_CTRL_FIFO_DEVICE_ENTRY, engineName);

/// `NV2080_CTRL_INTERNAL_STATIC_GR_FLOORSWEEPING_MASKS` (sdk/ctrl/ctrl2080/ctrl2080internal.h):
/// `NV2080_CTRL_INTERNAL_MAX_TPC_PER_GPC_COUNT` went from 15 to 32, so `tpcToPesMap` grew and
/// the fields behind it moved (1356 to 1424 bytes per engine).
pub const FS_ELEM: usize = size_of::<ffi::NV2080_CTRL_INTERNAL_STATIC_GR_FLOORSWEEPING_MASKS>();
pub const FS_PARAMS: usize =
    size_of::<ffi::NV2080_CTRL_INTERNAL_STATIC_GR_GET_FLOORSWEEPING_MASKS_PARAMS>();
pub const FS_TPC_TO_PES_MAP: usize = offset_of!(
    ffi::NV2080_CTRL_INTERNAL_STATIC_GR_FLOORSWEEPING_MASKS,
    tpcToPesMap
);
pub const FS_NUM_PES_PER_GPC: usize = offset_of!(
    ffi::NV2080_CTRL_INTERNAL_STATIC_GR_FLOORSWEEPING_MASKS,
    numPesPerGpc
);
pub const FS_TPC_TO_PES_MAP_LEN: usize = (FS_NUM_PES_PER_GPC - FS_TPC_TO_PES_MAP) / 4;
pub const FS_ZCULL_MASK: usize = offset_of!(
    ffi::NV2080_CTRL_INTERNAL_STATIC_GR_FLOORSWEEPING_MASKS,
    zcullMask
);
pub const FS_PHYS_GFX_GPC_MASK: usize = offset_of!(
    ffi::NV2080_CTRL_INTERNAL_STATIC_GR_FLOORSWEEPING_MASKS,
    physGfxGpcMask
);
pub const FS_NUM_GFX_TPC: usize = offset_of!(
    ffi::NV2080_CTRL_INTERNAL_STATIC_GR_FLOORSWEEPING_MASKS,
    numGfxTpc
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ver::v615;

    /// Every control layout the 615 module computes from a binding is either the same in 620
    /// or overridden here.
    #[test]
    fn versioned_layouts_are_overridden_where_they_differ() {
        use core::mem::size_of as s;
        use nvrm_sys::{v615 as a, v620 as b};
        macro_rules! same {
            ($($t:ident),* $(,)?) => {$(
                assert_eq!(s::<a::$t>(), s::<b::$t>(), concat!(stringify!($t), " changed in 620: override it"));
            )*};
        }
        same!(
            NV2080_CTRL_GR_GET_INFO_V2_PARAMS,
            NV2080_CTRL_INTERNAL_STATIC_GR_INFO,
            NV2080_CTRL_INTERNAL_STATIC_GR_GET_INFO_PARAMS,
            NV2080_CTRL_INTERNAL_STATIC_GR_GET_PPC_MASKS_PARAMS,
            NV2080_CTRL_CMD_FB_GET_FB_REGION_INFO_PARAMS,
            NV2080_CTRL_INTERNAL_STATIC_GR_GLOBAL_SM_ORDER,
            NV2080_CTRL_INTERNAL_STATIC_GR_GET_GLOBAL_SM_ORDER_PARAMS,
        );
        assert_eq!((v615::FABRIC_PROBE_INFO_SIZE, FABRIC_PROBE_INFO_SIZE), (16, 24));
        assert_eq!(
            (DEVINFO_PARAMS_SIZE, DEVINFO_ENTRY_SIZE, DEVINFO_ENGINE_DATA, DEVINFO_PBDMA_IDS),
            (3468, 108, 0, 72)
        );
        assert_eq!((DEVINFO_ENTRIES, DEVINFO_NUM_PBDMAS, DEVINFO_ENGINE_NAME), (12, 88, 92));
        assert_eq!((FS_ELEM, FS_PARAMS, FS_TPC_TO_PES_MAP_LEN), (1424, 11392, 32));
        // The masks in front of the map did not move, so the 615 offsets stay in use.
        assert_eq!(
            (
                offset_of!(b::NV2080_CTRL_INTERNAL_STATIC_GR_FLOORSWEEPING_MASKS, gpcMask),
                offset_of!(b::NV2080_CTRL_INTERNAL_STATIC_GR_FLOORSWEEPING_MASKS, tpcMask),
                offset_of!(b::NV2080_CTRL_INTERNAL_STATIC_GR_FLOORSWEEPING_MASKS, tpcCount),
                offset_of!(b::NV2080_CTRL_INTERNAL_STATIC_GR_FLOORSWEEPING_MASKS, physGpcMask),
                FS_TPC_TO_PES_MAP
            ),
            (FS_GPC_MASK, FS_TPC_MASK, FS_TPC_COUNT, FS_PHYS_GPC_MASK, v615::FS_TPC_TO_PES_MAP)
        );
        // Grown at the end only: the fields the device writes stay where they were.
        assert_eq!(s::<b::NV2080_CTRL_INTERNAL_GET_PCIE_P2P_CAPS_PARAMS>(), 5);
        assert_eq!(
            (
                offset_of!(b::NV2080_CTRL_INTERNAL_GET_PCIE_P2P_CAPS_PARAMS, p2pReadCapsStatus),
                offset_of!(b::NV2080_CTRL_INTERNAL_GET_PCIE_P2P_CAPS_PARAMS, p2pWriteCapsStatus)
            ),
            (P2P_READ_CAPS_STATUS, P2P_WRITE_CAPS_STATUS)
        );
        assert_eq!(s::<b::NV2080_CTRL_INTERNAL_INTR_GET_KERNEL_TABLE_PARAMS>(), 2128);
        assert_eq!(
            (
                offset_of!(b::NV2080_CTRL_INTERNAL_INTR_GET_KERNEL_TABLE_PARAMS, tableLen),
                offset_of!(b::NV2080_CTRL_INTERNAL_INTR_GET_KERNEL_TABLE_PARAMS, table),
                offset_of!(b::NV2080_CTRL_INTERNAL_INTR_GET_KERNEL_TABLE_PARAMS, subtreeMap)
            ),
            (INTR_TABLE_LEN, INTR_TABLE, INTR_SUBTREE_MAP)
        );
        assert_eq!(
            (
                offset_of!(b::NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS, hVASpace),
                offset_of!(b::NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS, engineType)
            ),
            (TSG_HVASPACE, TSG_ENGINE_TYPE)
        );
    }

    /// The display structs the device reads or writes are 615's: the measured tables differ
    /// only in fields it does not touch (display/mod.rs).
    #[test]
    fn display_layouts_are_the_615_ones() {
        let table = |t: &'static str| -> Vec<(&'static str, &'static str)> {
            t.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.rsplit_once(' ')).collect()
        };
        let new = table(include_str!("v620/display-layouts.txt"));
        let differ: std::collections::BTreeSet<&str> = table(include_str!("v615/display-layouts.txt"))
            .into_iter()
            .filter(|(k, v)| new.iter().find(|(n, _)| n == k).map(|(_, w)| w) != Some(v))
            .map(|(k, _)| k.split(['.', ' ']).next().unwrap())
            .collect();
        assert_eq!(
            differ.into_iter().collect::<Vec<_>>(),
            [
                // Refused, no panel.
                "NV0073_CTRL_SPECIFIC_DISPLAY_BRIGHTNESS_LTM_PARAMS",
                // Acknowledged without reading the parameters.
                "NV2080_CTRL_INTERNAL_INIT_BRIGHTC_STATE_LOAD_PARAMS",
                // Head index and pixel clock are read, both in front of the new field.
                "NVC372_CTRL_IMP_HEAD",
            ]
        );
    }

    #[test]
    fn identity() {
        assert_eq!(DRIVER_VERSION, nvrm_sys::DriverVersion::V620.as_str());
        assert_eq!(GSP_TRANSPORT, crate::ver::GspTransport::MsgqV2);
    }
}
