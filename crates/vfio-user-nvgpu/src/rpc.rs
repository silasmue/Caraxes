// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The RPC vocabulary the device answers during init (docs/caraxes/gsp-rpc-protocol.md §3-4,
//! docs/caraxes/gsp-abi-610.md (b)-(d)) and the `GspStaticConfigInfo` reply built from
//! the profile, the chip, the board and the WPR layout the guest itself computed. The
//! function numbers and layouts are the guest ABI's ([`crate::ver`]). Every field of the reply is
//! labelled with its provenance (decision D9 in docs/caraxes/README.md): `profile`,
//! `card` (captured from the physical card), `guest` (derived from what the guest wrote),
//! `synthesized` (a constant chosen here, to be replaced by host data in E4).

use crate::board::Board;
use crate::chip::ChipData;
use crate::config::PciIds;
use crate::fb::FbLayout;
use crate::guestmem::GuestMemory;
use crate::ver::common as v;
use nvrm_abi::naming::{self, Backend, NameFormat, Personality, Transport, VirtualGpuSpec};

pub use crate::ver::common::{
    EV_GSP_INIT_DONE, FN_CONTINUATION_RECORD, FN_DUP_OBJECT, FN_FREE, FN_GET_GSP_STATIC_INFO,
    FN_GSP_RM_ALLOC, FN_GSP_RM_CONTROL, FN_GSP_SET_SYSTEM_INFO, FN_INIT_GSP_TRACE_CRASH_BUFFER,
    FN_SET_GUEST_SYSTEM_INFO, FN_SET_REGISTRY, FN_UPDATE_BAR_PDE, NV_ERR_NOT_SUPPORTED, NV_OK,
    STATIC_INFO_SIZE, WPR_META_MAGIC,
};

pub fn function_name(f: u32) -> &'static str {
    match f {
        FN_SET_GUEST_SYSTEM_INFO => "SET_GUEST_SYSTEM_INFO",
        FN_FREE => "FREE",
        FN_DUP_OBJECT => "DUP_OBJECT",
        FN_GET_GSP_STATIC_INFO => "GET_GSP_STATIC_INFO",
        FN_UPDATE_BAR_PDE => "UPDATE_BAR_PDE",
        FN_CONTINUATION_RECORD => "CONTINUATION_RECORD",
        FN_GSP_SET_SYSTEM_INFO => "GSP_SET_SYSTEM_INFO",
        FN_SET_REGISTRY => "SET_REGISTRY",
        FN_GSP_RM_CONTROL => "GSP_RM_CONTROL",
        FN_GSP_RM_ALLOC => "GSP_RM_ALLOC",
        FN_INIT_GSP_TRACE_CRASH_BUFFER => "INIT_GSP_TRACE_CRASH_BUFFER",
        EV_GSP_INIT_DONE => "GSP_INIT_DONE",
        crate::ver::v570::EV_GSP_RUN_CPU_SEQUENCER => "GSP_RUN_CPU_SEQUENCER",
        crate::gspmem::FN_ALLOC_MEMORY => "ALLOC_MEMORY",
        // The GMCAPI commands of the GSP management category share the namespace above
        // 0xFFFF (615 on, gmcapi.rs).
        f @ crate::gmcapi::CMD_GSP_INIT..=crate::gmcapi::CMD_GSP_RESUME_DONE => {
            crate::gmcapi::command_name(f)
        }
        f => crate::gsprpc::function_name(f).unwrap_or("?"),
    }
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    if off + 4 > b.len() {
        return 0;
    }
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn u64_at(b: &[u8], off: usize) -> u64 {
    if off + 8 > b.len() {
        return 0;
    }
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

/// The DWORD entries of a `SET_REGISTRY` payload, a `PACKED_REGISTRY_TABLE`
/// (generated/g_os_nvoc.h:222-235, filled by `RmPackageRegistry`, registry.c:629-704): the
/// entry table after the header, each name a NUL-terminated string at `nameOffset` from the
/// table's first byte. String and binary entries are skipped (the device uses none), as is
/// an entry whose name lies outside the payload.
pub fn packed_registry(payload: &[u8]) -> Vec<(String, crate::gmcapi::RegValue)> {
    let n = u32_at(payload, v::REGISTRY_NUM_ENTRIES) as usize;
    let mut out = Vec::new();
    for i in 0..n {
        let e = v::REGISTRY_ENTRIES + i * v::REGISTRY_ENTRY_SIZE;
        if e + v::REGISTRY_ENTRY_SIZE > payload.len() {
            break;
        }
        if payload[e + v::REGISTRY_ENTRY_TYPE] != v::REGISTRY_TABLE_ENTRY_TYPE_DWORD {
            continue;
        }
        let at = u32_at(payload, e + v::REGISTRY_ENTRY_NAME_OFFSET) as usize;
        let Some(name) = payload.get(at..).and_then(|s| s.split(|b| *b == 0).next()) else {
            continue;
        };
        if at + name.len() >= payload.len() {
            continue; // no terminating NUL inside the payload
        }
        let value = u32_at(payload, e + v::REGISTRY_ENTRY_DATA);
        out.push((
            String::from_utf8_lossy(name).into_owned(),
            crate::gmcapi::RegValue::U32(value),
        ));
    }
    out
}

/// The key of a request in the device lock's work table (dlock.rs `work`): the function,
/// with the command of a control and the class of an allocation.
pub fn work_key(function: u32, payload: &[u8]) -> String {
    match function {
        FN_GSP_RM_CONTROL => format!(
            "{} {:#x}",
            function_name(function),
            u32_at(payload, v::RM_CONTROL_CMD)
        ),
        FN_GSP_RM_ALLOC => format!(
            "{} class {:#x}",
            function_name(function),
            u32_at(payload, v::RM_ALLOC_H_CLASS)
        ),
        _ => function_name(function).to_string(),
    }
}

/// Whether an engine of the host card may start to read the guest's video memory because of
/// this request, so the guest's writes through every BAR1 mapping must have reached it
/// (docs/vfio/bar1-pool.md §18). Of the controls only those of a channel or a channel
/// group (class 0x..6C and 0x..6F, bind and schedule among them) and those of the
/// subdevice's FIFO (0x2080_11xx) can; every other request counts.
pub fn may_start_an_engine(function: u32, payload: &[u8]) -> bool {
    if function != FN_GSP_RM_CONTROL {
        return true;
    }
    let cmd = u32_at(payload, v::RM_CONTROL_CMD);
    matches!((cmd >> 16) & 0xFF, 0x6C | 0x6F) || cmd >> 8 == 0x20_8011
}

/// One line describing a request payload, for the trace.
pub fn describe(function: u32, payload: &[u8]) -> String {
    match function {
        FN_GSP_RM_ALLOC => format!(
            "hClient={:#x} hParent={:#x} hObject={:#x} hClass={:#x} paramsSize={} flags={:#x}",
            u32_at(payload, v::RM_ALLOC_H_CLIENT),
            u32_at(payload, v::RM_ALLOC_H_PARENT),
            u32_at(payload, v::RM_ALLOC_H_OBJECT),
            u32_at(payload, v::RM_ALLOC_H_CLASS),
            u32_at(payload, v::RM_ALLOC_PARAMS_SIZE),
            u32_at(payload, v::RM_ALLOC_FLAGS)
        ),
        FN_GSP_RM_CONTROL => format!(
            "hClient={:#x} hObject={:#x} cmd={:#x} paramsSize={} rpcFlags={:#x}",
            u32_at(payload, v::RM_CONTROL_H_CLIENT),
            u32_at(payload, v::RM_CONTROL_H_OBJECT),
            u32_at(payload, v::RM_CONTROL_CMD),
            u32_at(payload, v::RM_CONTROL_PARAMS_SIZE),
            u32_at(payload, v::RM_CONTROL_RPC_FLAGS)
        ),
        FN_FREE => format!(
            "hRoot={:#x} hParent={:#x} hObject={:#x}",
            u32_at(payload, v::FREE_H_ROOT),
            u32_at(payload, v::FREE_H_PARENT),
            u32_at(payload, v::FREE_H_OBJECT)
        ),
        FN_SET_GUEST_SYSTEM_INFO => format!(
            "vgx {:#x}.{:#x} driver={:?}",
            u32_at(payload, v::GUEST_INFO_VGX_MAJOR),
            u32_at(payload, v::GUEST_INFO_VGX_MINOR),
            guest_driver_version(payload)
        ),
        FN_GSP_SET_SYSTEM_INFO => format!(
            "gpuPhysAddr={:#x} gpuPhysFbAddr={:#x} gpuPhysInstAddr={:#x} bdf={:#x} pciConfigMirror={:#x}+{:#x} PCIDeviceID={:#x} PCISubDeviceID={:#x} rev={:#x} maxUserVa={:#x} hostPageSize={:#x}",
            u64_at(payload, v::SYSINFO_GPU_PHYS_ADDR),
            u64_at(payload, v::SYSINFO_GPU_PHYS_FB_ADDR),
            u64_at(payload, v::SYSINFO_GPU_PHYS_INST_ADDR),
            u64_at(payload, v::SYSINFO_BDF),
            u32_at(payload, v::SYSINFO_PCI_CONFIG_MIRROR_BASE),
            u32_at(payload, v::SYSINFO_PCI_CONFIG_MIRROR_SIZE),
            u32_at(payload, v::SYSINFO_PCI_DEVICE_ID),
            u32_at(payload, v::SYSINFO_PCI_SUB_DEVICE_ID),
            u32_at(payload, v::SYSINFO_PCI_REVISION_ID),
            u64_at(payload, v::SYSINFO_MAX_USER_VA),
            u64_at(payload, v::SYSINFO_HOST_PAGE_SIZE)
        ),
        FN_SET_REGISTRY => format!(
            "size={} entries={}",
            u32_at(payload, v::REGISTRY_SIZE),
            u32_at(payload, v::REGISTRY_NUM_ENTRIES)
        ),
        crate::gmcapi::CMD_GSP_INIT => format!(
            "{} bytes of NVKV system info ({} words)",
            payload.len(),
            payload.len() / 8
        ),
        _ => {
            let head: Vec<String> = payload.iter().take(32).map(|b| format!("{b:02x}")).collect();
            format!("{} bytes: {}", payload.len(), head.join(""))
        }
    }
}

/// The driver version string of a `SET_GUEST_SYSTEM_INFO` request (the first 64 of its
/// 256 bytes, as the trace shows it).
pub fn guest_driver_version(payload: &[u8]) -> String {
    cstr(payload, v::GUEST_INFO_DRIVER_VERSION, 64)
}

/// The BAR0, BAR1, BAR3 and I/O addresses of a `GspSystemInfo` (GSP_SET_SYSTEM_INFO),
/// for `BUS_GET_PCI_BAR_INFO`.
pub fn system_info_bar_addresses(payload: &[u8]) -> Option<[u64; 4]> {
    (payload.len() >= v::SYSINFO_GPU_PHYS_IO_ADDR + 8).then(|| {
        [
            u64_at(payload, v::SYSINFO_GPU_PHYS_ADDR),
            u64_at(payload, v::SYSINFO_GPU_PHYS_FB_ADDR),
            u64_at(payload, v::SYSINFO_GPU_PHYS_INST_ADDR),
            u64_at(payload, v::SYSINFO_GPU_PHYS_IO_ADDR),
        ]
    })
}

fn cstr(b: &[u8], off: usize, max: usize) -> String {
    let end = (off + max).min(b.len());
    let s = &b[off.min(end)..end];
    let n = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf8_lossy(&s[..n]).into_owned()
}

/// What the guest computed for its framebuffer, read from `GspFwWprMeta`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct WprLayout {
    pub fb_size: u64,
    pub gsp_fw_rsvd_start: u64,
    pub non_wpr_heap_offset: u64,
    pub non_wpr_heap_size: u64,
    pub gsp_fw_wpr_start: u64,
    pub frts_offset: u64,
    pub gsp_fw_wpr_end: u64,
    pub vga_workspace_offset: u64,
}

impl WprLayout {
    /// Offsets of the emulated driver's `GspFwWprMeta` (gsp-abi-610.md (a)).
    pub fn read(mem: &GuestMemory, pa: u64) -> Result<Self, String> {
        let mut b = [0u8; v::WPR_META_SIZE];
        if !mem.read(pa, &mut b) {
            return Err(format!("WPR meta at {pa:#x} not mapped"));
        }
        let magic = u64_at(&b, v::WPR_META_MAGIC_OFF);
        if magic != WPR_META_MAGIC {
            return Err(format!("WPR meta at {pa:#x}: magic {magic:#x}"));
        }
        Ok(WprLayout {
            fb_size: u64_at(&b, v::WPR_META_FB_SIZE),
            gsp_fw_rsvd_start: u64_at(&b, v::WPR_META_GSP_FW_RSVD_START),
            non_wpr_heap_offset: u64_at(&b, v::WPR_META_NON_WPR_HEAP_OFFSET),
            non_wpr_heap_size: u64_at(&b, v::WPR_META_NON_WPR_HEAP_SIZE),
            gsp_fw_wpr_start: u64_at(&b, v::WPR_META_GSP_FW_WPR_START),
            frts_offset: u64_at(&b, v::WPR_META_FRTS_OFFSET),
            gsp_fw_wpr_end: u64_at(&b, v::WPR_META_GSP_FW_WPR_END),
            vga_workspace_offset: u64_at(&b, v::WPR_META_VGA_WORKSPACE_OFFSET),
        })
    }
}

/// The identity the device presents (docs/caraxes/identity-profile.md): the profile
/// (name, FB size, GID), the chip (short name), and the board (PCI ids from the
/// config-space capture, VBIOS version, BAR sizes).
#[derive(Clone, Debug)]
pub struct StaticIdentity {
    pub gpu_name: String,
    pub short_name: String,
    pub fb_bytes: u64,
    pub gid: [u8; 16],
    /// Vendor, device, revision and subsystem ids of the emulated function.
    pub pci: PciIds,
    pub vbios_revision: u32,
    pub vbios_oem_revision: u32,
    /// The provenance label of the VBIOS answers, naming the version.
    pub vbios_label: &'static str,
    /// Sizes of the BARs that open a region (BAR0, BAR1, BAR3, BAR5).
    pub bar_sizes: Vec<u64>,
    /// The card's SKU strings (board data `[sku]`), for the 615 static configuration.
    pub sku: Option<crate::board::BoardSku>,
}

impl StaticIdentity {
    /// The identity from the chip, the board, the captured config space and the
    /// profile's FB size and board name, with the default name (transport word,
    /// `Leandro VFIO RTX 2070-4G`). The label
    /// string is created once per call and lives for the process (one call per device).
    pub fn new(
        chip: &ChipData,
        board: &Board,
        pci: PciIds,
        board_name: &str,
        fb_bytes: u64,
    ) -> Self {
        let spec = Self::spec(board_name, fb_bytes);
        Self::from_spec(chip, board, pci, &spec, NameFormat::default(), fb_bytes)
    }

    /// The identity with the guest name generated from `spec` in `format`
    /// (`nvrm_abi::naming`). The GID follows the legacy-format name whatever the
    /// format, so neither the choice nor the 2026-09-24 default switch changes the
    /// guest's UUID.
    pub fn from_spec(
        chip: &ChipData,
        board: &Board,
        pci: PciIds,
        spec: &VirtualGpuSpec,
        format: NameFormat,
        fb_bytes: u64,
    ) -> Self {
        let gpu_name = spec.guest_name_within(format, v::SI_NAME_LEN);
        let gid_seed = spec.guest_name_within(NameFormat::Legacy, v::SI_NAME_LEN);
        StaticIdentity {
            gid: Self::synthetic_gid(&gid_seed, fb_bytes),
            gpu_name,
            short_name: chip.short_name.clone(),
            fb_bytes,
            pci,
            vbios_revision: board.vbios_revision,
            vbios_oem_revision: board.vbios_oem_revision,
            vbios_label: Box::leak(
                format!("card (VBIOS {} from the captured BIT)", board.vbios_version)
                    .into_boxed_str(),
            ),
            bar_sizes: board.region_bar_sizes(),
            sku: board.sku.clone(),
        }
    }

    /// The Caraxes device's spec: transport VFIO, personality `board` (the board
    /// data's `name` or `--board`), profile the guest FB size, backend the host RM.
    pub fn spec(board: &str, fb_bytes: u64) -> VirtualGpuSpec {
        VirtualGpuSpec {
            transport: Transport::Vfio,
            personality: Personality::new(board),
            profile: naming::Profile::from_fb_bytes(fb_bytes),
            backend: Backend::OpenRm,
        }
    }

    /// The default guest name (`nvrm_abi::naming`, transport format):
    /// `Leandro VFIO <board>-<size>` with whole GiB as `G`, else MiB as `M`, the same
    /// rule as Leandro v1.
    pub fn guest_name(board: &str, fb_bytes: u64) -> String {
        Self::guest_name_as(board, fb_bytes, NameFormat::default())
    }

    /// The guest name in `format`, bounded by the static info's name field.
    pub fn guest_name_as(board: &str, fb_bytes: u64, format: NameFormat) -> String {
        Self::spec(board, fb_bytes).guest_name_within(format, v::SI_NAME_LEN)
    }

    /// A stable, non-zero GID derived from the name and size (`synthesized`; E3 replaces
    /// it with the per-VM UUID from Leandro's `grid::vm_uuid`).
    pub fn synthetic_gid(name: &str, fb_bytes: u64) -> [u8; 16] {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in name.bytes().chain(fb_bytes.to_le_bytes()) {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        let mut g = [0u8; 16];
        g[..8].copy_from_slice(&h.to_le_bytes());
        g[8..].copy_from_slice(&h.rotate_left(29).to_le_bytes());
        g[0] |= 1;
        g
    }
}

/// A labelled field of the static-info reply.
#[derive(Clone, Debug)]
pub struct Labelled {
    pub field: &'static str,
    pub value: String,
    pub source: &'static str,
}

/// Build the `GspStaticConfigInfo` of the emulated driver (offsets from
/// docs/caraxes/gsp-abi-610.md); `chip` supplies the engine list.
pub fn build_static_info(
    chip: &'static ChipData,
    id: &StaticIdentity,
    wpr: Option<&WprLayout>,
    layout: &FbLayout,
) -> (Vec<u8>, Vec<Labelled>) {
    let mut b = vec![0u8; STATIC_INFO_SIZE];
    let mut labels = Vec::new();
    let put32 =
        |b: &mut [u8], off: usize, v: u32| b[off..off + 4].copy_from_slice(&v.to_le_bytes());
    fn put64(b: &mut [u8], off: usize, v: u64) {
        b[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }
    fn label(labels: &mut Vec<Labelled>, field: &'static str, value: String, source: &'static str) {
        labels.push(Labelled {
            field,
            value,
            source,
        });
    }

    // gidInfo: index, flags, length, data[256]; the CPU reads data[0..16].
    put32(&mut b, v::SI_GID_LENGTH, 16);
    b[v::SI_GID_DATA..v::SI_GID_DATA + 16].copy_from_slice(&id.gid);
    label(
        &mut labels,
        "gidInfo.data[0..16]",
        hex(&id.gid),
        "synthesized (E4: per-VM UUID)",
    );

    // fbRegionInfoParams: numFBRegions, then the regions. With a host VRAM reservation
    // the usable region is the reservation minus the device's carve-out at its top.
    // Only the owned carve-out and pool are reserved: ctrl2080fb.h defines `reserved`
    // as memory RM needs within that region, not unassigned physical address space.
    // Omit both holes outside the reservation (the host also omits its bottom hole).
    // The guest RM derives its heap's address-space extent from the last region limit;
    // it therefore ends at the reservation end. `layout.addr_space`, MMIO and the
    // guest's already-computed WPR layout still describe the whole physical card.
    let space = layout.addr_space;
    let reserved_end = layout.reservation.map_or(space, |(_, end)| end);
    let (usable_start, usable_end, rsvd_start, source) = match (layout.usable(), wpr) {
        (Some((b, e)), _) if layout.pool > 0 || layout.gfxp > 0 => (
            b,
            e,
            e,
            "reservation (host VRAM fixed allocation; usable = reservation minus the carve-out, the BAR1 pool and the owned-GFXP slots below it, docs/caraxes/bar1-pool.md, gfxpslot.rs)",
        ),
        (Some((b, e)), _) => (
            b,
            e,
            e,
            "reservation (host VRAM fixed allocation; usable = reservation minus the carve-out)",
        ),
        (None, Some(w)) if w.gsp_fw_rsvd_start > 0 && w.gsp_fw_rsvd_start < space => (
            0,
            w.gsp_fw_rsvd_start,
            w.gsp_fw_rsvd_start,
            "guest (WPR meta gspFwRsvdStart)",
        ),
        _ => (
            0,
            space - (160 << 20),
            space - (160 << 20),
            "synthesized fallback (fb - 160 MiB)",
        ),
    };
    put32(&mut b, v::SI_NUM_FB_REGIONS, 2);
    // Compression per VM slice (compression.rs): the usable region, where the guest's heap
    // lives, is compressible; `None` keeps D16 below.
    let compression = crate::compression::GuestView::of(layout, chip);
    // nova-core (since Linux 7.4) and nouveau, the r570 guests, use only regions that
    // support compression and ISO, as every region of a card does (docs/caraxes/nova.md
    // item 13). Without a host reservation no guest PTE reaches a card, so D16 has nothing
    // to protect; with one the slice decides for them too.
    let r570_emulated = layout.reservation.is_none() && crate::ver::older_guest() == Some(570);
    let region = |b: &mut [u8], i: usize, base: u64, limit: u64, reserved: u64, compressed: bool| {
        let o = v::SI_FB_REGIONS + i * v::FB_REGION_SIZE;
        put64(b, o + v::FB_REGION_BASE, base);
        put64(b, o + v::FB_REGION_LIMIT, limit);
        put64(b, o + v::FB_REGION_RESERVED, reserved);
        let perf = o + v::FB_REGION_PERFORMANCE;
        b[perf..perf + 4].copy_from_slice(&1u32.to_le_bytes());
        // The FB region does NOT support compression. The guest's memory manager, told a
        // region is compressible, gives its vidmem surfaces a compressible KIND
        // (GENERIC_MEMORY_COMPRESSIBLE) and a COMPTAGLINE in their PTEs. The reservation
        // is allocated COMPR-NONE, so a copy-engine write through such a PTE drives the L2
        // comptag path into a compression resource that does not exist and hangs (no Xid;
        // host-gr.md, execution.md §6). Worse for isolation: the COMPTAGLINE (PTE bits
        // 55:36) indexes the host's GLOBAL comptag store that the desktop's own compressed
        // surfaces use, so it must never carry a guest value. Reporting no compression
        // makes the guest pick uncompressible kinds (GENERIC_MEMORY 0x06 / PITCH 0x00),
        // COMPTAGLINE 0. Synthesized; fb-model.md §510, memory-model.md.
        // With compression per VM slice the host holds the reservation as compressible
        // backing and writes the host PTEs' lines itself (compression.rs); a region
        // without the flag would make the guest write every compressible PTE of it with
        // the uncompressed kind (virt_mem_allocator_gm107.c:1866-1881, 1931-1943 of 615).
        b[o + v::FB_REGION_SUPPORT_COMPRESSED] = compressed as u8;
        b[o + v::FB_REGION_SUPPORT_ISO] = 1;
    };
    region(&mut b, 0, usable_start, usable_end - 1, 0, compression.is_some() || r570_emulated);
    region(&mut b, 1, rsvd_start, reserved_end - 1, reserved_end - rsvd_start, false);
    label(
        &mut labels,
        "fbRegionInfoParams",
        format!(
            "2 regions: usable [{usable_start:#x}, {usable_end:#x}), reserved [{rsvd_start:#x}, {reserved_end:#x})"
        ),
        source,
    );
    if let Some(view) = &compression {
        label(
            &mut labels,
            "fbRegionInfoParams.fbRegion[0].supportCompressed",
            format!("1 ({})", view.describe()),
            "card+guest (compression slice: the card's 1:1 comptag lines over this VM's reservation, compression.rs)",
        );
    }

    // bIsMigSupported: the chip models MIG (families/mig.rs); without it the kernel drops
    // PDB_PROP_GPU_MIG_SUPPORTED (gpu.c:2188-2196) and nvidia-smi finds no MIG device.
    let mig = crate::families::Families::mig_supported(chip);
    b[v::SI_IS_MIG_SUPPORTED] = mig as u8;
    label(
        &mut labels,
        "bIsMigSupported",
        mig.to_string(),
        "chip (the mig family and its [mig] table, families/mig.rs)",
    );

    // engineCaps: NV2080_ENGINE_TYPE bits of the chip's engines (chip data).
    let caps = chip.engine_caps_mask(v::ENGINE_CAPS_WORDS);
    for (i, c) in caps.iter().enumerate() {
        put32(&mut b, v::SI_ENGINE_CAPS + 4 * i, *c);
    }
    let words: Vec<String> = caps.iter().map(|c| format!("{c:#x}")).collect();
    label(
        &mut labels,
        "engineCaps",
        format!("{} ({})", words.join(" "), chip.engine_caps.summary),
        &chip.engine_caps.source,
    );

    put64(&mut b, v::SI_FB_LENGTH, id.fb_bytes);
    label(
        &mut labels,
        "fb_length",
        format!("{:#x}", id.fb_bytes),
        "profile",
    );
    let name = id.gpu_name.as_bytes();
    let n = name.len().min(v::SI_NAME_LEN - 1);
    b[v::SI_GPU_NAME..v::SI_GPU_NAME + n].copy_from_slice(&name[..n]);
    label(
        &mut labels,
        "gpuNameString",
        id.gpu_name.clone(),
        "profile (guest_card_name)",
    );
    let short = id.short_name.as_bytes();
    let n = short.len().min(v::SI_NAME_LEN - 1);
    b[v::SI_GPU_SHORT_NAME..v::SI_GPU_SHORT_NAME + n].copy_from_slice(&short[..n]);
    label(
        &mut labels,
        "gpuShortNameString",
        id.short_name.clone(),
        "card",
    );

    let (bar1, bar2, pde_source) = match (layout.bar_roots(), wpr) {
        (Some((bar2, bar1)), _) => (
            bar1,
            bar2,
            "reservation carve-out (top 2 MiB; docs/caraxes/memory-model.md)",
        ),
        (None, Some(w)) if w.non_wpr_heap_offset > 0 => (
            w.non_wpr_heap_offset + 0x1000,
            w.non_wpr_heap_offset,
            "guest (WPR meta nonWprHeapOffset; docs/caraxes/fb-model.md)",
        ),
        _ => (rsvd_start + 0x1000, rsvd_start, "synthesized fallback"),
    };
    put64(&mut b, v::SI_BAR1_PDE_BASE, bar1);
    put64(&mut b, v::SI_BAR2_PDE_BASE, bar2);
    label(
        &mut labels,
        "bar1PdeBase/bar2PdeBase",
        format!("{bar1:#x}/{bar2:#x}"),
        pde_source,
    );

    // fwWprLayoutOffset: where the WPR ended up. The kernel RM takes nonWprHeapOffset and
    // frtsOffset from here only where ACR lays the WPR out (GH100, GB20x;
    // kernel_gsp.c:4712-4728); a Turing guest does not read it (gsp-abi-610.md).
    if let Some(w) = wpr {
        put64(
            &mut b,
            v::SI_FW_WPR_NON_WPR_HEAP_OFFSET,
            w.non_wpr_heap_offset,
        );
        put64(&mut b, v::SI_FW_WPR_FRTS_OFFSET, w.frts_offset);
        label(
            &mut labels,
            "fwWprLayoutOffset",
            format!(
                "nonWprHeapOffset {:#x} frtsOffset {:#x}",
                w.non_wpr_heap_offset, w.frts_offset
            ),
            "guest (WPR meta; on GB20x as the FSP model laid it out)",
        );
    }

    b[v::SI_VBIOS_VALID] = 1;
    put32(&mut b, v::SI_VBIOS_SUB_VENDOR, id.pci.sub_vendor as u32);
    put32(&mut b, v::SI_VBIOS_SUB_DEVICE, id.pci.sub_device as u32);
    put32(&mut b, v::SI_VBIOS_REVISION, id.vbios_revision);
    put32(&mut b, v::SI_VBIOS_OEM_REVISION, id.vbios_oem_revision);
    label(
        &mut labels,
        "vbios*",
        format!(
            "valid, subsystem {:#06x}:{:#06x}, revision {:#010x}, oem {:#x}",
            id.pci.sub_vendor, id.pci.sub_device, id.vbios_revision, id.vbios_oem_revision
        ),
        "card (config space, VBIOS BIT)",
    );

    put32(
        &mut b,
        v::SI_H_INTERNAL_CLIENT,
        crate::ctrl::INTERNAL_CLIENT,
    );
    put32(
        &mut b,
        v::SI_H_INTERNAL_DEVICE,
        crate::ctrl::INTERNAL_DEVICE,
    );
    put32(
        &mut b,
        v::SI_H_INTERNAL_SUBDEVICE,
        crate::ctrl::INTERNAL_SUBDEVICE,
    );
    label(
        &mut labels,
        "hInternalClient/Device/Subdevice",
        "0xca7a0001/2/3".into(),
        "synthesized (device-owned handles)",
    );
    label(
        &mut labels,
        "branding, power, platform flags, SKU, PDI, ECID, bBusResetRequired",
        "0".into(),
        "synthesized (desktop GeForce; E4: host controls)",
    );
    (b, labels)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// `[0x1, 0x2]`, on one line (the trace is one line per event).
fn hex_list<T: std::fmt::LowerHex>(v: &[T]) -> String {
    let items: Vec<String> = v.iter().map(|x| format!("{x:#x}")).collect();
    format!("[{}]", items.join(", "))
}

/// The static configuration of the 615 transport: the `GspStaticConfigInfo` image of
/// [`build_static_info`] (the same values and provenance labels as the 610 reply)
/// encoded as the NVGMC_SC keys of the `GMCAPI_CMD_GSP_INIT` response, which
/// `_kgspStaticInfoKeyHandler` decodes into the kernel's own `GspStaticConfigInfo`
/// (kernel_gsp.c:7729-7862 of 615; key table gmcapi_gsp_config.h:30-148).
///
/// Every key carries the value type and index the handler validates, or the whole
/// init fails (gmcapi.rs `sc`). `FB_REGION_COUNT` comes before the indexed region
/// keys, which the handler bounds by it (kernel_gsp.c:7762-7768, 7830-7835). The engine
/// list goes out as NVGMC engine masks (`gmcapi::engine_masks`). Fields the 610 reply
/// left zero (branding, power and misc features, SKU, PDI, ECID) are sent as zero
/// words or not at all; the kernel zeroes the struct before decoding
/// (kernel_gsp.c:7872). `VGX_VERSION` is not sent: the kernel keeps the RPC version it
/// was built with (rpc_common.c:100-104). Returns the payload and one trace line per key.
pub fn static_info_nvkv(
    image: &[u8],
    chip: &ChipData,
    extra: &StaticExtra,
) -> (Vec<u8>, Vec<String>) {
    use crate::gmcapi::{engine_masks, sc, Encoder};
    let mut e = Encoder::new();
    let mut notes = Vec::new();
    let name = cstr(image, v::SI_GPU_NAME, v::SI_NAME_LEN);
    let short = cstr(image, v::SI_GPU_SHORT_NAME, v::SI_NAME_LEN);
    e.string8(0, sc::GPU_NAME_STRING, &name);
    e.string8(0, sc::GPU_SHORT_NAME_STRING, &short);
    notes.push(format!("GPU_NAME_STRING {name:?}, GPU_SHORT_NAME_STRING {short:?}"));
    let gid_len = (u32_at(image, v::SI_GID_LENGTH) as usize).min(16);
    let gid = &image[v::SI_GID_DATA..v::SI_GID_DATA + gid_len];
    e.array8(0, sc::GPU_GID_SHA1, gid);
    notes.push(format!("GPU_GID_SHA1 {}", hex(gid)));
    let handles = [
        u32_at(image, v::SI_H_INTERNAL_CLIENT),
        u32_at(image, v::SI_H_INTERNAL_DEVICE),
        u32_at(image, v::SI_H_INTERNAL_SUBDEVICE),
    ];
    e.seq32(0, sc::INTERNAL_CLIENT_HANDLE, &handles);
    notes.push(format!("INTERNAL_CLIENT/DEVICE/SUBDEVICE_HANDLE {}", hex_list(&handles)));
    if image[v::SI_VBIOS_VALID] != 0 {
        let vbios = [
            u32_at(image, v::SI_VBIOS_SUB_VENDOR),
            u32_at(image, v::SI_VBIOS_SUB_DEVICE),
            u32_at(image, v::SI_VBIOS_REVISION),
            u32_at(image, v::SI_VBIOS_OEM_REVISION),
        ];
        e.seq32(0, sc::VBIOS_SUB_VENDOR, &vbios);
        notes.push(format!("VBIOS_SUB_VENDOR/SUB_DEVICE/REVISION/OEM_REVISION {}", hex_list(&vbios)));
    }
    let regions = u32_at(image, v::SI_NUM_FB_REGIONS).min(sc::FB_REGION_MAX);
    e.imm32(0, sc::FB_REGION_COUNT, regions);
    for i in 0..regions as usize {
        let o = v::SI_FB_REGIONS + i * v::FB_REGION_SIZE;
        let r = [
            u64_at(image, o + v::FB_REGION_BASE),
            u64_at(image, o + v::FB_REGION_LIMIT),
            u64_at(image, o + v::FB_REGION_RESERVED),
        ];
        let perf = u32_at(image, o + v::FB_REGION_PERFORMANCE);
        let mut flags = 0;
        if image[o + v::FB_REGION_SUPPORT_COMPRESSED] != 0 {
            flags |= sc::FB_REGION_FLAGS_IS_COMPRESSION_SUPPORTED;
        }
        if image[o + v::FB_REGION_SUPPORT_ISO] != 0 {
            flags |= sc::FB_REGION_FLAGS_IS_ISO_SUPPORTED;
        }
        e.seq64(i as u16, sc::FB_REGION_BASE, &r);
        e.imm32(i as u16, sc::FB_REGION_PERFORMANCE, perf);
        e.imm32(i as u16, sc::FB_REGION_FLAGS, flags);
        // No region is a GSP carve-out or a reserved heap of the device's layout.
        e.imm32(i as u16, sc::FB_REGION_TAG, sc::FB_REGION_TAG_NONE);
        notes.push(format!(
            "FB_REGION[{i}] base {:#x} limit {:#x} reserved {:#x} performance {perf} flags {flags:#x}",
            r[0], r[1], r[2]
        ));
    }
    let fb_length = u64_at(image, v::SI_FB_LENGTH);
    e.seq64(0, sc::FB_LENGTH, &[fb_length]);
    let pdes = [u64_at(image, v::SI_BAR1_PDE_BASE), u64_at(image, v::SI_BAR2_PDE_BASE)];
    e.seq64(0, sc::BAR1_PDE_BASE, &pdes);
    notes.push(format!("FB_LENGTH {fb_length:#x}, BAR1/BAR2_PDE_BASE {:#x}/{:#x}", pdes[0], pdes[1]));
    // MISC_FEATURES bit 0 IS_MIG_SUPPORTED, bit 5 IS_BUS_RESET_REQUIRED
    // (gmcapi_gsp_config.h:92-98 of 615.71.09).
    let misc = u64::from(image[v::SI_BUS_RESET_REQUIRED] != 0) << 5
        | u64::from(image[v::SI_IS_MIG_SUPPORTED] != 0);
    e.seq64(0, sc::BRANDING, &[0, misc, 0]);
    notes.push(format!("BRANDING 0, MISC_FEATURES {misc:#x}, POWER_FEATURES 0"));
    let caps: Vec<u32> = (0..v::ENGINE_CAPS_WORDS * 32)
        .filter(|&b| u32_at(image, v::SI_ENGINE_CAPS + 4 * (b / 32)) & (1 << (b % 32)) != 0)
        .map(|b| b as u32)
        .collect();
    let (first, masks, unmapped) = engine_masks(&caps);
    e.array64(first, sc::ENGINE_MASK, &masks);
    notes.push(format!(
        "ENGINE_MASK from type {first}: {} ({}{})",
        hex_list(&masks),
        chip.engine_caps.summary,
        if unmapped.is_empty() {
            String::new()
        } else {
            format!("; no NVGMC id for NV2080 types {}", hex_list(&unmapped))
        }
    ));
    // B2 (docs/caraxes/gsp-plan/boot-exchange.md §3.1): the keys with a source. The
    // chip's: silicon, not an emulation model (EMULATION_REV1 0); no SR-IOV on TU106
    // (the `vgpu` family is absent, chip.toml `[features]`: SRIOV_MAX_GFID and the three
    // VF BAR sizes 0); a desktop part without GC6 (POWER_FEATURES 0 above, so the RTD3
    // GC6 board power and PERST# delay are 0).
    e.imm32(0, sc::EMULATION_REV1, 0);
    e.imm32(0, sc::SRIOV_MAX_GFID, 0);
    e.seq64(0, sc::SRIOV_BAR0_SIZE, &[0, 0, 0]);
    e.imm32(0, sc::GC6_RTD3_TOTAL_BOARD_POWER, 0);
    e.imm32(0, sc::GC6_RTD3_PERST_DELAY, 0);
    notes.push(format!(
        "EMULATION_REV1 0, SRIOV_MAX_GFID 0, SRIOV_BAR0/1/2_SIZE 0, GC6_RTD3_* 0 [chip: {} silicon, no SR-IOV, no GC6]",
        chip.short_name
    ));
    // The guest's: the WPR layout it computed itself (GspFwWprMeta at Booter Load).
    if let Some((heap, frts)) = extra.wpr_offsets {
        e.seq64(0, sc::WPR_LAYOUT_NON_WPR_HEAP_OFFSET, &[heap, frts]);
        notes.push(format!(
            "WPR_LAYOUT_NON_WPR_HEAP_OFFSET {heap:#x}, WPR_LAYOUT_FRTS_OFFSET {frts:#x} [guest, GspFwWprMeta]"
        ));
    }
    // The card's: the SKU strings of the capture the board data names.
    if let Some(s) = extra.sku {
        let z = |t: &str| t.bytes().chain([0]).collect::<Vec<u8>>();
        e.array8(0, sc::CHIP_SKU, &z(&s.chip_sku));
        e.array8(0, sc::CHIP_SKU_MODIFIER, &z(&s.chip_sku_modifier));
        notes.push(format!(
            "CHIP_SKU {:?}, CHIP_SKU_MODIFIER {:?} [card, {}]",
            s.chip_sku, s.chip_sku_modifier, s.source
        ));
    }
    // Not sent, with the reason: CHIP_SUB_REV, SKU_BOARD_ID, SKU_CONFIG_VERSION,
    // SKU_BUSINESS_CYCLE, PROJECT*, CDP (no capture of the card carries them); PDI and
    // ECID_INFO (per-card identifiers of the physical card: the guest's identity is the
    // profile's, not the host card's); VMMU_SEGMENT_SIZE (the host's, forwarded as a
    // control on 610; 0 without SR-IOV); VGX_VERSION (see above).
    (e.to_bytes(), notes)
}

/// What the 615 static configuration takes beyond the `GspStaticConfigInfo` image.
#[derive(Clone, Copy, Debug, Default)]
pub struct StaticExtra<'a> {
    /// `nonWprHeapOffset` and `frtsOffset` of the guest's `GspFwWprMeta`.
    pub wpr_offsets: Option<(u64, u64)>,
    pub sku: Option<&'a crate::board::BoardSku>,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A `PACKED_REGISTRY_TABLE` as `RmPackageRegistry` lays it out (registry.c:648-702):
    /// header, entry table, then the names and the non-DWORD data in entry order.
    fn packed_table(entries: &[(&str, u8, u32)]) -> Vec<u8> {
        let mut t = vec![0u8; v::REGISTRY_ENTRIES + v::REGISTRY_ENTRY_SIZE * entries.len()];
        for (i, (name, ty, data)) in entries.iter().enumerate() {
            let e = v::REGISTRY_ENTRIES + i * v::REGISTRY_ENTRY_SIZE;
            let at = t.len() as u32;
            t.extend_from_slice(name.as_bytes());
            t.push(0);
            t[e..e + 4].copy_from_slice(&at.to_le_bytes());
            t[e + v::REGISTRY_ENTRY_TYPE] = *ty;
            t[e + v::REGISTRY_ENTRY_DATA..e + v::REGISTRY_ENTRY_DATA + 4].copy_from_slice(&data.to_le_bytes());
            t[e + v::REGISTRY_ENTRY_LENGTH..e + v::REGISTRY_ENTRY_LENGTH + 4].copy_from_slice(&4u32.to_le_bytes());
        }
        let size = t.len() as u32;
        t[0..4].copy_from_slice(&size.to_le_bytes());
        t[4..8].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        t
    }

    /// The 610 guest's registry reaches the device through SET_REGISTRY (the 615 guest's
    /// through GSP_INIT); the device reads its DWORD entries and checks the keys it needs.
    /// The requests before which the guest's writes through every BAR1 mapping go home.
    #[test]
    fn the_requests_that_may_start_an_engine() {
        let control = |cmd: u32| {
            let mut p = vec![0u8; 64];
            p[v::RM_CONTROL_CMD..v::RM_CONTROL_CMD + 4].copy_from_slice(&cmd.to_le_bytes());
            may_start_an_engine(FN_GSP_RM_CONTROL, &p)
        };
        // Bind and schedule of a channel and a group, a preempt, the FIFO's channel switch.
        for cmd in [0xA06F_0103, 0xA06F_0104, 0xA06C_0101, 0xA06C_0105, 0x2080_110B] {
            assert!(control(cmd), "{cmd:#x}");
        }
        // The clock and power queries of the Windows driver, a display control.
        for cmd in [0x2080_A613, 0x2080_A612, 0x2080_9004, 0x0073_0120, 0x5070_0117] {
            assert!(!control(cmd), "{cmd:#x}");
        }
        assert!(may_start_an_engine(FN_GSP_RM_ALLOC, &[0; 64]));
    }

    #[test]
    fn set_registry_entries() {
        use crate::gmcapi::RegValue;
        let t = packed_table(&[
            ("RmDisableGlobalCeUtils", 1, 1),
            ("RmSomeString", 3, 0x40),
            ("RMDisableScrubOnFree", 1, 1),
            ("RmRcWatchdog", 1, 0),
        ]);
        let e = packed_registry(&t);
        assert_eq!(
            e,
            vec![
                ("RmDisableGlobalCeUtils".to_string(), RegValue::U32(1)),
                ("RMDisableScrubOnFree".to_string(), RegValue::U32(1)),
                ("RmRcWatchdog".to_string(), RegValue::U32(0)),
            ]
        );
        assert!(crate::gspboot::missing_guest_keys(&e).is_empty());
        // The ladder's vm6 guest: no caraxes.conf, so none of the three keys.
        let bare = packed_registry(&packed_table(&[("ResmanDebugLevel", 1, 0)]));
        assert_eq!(crate::gspboot::missing_guest_keys(&bare).len(), 3);
        // Truncated tables and names without a NUL inside the payload are skipped.
        assert!(packed_registry(&t[..v::REGISTRY_ENTRIES + 4]).is_empty());
        let mut cut = t.clone();
        cut.truncate(t.len() - 1);
        assert_eq!(packed_registry(&cut).len(), 2);
        assert!(packed_registry(&[]).is_empty());
    }

    /// The key checks of `_kgspStaticInfoKeyHandler` (kernel_gsp.c:7729-7862 of 615),
    /// for every key the table has: the value type, index 0 for plain keys, an index
    /// below FB_REGION_COUNT (sent first) for the region keys, the array bounds of the
    /// struct fields (names 64 bytes, GID data 256, ECID two words). An error is what
    /// makes the kernel's GSP_INIT fail.
    pub(crate) fn kernel_accepts(words: &[u64]) -> Result<Vec<crate::gmcapi::Entry>, String> {
        use crate::gmcapi::{decode, sc, Value};
        let entries = decode(words)?;
        let mut regions: Option<u32> = None;
        for e in &entries {
            let (k, i) = (e.key, e.index as u32);
            let single = |ok: bool| if ok && i == 0 { Ok(()) } else { Err(()) };
            let r = match (k, &e.value) {
                (sc::FB_REGION_COUNT, Value::U32(n)) if i == 0 && *n <= sc::FB_REGION_MAX => {
                    regions = Some(*n);
                    Ok(())
                }
                (0x0011..=0x0013, Value::U32(_)) => {
                    if i < regions.unwrap_or(0) { Ok(()) } else { Err(()) }
                }
                (0x1011..=0x1013, Value::U64(_)) => {
                    if i < regions.unwrap_or(0) { Ok(()) } else { Err(()) }
                }
                (0x0001..=0x0005 | 0x0030 | 0x0031 | 0x0050..=0x0053 | 0x0200 | 0x0210 | 0x0FF0..=0x0FF2, v) => {
                    single(matches!(v, Value::U32(_)))
                }
                (0x0020 | 0x1000..=0x1002 | 0x1010 | 0x1020 | 0x1021 | 0x1050 | 0x1080 | 0x1081 | 0x1200..=0x1202, v) => {
                    single(matches!(v, Value::U64(_)))
                }
                (0x2000 | 0x2001, Value::U8s(b)) => single(!b.is_empty()),
                (0x2002, Value::U8s(b)) => single(b.len() <= 256),
                (0x2003..=0x2008, Value::U8s(_)) => single(true),
                (0x1040, Value::U64s(v)) => single(v.len() <= 2),
                (sc::ENGINE_MASK, Value::U64s(_)) => Ok(()),
                // A key of the table with the wrong type, index or count.
                (0x0010..=0x0013 | 0x1011..=0x1013 | 0x1040 | 0x1100 | 0x2000..=0x2008, _) => {
                    Err(())
                }
                _ => Ok(()), // not a key of the table: ignored (kernel_gsp.c:7850-7853)
            };
            r.map_err(|_| format!("the kernel refuses key {k:#06x} index {i} value {}", e.value))?;
        }
        Ok(entries)
    }

    #[test]
    fn static_info_as_nvkv_keys() {
        use crate::gmcapi::{sc, words, Value};
        let f = crate::fixture::rtx2070();
        let id = f.identity(4 << 30);
        let wpr = WprLayout {
            fb_size: 4 << 30,
            gsp_fw_rsvd_start: 0xF760_0000,
            non_wpr_heap_offset: 0xF760_0000,
            non_wpr_heap_size: 0x10_0000,
            gsp_fw_wpr_start: 0xF770_0000,
            frts_offset: 0xFFE0_0000,
            gsp_fw_wpr_end: 0xFFF0_0000,
            vga_workspace_offset: 0xFFF0_0000,
        };
        let (img, _) = build_static_info(f.chip.data(), &id, Some(&wpr), &FbLayout::plain(4 << 30));
        let sku = crate::board::BoardSku {
            chip_sku: "400".into(),
            chip_sku_modifier: "A1".into(),
            source: "test".into(),
        };
        let extra = StaticExtra { wpr_offsets: Some((0xE000_0000, 0xFFE0_0000)), sku: Some(&sku) };
        let (bytes, notes) = static_info_nvkv(&img, f.chip.data(), &extra);
        assert!(bytes.len() <= crate::gmcapi::GSP_INIT_MAX_RESPONSE);
        let entries = kernel_accepts(&words(&bytes)).unwrap();
        let get = |k: u16, i: u16| {
            entries
                .iter()
                .find(|e| e.key == k && e.index == i)
                .map(|e| e.value.clone())
                .unwrap_or_else(|| panic!("key {k:#x}[{i}] missing"))
        };
        assert_eq!(get(sc::GPU_NAME_STRING, 0).as_str().as_deref(), Some("Leandro VFIO RTX 2070-4G"));
        assert_eq!(get(sc::GPU_SHORT_NAME_STRING, 0).as_str().as_deref(), Some("TU106"));
        assert_eq!(get(sc::GPU_GID_SHA1, 0), Value::U8s(id.gid.to_vec()));
        assert_eq!(get(sc::FB_LENGTH, 0), Value::U64(4 << 30));
        assert_eq!(get(sc::FB_REGION_COUNT, 0), Value::U32(2));
        assert_eq!(get(sc::FB_REGION_LIMIT, 0), Value::U64(0xF75F_FFFF));
        assert_eq!(get(sc::FB_REGION_RESERVED, 1), Value::U64((4u64 << 30) - 0xF760_0000));
        // ISO only: no compression (build_static_info, fb-model.md).
        assert_eq!(get(sc::FB_REGION_FLAGS, 0), Value::U32(sc::FB_REGION_FLAGS_IS_ISO_SUPPORTED));
        assert_eq!(get(sc::BAR2_PDE_BASE, 0), Value::U64(0xF760_0000));
        assert_eq!(get(sc::INTERNAL_CLIENT_HANDLE, 0), Value::U32(0xCA7A_0001));
        assert_eq!(get(sc::INTERNAL_SUBDEVICE_HANDLE, 0), Value::U32(0xCA7A_0003));
        assert_eq!(get(sc::VBIOS_SUB_VENDOR, 0), Value::U32(0x1458));
        assert_eq!(get(sc::VBIOS_REVISION, 0), Value::U32(0x9006_3D00));
        // GR0, COPY0-8, NVDEC0, NVENC0, SW, SEC2, HOST as NVGMC masks from type GR, each
        // NV2080 number as the GMC id of the same RM type (gmcapi.rs `engine_masks`).
        match get(sc::ENGINE_MASK, 1) {
            Value::U64s(m) => assert_eq!(&m[..], &[1, 0x1FF | 1 << 10 | 1 << 18, 1 << 5, 0b110]),
            v => panic!("{v:?}"),
        }
        assert!(notes.iter().any(|n| n.starts_with("ENGINE_MASK from type 1")), "{notes:?}");
        // B2: the keys with a source.
        assert_eq!(get(sc::FB_REGION_TAG, 1), Value::U32(sc::FB_REGION_TAG_NONE));
        assert_eq!(get(sc::EMULATION_REV1, 0), Value::U32(0));
        assert_eq!(get(sc::SRIOV_MAX_GFID, 0), Value::U32(0));
        assert_eq!(get(sc::SRIOV_BAR0_SIZE + 2, 0), Value::U64(0));
        assert_eq!(get(sc::GC6_RTD3_PERST_DELAY, 0), Value::U32(0));
        assert_eq!(get(sc::WPR_LAYOUT_FRTS_OFFSET, 0), Value::U64(0xFFE0_0000));
        assert_eq!(get(sc::CHIP_SKU, 0), Value::U8s(b"400\0".to_vec()));
        assert_eq!(get(sc::CHIP_SKU_MODIFIER, 0), Value::U8s(b"A1\0".to_vec()));
        // The board data carries the card's SKU with its capture.
        let s = id.sku.as_ref().expect("rtx2070 [sku]");
        assert_eq!((s.chip_sku.as_str(), s.chip_sku_modifier.as_str()), ("400", "A1"));
        // What the kernel refuses, the check refuses: a region key before the count, a
        // U64 key sent as U32.
        let mut bad = crate::gmcapi::Encoder::new();
        bad.seq64(0, sc::FB_REGION_BASE, &[0, 1, 2]);
        assert!(kernel_accepts(bad.words()).is_err());
        let mut bad = crate::gmcapi::Encoder::new();
        bad.imm32(0, sc::FB_LENGTH, 1);
        assert!(kernel_accepts(bad.words()).is_err());
    }

    #[test]
    fn static_info_with_a_reservation() {
        // The 4 GiB profile on the RTX 2070 host: reservation [0xe9000000, 0x1e9000000),
        // FB address space 8 GiB, the guest's WPR from 0x1f7600000 (memory-model.md §1).
        let f = crate::fixture::rtx2070();
        let id = f.identity(4 << 30);
        let layout = FbLayout::reserved(4 << 30, 8 << 30, 0xE900_0000, 0x1_E900_0000).unwrap();
        let wpr = WprLayout {
            fb_size: 8 << 30,
            gsp_fw_rsvd_start: 0x1_F760_0000,
            non_wpr_heap_offset: 0x1_F760_0000,
            non_wpr_heap_size: 0x10_0000,
            gsp_fw_wpr_start: 0x1_F770_0000,
            frts_offset: 0x1_FFE0_0000,
            gsp_fw_wpr_end: 0x1_FFF0_0000,
            vga_workspace_offset: 0x1_FFF0_0000,
        };
        let (b, labels) = build_static_info(f.chip.data(), &id, Some(&wpr), &layout);
        let r = |i: usize, o: usize| u64_at(&b, v::SI_FB_REGIONS + i * v::FB_REGION_SIZE + o);
        assert_eq!(u32_at(&b, v::SI_NUM_FB_REGIONS), 2);
        assert_eq!(
            (r(0, 0), r(0, 8), r(0, 16)),
            (0xE900_0000, 0x1_E8DF_FFFF, 0)
        );
        assert_eq!(
            (r(1, 0), r(1, 8), r(1, 16)),
            (
                0x1_E8E0_0000,
                0x1_E8FF_FFFF,
                2 << 20
            )
        );
        // nvidia-smi's total stays the profile.
        assert_eq!(u64_at(&b, v::SI_FB_LENGTH), 4 << 30);
        assert_eq!(u64_at(&b, v::SI_BAR2_PDE_BASE), 0x1_E8E0_0000);
        assert_eq!(u64_at(&b, v::SI_BAR1_PDE_BASE), 0x1_E8E0_1000);
        assert!(labels
            .iter()
            .any(|l| l.field == "fbRegionInfoParams" && l.source.starts_with("reservation")));
        // P21 design H: a 64 MiB BAR1 pool ends the usable region 64 MiB lower and is
        // reported reserved with the carve-out; the BAR roots stay.
        let pooled = layout.with_pool(64 << 20).unwrap();
        let (b, labels) = build_static_info(f.chip.data(), &id, Some(&wpr), &pooled);
        let r = |i: usize, o: usize| u64_at(&b, v::SI_FB_REGIONS + i * v::FB_REGION_SIZE + o);
        assert_eq!((r(0, 0), r(0, 8)), (0xE900_0000, 0x1_E4DF_FFFF));
        assert_eq!((r(1, 0), r(1, 16)), (0x1_E4E0_0000, 66 << 20));
        assert_eq!(u64_at(&b, v::SI_BAR1_PDE_BASE), 0x1_E8E0_1000);
        assert!(labels
            .iter()
            .any(|l| l.field == "fbRegionInfoParams" && l.source.contains("BAR1 pool")));
    }

    /// Compression per VM slice (compression.rs): the usable region says
    /// `supportCompressed`, the reserved one never does, and nothing else of the static
    /// info moves; off is byte for byte the D16 image. The 615 guest reads the flag from
    /// the NVKV key FB_REGION_FLAGS (kernel_gsp.c:7832 of 615).
    #[test]
    fn static_info_under_compression() {
        use crate::gmcapi::{sc, words, Value};
        let f = crate::fixture::rtx2070();
        let id = f.identity(4 << 30);
        let plain = FbLayout::reserved(4 << 30, 8 << 30, 0xE900_0000, 0x1_E900_0000).unwrap();
        let (d16, _) = build_static_info(f.chip.data(), &id, None, &plain);
        let (off, _) = build_static_info(f.chip.data(), &id, None, &plain.with_compression(false).unwrap());
        assert_eq!(off, d16);
        let (on, labels) = build_static_info(f.chip.data(), &id, None, &plain.with_compression(true).unwrap());
        let flag = |b: &[u8], i: usize| b[v::SI_FB_REGIONS + i * v::FB_REGION_SIZE + v::FB_REGION_SUPPORT_COMPRESSED];
        assert_eq!((flag(&d16, 0), flag(&d16, 1)), (0, 0));
        assert_eq!((flag(&on, 0), flag(&on, 1)), (1, 0));
        let changed: Vec<usize> = (0..on.len()).filter(|&i| on[i] != d16[i]).collect();
        assert_eq!(changed, vec![v::SI_FB_REGIONS + v::FB_REGION_SUPPORT_COMPRESSED]);
        assert!(labels
            .iter()
            .any(|l| l.field == "fbRegionInfoParams.fbRegion[0].supportCompressed" && l.value.contains("0xe901..=0x1e8e0")));
        // A costume presenting GA106 over the same reservation stays uncompressed.
        let ga106 = crate::chip::by_name("ga106").unwrap().data();
        let (g, _) = build_static_info(ga106, &id, None, &plain.with_compression(true).unwrap());
        assert_eq!(flag(&g, 0), 0);
        let extra = StaticExtra { wpr_offsets: None, sku: None };
        for (img, want) in [(&d16, 0), (&on, sc::FB_REGION_FLAGS_IS_COMPRESSION_SUPPORTED)] {
            let (bytes, _) = static_info_nvkv(img, f.chip.data(), &extra);
            let entries = kernel_accepts(&words(&bytes)).unwrap();
            let flags = |i: u16| {
                entries
                    .iter()
                    .find(|e| e.key == sc::FB_REGION_FLAGS && e.index == i)
                    .map(|e| e.value.clone())
                    .unwrap()
            };
            assert_eq!(flags(0), Value::U32(want | sc::FB_REGION_FLAGS_IS_ISO_SUPPORTED));
            assert_eq!(flags(1), Value::U32(sc::FB_REGION_FLAGS_IS_ISO_SUPPORTED));
        }
    }

    /// An r570 guest finds a usable region in pure emulation (nova-core of Linux 7.4 fails
    /// its probe with ENODEV without one), and D16 holds for it once a host reservation
    /// backs the FB. Every other guest sees no compression either way.
    #[test]
    fn r570_guests_find_a_usable_region_without_a_host() {
        use crate::ver::{GuestAbi, TestGuest};
        let f = crate::fixture::rtx2070();
        let id = f.identity(1 << 30);
        let reserved = FbLayout::reserved(4 << 30, 8 << 30, 0xE900_0000, 0x1_E900_0000).unwrap();
        for (guest, layout, want) in [
            (GuestAbi::V570, FbLayout::plain(1 << 30), 1),
            (GuestAbi::V570, reserved, 0),
            (GuestAbi::V610, FbLayout::plain(1 << 30), 0),
            (GuestAbi::V615, FbLayout::plain(1 << 30), 0),
            (GuestAbi::V620, FbLayout::plain(1 << 30), 0),
        ] {
            let _g = TestGuest::set(guest);
            let (b, _) = build_static_info(f.chip.data(), &id, None, &layout);
            let flag = |i: usize| b[v::SI_FB_REGIONS + i * v::FB_REGION_SIZE + v::FB_REGION_SUPPORT_COMPRESSED];
            assert_eq!((flag(0), flag(1)), (want, 0), "{guest}");
        }
    }

    #[test]
    fn reserved_regions_describe_only_owned_memory_in_each_slot() {
        use crate::gmcapi::{sc, words, Value};
        let f = crate::fixture::rtx2070();
        let profile = 1u64 << 30;
        let id = f.identity(profile);
        // The Windows slot 0 and slot 4 reservations have the same capacity, even
        // though the unassigned gap to the card's 8 GiB top differs by 4 GiB.
        for base in [0x1_A980_0000u64, 0xA980_0000] {
            let end = base + profile;
            for pool in [0, 64u64 << 20] {
                let mut layout = FbLayout::reserved(profile, 8 << 30, base, end).unwrap();
                if pool != 0 {
                    layout = layout.with_pool(pool).unwrap();
                }
                let (b, _) = build_static_info(f.chip.data(), &id, None, &layout);
                let r = |i: usize, o: usize| {
                    u64_at(&b, v::SI_FB_REGIONS + i * v::FB_REGION_SIZE + o)
                };
                let reserved = (2 << 20) + pool;
                assert_eq!(u32_at(&b, v::SI_NUM_FB_REGIONS), 2);
                assert_eq!(r(0, v::FB_REGION_BASE), base);
                assert_eq!(r(0, v::FB_REGION_LIMIT) + 1, end - reserved);
                assert_eq!(r(0, v::FB_REGION_RESERVED), 0);
                assert_eq!(r(1, v::FB_REGION_BASE), end - reserved);
                assert_eq!(r(1, v::FB_REGION_LIMIT) + 1, end);
                assert_eq!(r(1, v::FB_REGION_RESERVED), reserved);
                let mut described = 0;
                for i in 0..2 {
                    let lo = r(i, v::FB_REGION_BASE);
                    let hi = r(i, v::FB_REGION_LIMIT);
                    assert!(base <= lo && lo <= hi && hi < end);
                    described += hi - lo + 1;
                }
                assert_eq!(described, profile);
                assert_eq!(u64_at(&b, v::SI_FB_LENGTH), profile);
                assert_eq!(layout.addr_space, 8 << 30);
                // memmgrInitBaseFbRegions_FWCLIENT rounds the last limit up to MiB.
                // That guest heap extent now ends at the reservation, not at 8 GiB.
                let extent = ((r(1, v::FB_REGION_LIMIT) + (1 << 20) - 1) >> 20) << 20;
                assert_eq!(extent, end);
                for field in [v::SI_BAR1_PDE_BASE, v::SI_BAR2_PDE_BASE] {
                    let root = u64_at(&b, field);
                    assert!(root >= end - (2 << 20) && root + 4096 <= extent);
                }
                // Verify the same bounded regions survive the 615 NVKV transport.
                let extra = StaticExtra { wpr_offsets: None, sku: None };
                let (bytes, _) = static_info_nvkv(&b, f.chip.data(), &extra);
                let entries = kernel_accepts(&words(&bytes)).unwrap();
                for (key, value) in [
                    (sc::FB_REGION_LIMIT, end - 1),
                    (sc::FB_REGION_RESERVED, reserved),
                ] {
                    assert!(entries.iter().any(|e| {
                        e.key == key && e.index == 1 && e.value == Value::U64(value)
                    }));
                }
            }
        }
    }

    #[test]
    fn plain_static_info_without_wpr_keeps_the_fallback_reservation() {
        let f = crate::fixture::rtx2070();
        let profile = 1u64 << 30;
        let id = f.identity(profile);
        let (b, _) = build_static_info(f.chip.data(), &id, None, &FbLayout::plain(profile));
        let r = |i: usize, o: usize| {
            u64_at(&b, v::SI_FB_REGIONS + i * v::FB_REGION_SIZE + o)
        };
        assert_eq!(r(0, v::FB_REGION_BASE), 0);
        assert_eq!(r(0, v::FB_REGION_LIMIT) + 1, profile - (160 << 20));
        assert_eq!(r(1, v::FB_REGION_LIMIT) + 1, profile);
        assert_eq!(r(1, v::FB_REGION_RESERVED), 160 << 20);
        assert_eq!(u64_at(&b, v::SI_FB_LENGTH), profile);
    }

    #[test]
    fn static_info_layout() {
        let f = crate::fixture::rtx2070();
        let id = f.identity(4 << 30);
        assert_eq!(id.gpu_name, "Leandro VFIO RTX 2070-4G");
        assert_eq!(
            StaticIdentity::guest_name("RTX 2070", 130 << 20),
            "Leandro VFIO RTX 2070-130M"
        );
        let spec = StaticIdentity::spec("RTX 2070", 4 << 30);
        assert_eq!(spec.guest_name(NameFormat::Legacy), "Leandro RTX 2070-4G");
        let t = StaticIdentity::from_spec(
            f.chip.data(),
            &f.board,
            id.pci,
            &spec,
            NameFormat::Legacy,
            4 << 30,
        );
        assert_eq!(t.gpu_name, "Leandro RTX 2070-4G");
        assert_eq!(t.gid, id.gid, "the name format leaves the GID alone");
        // The seed is the legacy name, so the default switch kept the guest UUID
        // every recorded run shows (GPU-9bd7b93d-3d23-c074-6704-984ef33ab7a7).
        assert_eq!(
            id.gid,
            StaticIdentity::synthetic_gid("Leandro RTX 2070-4G", 4 << 30)
        );
        assert_eq!(
            id.gid,
            [
                0x9b, 0xd7, 0xb9, 0x3d, 0x3d, 0x23, 0xc0, 0x74, 0x67, 0x04, 0x98, 0x4e, 0xf3, 0x3a,
                0xb7, 0xa7
            ]
        );
        let wpr = WprLayout {
            fb_size: 4 << 30,
            gsp_fw_rsvd_start: 0xF760_0000,
            non_wpr_heap_offset: 0xF760_0000,
            non_wpr_heap_size: 0x10_0000,
            gsp_fw_wpr_start: 0xF770_0000,
            frts_offset: 0xFFE0_0000,
            gsp_fw_wpr_end: 0xFFF0_0000,
            vga_workspace_offset: 0xFFF0_0000,
        };
        let (b, labels) =
            build_static_info(f.chip.data(), &id, Some(&wpr), &FbLayout::plain(4 << 30));
        assert_eq!(b.len(), STATIC_INFO_SIZE);
        assert_ne!(&b[0x0C..0x1C], &[0u8; 16]);
        assert_eq!(u32_at(&b, 0x140), 2);
        assert_eq!(u64_at(&b, 0x148 + 8), 0xF75F_FFFF);
        assert_eq!(u64_at(&b, 0x148 + 56), 0xF760_0000);
        assert_eq!(u64_at(&b, 0x148 + 56 + 16), (4u64 << 30) - 0xF760_0000);
        assert_eq!(u64_at(&b, 0x540), 4 << 30);
        assert_eq!(cstr(&b, 0x548, 64), "Leandro VFIO RTX 2070-4G");
        assert_eq!(cstr(&b, 0x588, 64), "TU106");
        assert_eq!(u64_at(&b, 0x5E8), 0xF760_0000);
        assert_eq!(u32_at(&b, 0x52C) & 2, 2);
        assert_eq!(u32_at(&b, 0x530) & (1 << 6), 1 << 6);
        assert_eq!(u32_at(&b, 0x608), 0xCA7A_0001);
        assert_eq!(b[0x638], 0);
        assert_eq!(u32_at(&b, 0x5F4), 0x1458);
        assert_eq!(u32_at(&b, 0x5FC), 0x9006_3D00);
        assert!(labels.iter().any(|l| l.field == "engineCaps"
            && l.value == "0x80bfe02 0xc4 0x0 (GR0, CE0-8, NVDEC0, NVENC0, SW, SEC2, HOST)"
            && l.source == "synthesized (TU106 child list; E4: host GET_ENGINES_V2)"));
        assert!(labels
            .iter()
            .any(|l| l.field == "fb_length" && l.source == "profile"));
        assert_eq!(
            describe(
                FN_GSP_RM_CONTROL,
                &[1, 0, 0, 0, 2, 0, 0, 0, 0x1c, 0x0a, 0x80, 0x20]
            ),
            "hClient=0x1 hObject=0x2 cmd=0x20800a1c paramsSize=0 rpcFlags=0x0"
        );
    }
}
