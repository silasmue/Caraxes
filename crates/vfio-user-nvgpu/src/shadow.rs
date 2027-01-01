// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Shadow VA space for the GR kernel launch (variant c1s, exec-formats.md §4.5,
//! decision D17 route 4 stage 1). A GR channel cannot run through the guest's own root
//! from user space: an externally-owned VAS cannot schedule GR, and a replayed VAS makes
//! the host RM build its GR context in the host kernel's own tables, unreachable through
//! the guest root (Xid 38, experiments.md d-gr-c2). The route that stays on the decided
//! design is to run the GR channel on a **normal host-managed VAS** (so the host RM's
//! own context buffers, set B, allocate and resolve as usual) and mirror the guest's
//! own work (set A: GPFIFO, pushbuffers, QMDs, constants, shader/local memory,
//! semaphores) into that VAS at the **same VAs**, through the RM API, by walking the
//! guest root and issuing fixed-VA `RM_MAP_MEMORY_DMA` calls.
//!
//! Every mapped PA is validated first (D17 stage 1's filter): a vidmem leaf must lie
//! wholly in the reservation and carry an uncompressible kind; a sysmem leaf must lie
//! wholly in a registered guest-RAM descriptor. Anything else is refused, counted and
//! logged with VA, PA, aperture and reason, and never mapped (D16/D17 isolation).
//! With real compression per slice (`LVFIO_COMPRESSION=slice`, decision D16b,
//! compslice.rs) the kind filter is the D16b allowlist instead: compressible kinds map on
//! covered slice pages and are downgraded elsewhere, and the shadow samples the host PTEs
//! it made against the slice's comptag lines.
//!
//! **Dynamic mirroring (2026-09-24).** The guest keeps mapping set-A while it works, so
//! the mirror is a diff: [`ShadowVas::apply`] compares the guest's leaves with what is
//! mirrored, **unmaps** (NVOS47) every leaf that vanished or changed, and maps what is
//! new. Mapped VAs live in fixed-granularity virtual objects that never grow: one
//! `NV50_MEMORY_VIRTUAL` per 2 MiB-aligned region and page class, created at first use
//! and freed when the region empties or changes class. A region whose object the host
//! refuses (a VA collision with the host RM's own set-B buffers) or that touches an
//! excluded set-B range falls back to one exactly-sized virtual object per leaf.
//!
//! **Mapping package (llm/design/vfio/mapping.md, 2026-09-24).**
//! - *Incremental.* The walk is the cached walk of ptcache.rs: only the table pages the
//!   guest wrote are read again, and only the 2 MiB units whose leaves changed are
//!   diffed.
//! - *Coalesced.* New leaves that are contiguous in VA and in the backing (same region
//!   object, memory handle, page size and kind, adjacent offsets) are mapped with one
//!   `RM_MAP_MEMORY_DMA`. A later change of part of such a run unmaps only that part (the
//!   RM splits the mapping, `virtmemUnmapFrom_IMPL`), so the rest of the run, which a
//!   running kernel may use, never goes away.
//! - *Budget.* The device counts its live RM mappings over all its shadow VA spaces; a
//!   run past the budget ([`DEFAULT_MAP_BUDGET`], [`CACHED_MAP_BUDGET`]) is refused with an
//!   error line and never mapped (the guest's access then faults on its own channel).
//! - *Incremental teardown.* A shadow VA space is freed by unmapping its runs in bounded
//!   batches with a pause between them, then freeing its objects the same way, so the
//!   host RM never holds its GPU lock over a teardown of thousands of mappings (parallel.md
//!   §2.4: half a million mappings in one free held it for minutes).
//!
//! **Fewer host RM calls (llm/design/vfio/memory-model.md §7, 2026-09-25).**
//! - *Gather descriptors.* A VA-contiguous stretch of 4 KiB sysmem leaves whose guest pages
//!   are scattered (the guest driver's page pool hands them out one by one, mapping.md §2)
//!   is mapped from one gather descriptor (hostmem.rs `gather`): the stretch's pages, each
//!   the filter's answer, back to back in one OS descriptor, so one `RM_MAP_MEMORY_DMA`
//!   maps the whole stretch. The descriptor is freed when its last mapping is gone. For GPU
//!   cacheable leaves the gather is also the one address of its pages on the card, in every
//!   shadow VA space (cachehome.rs).
//! - *Whole-region frees.* When the guest empties a 2 MiB region that holds at least
//!   [`BULK_MIN_RUNS`] runs, the shadow frees the region object with its mappings in one
//!   `RM_FREE` (the RM unmaps them itself) instead of one NVOS47 per run; the teardown does
//!   the same, about [`TEARDOWN_BATCH`] mappings per step.
//! - *Deferred TLB invalidation* (off: it measured
//!   no gain, the per-call cost is not the invalidate). Every map and unmap of a plan or a
//!   teardown step then carries the RM's `DEFER_TLB_INVALIDATION` flag, and the shadow owes
//!   the VAS one `NV0080_CTRL_CMD_DMA_INVALIDATE_TLB`, paid ([`ShadowVas::settle`]) before
//!   any virtual object is freed, at the end of every plan (so before the doorbell barrier
//!   releases a channel) and at the end of every teardown step.
//! - *Region free list.* A region object whose 2 MiB region the guest emptied, with every
//!   run in it unmapped by the RM, goes on a bounded per-VAS free list instead of being
//!   freed, and the next need of the same region and page class takes it back: two RM
//!   calls fewer per churned region.
//! - *Blocks.* Consecutive 2 MiB regions that one plan fills with video memory, each wholly
//!   and with pages of one size, get one virtual object together, up to [`BLOCK_UNITS_MAX`]
//!   regions, and one map per piece that is contiguous in the backing; units the guest
//!   empties together go in one unmap, a block that loses its last leaf in one free. A
//!   64 MiB allocation was 32 objects and 32 maps, its free 32 unmaps (`ShadowVas::fill_blocks`
//!   and `ShadowVas::empty_blocks`).
//! - *Counted.* Every RM call of the shadow is counted by kind with its time ([`RmCalls`]),
//!   per sync line and in the summary.
//!
//! **Sparse ranges (2026-10-13).** A guest entry that is invalid and volatile is sparse: the
//! card reads zero through it and drops a write, without a fault (ptcache.rs
//! `sparse_ranges`; Windows D3D12 reserves VA that way). The shadow mirrors every such
//! range with sparse host objects (hostmem.rs `alloc_sparse_fixed`,
//! `NVOS32_ALLOC_FLAGS_SPARSE`), so the host card does the same, and nothing else is ever
//! sparse on the host:
//! - *Exact ranges.* A range is cut into pieces one object each can hold without the RM
//!   rounding it (`sparse_pieces`): whole 2 MiB units, 64 KiB aligned pieces inside a
//!   unit, 4 KiB pieces. The host's answer is checked against the request.
//! - *Mapped over.* A leaf the guest maps over sparse VA is mapped into the sparse object
//!   that holds it; the RM keeps the rest sparse and returns the leaf's VA to sparse at the
//!   unmap (`gvaspaceUnmap_IMPL`). No other VA changes on the way there or back.
//! - *No longer sparse.* An object goes when a VA in it is neither sparse in the guest nor
//!   under a leaf mapped into it (`ShadowVas::sparse_holds`): freed whole, what is still
//!   sparse made again, the leaves it held mapped again. A leaf that cannot be mapped into
//!   its object (the host, the budget) ends the object the same way, so a VA never reads
//!   zero where the guest has a page or nothing.
//! - *Beside leaves.* A sparse object and a 2 MiB region object cannot share a region. A
//!   region that holds sparse VA, or held some since the VAS was made, has no region
//!   object: each coalesced run of its other leaves gets a virtual object of exactly its
//!   size (`RunObj`; a single leaf a per-leaf object), so a run is still one map call. A
//!   region object that is there when the first sparse range arrives is freed and its
//!   leaves mapped again that way; they are unmapped meanwhile (counted, with the time).
//!   A run object over VA that turns sparse later is replaced the same way.
//! - *Refused.* A piece the host refuses (a VA its own buffers hold) is halved down to
//!   64 KiB and tried again, at most [`SPARSE_REFUSALS_PER_SYNC`] times per sync; what
//!   stays refused is not mirrored and faults, as every sparse range did before. Set-B
//!   ranges and VA the layout cannot mirror are left out the same way.
//!
//! **ZCULL save buffers (zcull.rs, llm/research/zcull-bind-2026-10-13.md, 2026-10-13).** A
//! host GR context may save its ZCULL tables into a guest buffer of this VA space at every
//! context switch. The leases ([`ShadowVas::zcull`]) bind a context only while every byte of
//! the buffer is a mirrored leaf ([`ShadowVas::covered`]), and every path that takes a host
//! mapping away (a leaf's unmap, the whole run of a refused split, a region, sparse or run
//! object freed whole, the teardown) takes the binding back first
//! (`ShadowVas::zcull_before_unmap`): a save into an unmapped VA would be a GR MMU fault of
//! that context on the host. Sparse VA is no leaf: a buffer with a sparse page is not bound,
//! because its save would be dropped and its restore would load zeros.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nvrm_abi::sys;

use crate::compslice::{self, KindUse, Policy, PteBlock};
use crate::fb::{FakeFb, Target};
use crate::guestmem::GuestMemory;
use crate::hostmem::HostMemory;
use crate::owntables;

/// The granularity of the region virtual objects: one PD0 entry (2 MiB).
pub const REGION: u64 = 2 << 20;
/// Refusal lines emitted per sync (the counters are always complete).
const LOG_PER_SYNC: usize = 24;
/// Leaves the cached walk holds per root at most (about 40 bytes each).
const MAX_LEAVES: usize = 4 << 20;
/// Changed units a front remembers for the report of a fault.
const RECENT_UNITS: usize = 8192;
/// Malformed table entries (ptcache.rs) from which a root can count as a wrong one
/// ([`wrong_root`]); P17's PD1 installed as the root had hundreds.
const WRONG_ROOT_MALFORMED: usize = 16;

/// A root that is no root: none of its leaves is mapped. It holds more malformed entries than
/// leaves. A running tree may show some too, for instance a table page the guest has linked and
/// not written yet: those entries are not followed, and the rest of the tree stays. Until
/// 2026-12-24 sixteen of them took the whole tree away from channels that ran (host Xid 31).
fn wrong_root(malformed: usize, leaves: usize) -> bool {
    malformed >= WRONG_ROOT_MALFORMED && malformed > leaves
}
/// Teardown: RM calls per batch, and the pause after each batch.
pub const TEARDOWN_BATCH: usize = 64;
pub const TEARDOWN_PAUSE: Duration = Duration::from_millis(2);

/// The default per-device budget of live RM mappings (`--map-budget`): sized so that a
/// teardown at the budget, in batches, stays in the seconds and never holds the host GPU
/// lock for more than one batch (llm/design/vfio/mapping.md §2).
pub const DEFAULT_MAP_BUDGET: usize = 32768;

/// The budget with `LVFIO_SYSMEM_GPU_CACHE=1`, set while GPU cacheable leaves were never
/// gathered and scattered guest RAM cost one RM mapping per page:
/// 3DMark Time Spy ran past [`DEFAULT_MAP_BUDGET`] while it loaded, and its first draw
/// faulted on a page that was refused. A teardown at this budget takes about 7 s, in the
/// same batches (measured: 26421 mappings in 1.3 s).
pub const CACHED_MAP_BUDGET: usize = 4 * DEFAULT_MAP_BUDGET;

/// The budget on page tables of our own (owntables.rs), where a mapping is a record of the
/// device and one PTE, and every scattered page of guest RAM is one: Steel Nomad had 113324 in
/// one VA space when it ran past [`CACHED_MAP_BUDGET`] and faulted. 4 GiB of single 4 KiB
/// pages, less than 100 MiB of records. No RM call depends on it, so neither does the host's
/// lock; the tables' VRAM and BAR1 window have the host's floors (`table_chunk`).
pub const OWN_MAP_BUDGET: usize = 1 << 20;

/// Empty region objects a shadow VAS keeps for reuse at most (each is a 2 MiB VA reservation
/// with no mapping and no backing, freed with the VAS).
pub const REGION_POOL_MAX: usize = 64;

/// The most regions one block spans (128 MiB): bounds what one host RM call maps, and what is
/// mapped again when a block has to go (`ShadowVas::fill_blocks`).
pub const BLOCK_UNITS_MAX: usize = 64;

/// Refused per-leaf objects in one region and sync after which the rest of the region's
/// leaves are left unmapped in that sync (no split storm: before, a refused region object
/// meant one refused call per leaf, up to 512 per region).
pub const LEAF_OBJECT_FAILURES_PER_REGION: usize = 4;

/// An emptied region with at least this many runs is freed whole (one `RM_FREE`, the RM
/// unmaps its mappings itself) instead of one unmap per run.
pub const BULK_MIN_RUNS: usize = 4;

/// Host PTEs one plan samples at most for the D16b audit (compslice.rs `Policy::check_pte`):
/// the first compressible or downgraded vidmem runs it maps.
pub const AUDIT_PER_APPLY: usize = 4;

/// A VA-contiguous stretch of 4 KiB sysmem leaves is mapped through a gather descriptor
/// when it has at least this many leaves and coalescing would still need this many runs.
pub const GATHER_MIN_LEAVES: usize = 16;
pub const GATHER_MIN_RUNS: usize = 8;

/// Sparse objects a shadow VAS holds at most (a guest cannot make the device hold unbounded
/// host state). Sparse ranges past it are not mirrored and fault.
pub const SPARSE_OBJECTS_MAX: usize = 4096;
/// Sparse objects the host may refuse in one sync and have halved for another try; after
/// that a refused piece is given up as it is.
pub const SPARSE_REFUSALS_PER_SYNC: usize = 16;
/// The end of the VA a shadow VAS holds (`vaSize` in [`ShadowVas::new`]): sparse ranges
/// above it are left out.
pub const SHADOW_VA_END: u64 = 1 << 47;
/// A big page: the alignment of the sparse objects that take 64 KiB leaves.
const BIG_PAGE: u64 = 0x1_0000;
/// `NV_MMU_PTE_KIND_GENERIC_MEMORY`: what a leaf without a kind of its own gets on our own page
/// tables.
const KIND_GENERIC: u8 = 0x06;
/// Regions remembered as having held sparse VA at most (`ShadowVas::sparse_units`).
pub const SPARSE_UNITS_MAX: usize = 4096;

/// `SPLIT_VAS_SERVER_RM_MANAGED_VA_START`/`_SIZE` (g_gpu_vaspace_nvoc.h:90-91): the range a
/// GSP-client RM reserves in every VA space for GSP-RM. The guest's own [4 GiB, 4.5 GiB) is
/// reserved for its GSP, which is this device: the guest kernel and its clients never map
/// there.
pub const SERVER_RM_VA_START: u64 = 0x1_0000_0000;
pub const SERVER_RM_VA_SIZE: u64 = 0x2000_0000;
/// The guest's lowest VA outside 32-bit pointer requests: RM places its buffers and every
/// unrestricted client allocation at 4 GiB or above (`bDmaEnforce32BitPointer`,
/// vaspace.c:111-118, virt_mem_allocator_gm107.c:2768-2773), and [4 GiB, 4.5 GiB) is the
/// server-RM range. The guest's kernel-RM buffers (GPFIFO, USERD, engine contexts) start
/// here: 0x120000000.
pub const GUEST_RM_VA_BASE: u64 = SERVER_RM_VA_START + SERVER_RM_VA_SIZE;
/// The size of the host-only area below [`GUEST_RM_VA_BASE`] in a video shadow VA space.
pub const HOST_AREA_SIZE: u64 = 64 << 20;
/// `NV_VASPACE_ALLOCATION_FLAGS_ALLOW_ZERO_ADDRESS` (nvos.h:3169): the VAS starts at its
/// `vaBase` even when that is 0. Without it the RM starts a VAS with base 0 at
/// `gvaspaceGetReservedVaspaceBase`, 1 MiB (gpu_vaspace.c:1154, g_gpu_vaspace_nvoc.h:789),
/// and refuses every fixed VA below (0x1f). No privilege check (vaspace_api.c:626-629).
pub const VAS_ALLOW_ZERO_ADDRESS: u32 = 1 << 8;
/// The RM's start of a VAS created with base 0 and without [`VAS_ALLOW_ZERO_ADDRESS`].
pub const RM_RESERVED_VA_BASE: u64 = 1 << 20;
/// The fenced range above [`GUEST_RM_VA_BASE`]: Windows' kernel-RM buffers lay there in runs
/// P18-P23 (up to 0x1_21e4_0000); 512 MiB leaves room for many more contexts.
pub const FENCE_SIZE: u64 = 512 << 20;

/// The VA layout of a shadow VA space: where the host RM's own allocations go, and which
/// guest VAs cannot be mirrored there.
///
/// The host RM places its internal buffers (a video engine's context, anything it adds) at
/// the lowest free VA at or above max(4 GiB, the VAS base), outside its server-RM range; the
/// guest's RM does the same in the guest's VA space. With the default layout both start at
/// 0x120000000, so the host's first fit falls on a VA the guest uses next (Xid 31 at
/// 0x1205fe000 in probe-mirror1, the collision at 0x120400000 in probe-merged610). The
/// video layout creates the shadow VAS with its base [`HOST_AREA_SIZE`] below
/// [`GUEST_RM_VA_BASE`]: the host's first fit is then the host area
/// [0x11C000000, 0x120000000), inside the guest's server-RM range, which the guest never
/// maps. The price: guest leaves below the base (32-bit pointer allocations) and inside the
/// host's own server-RM range (the base + 4 GiB, gpu_vaspace.c:410-417) cannot be mirrored;
/// the filter refuses them by name, so no fixed allocation ever collides with the host.
///
/// The default layout starts at 0 (`ALLOW_ZERO_ADDRESS`, run P18, 2026-09-28): Windows maps
/// channel data below 1 MiB (pushbuffers at 0x10000-0x13000, 0xbf000-0xcf000), which the
/// RM's default start of 1 MiB refused, and the first host fetch there took Xid 31
/// `FAULT_PDE`. The host's own first fit does not move: RM buffers stay at 4 GiB or above
/// (virt_mem_allocator_gm107.c:2771-2775), and the server-RM range stays at 4 GiB
/// (gpu_vaspace.c:410-417 takes the lower of 4 GiB and the internal limit).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Layout {
    /// The shadow VAS's `vaBase` (0: from VA 0, [`VAS_ALLOW_ZERO_ADDRESS`]).
    pub va_base: u64,
    /// `[lo, hi)` where the host's own allocations land; empty in the default layout.
    pub host_area: (u64, u64),
    /// The host RM's server-RM range when it is not the guest's (the video layout).
    pub host_server: (u64, u64),
    /// `[lo, hi)` held by host placeholder objects from the VAS's creation ([`Layout::fenced`]):
    /// the host's own buffers land above it; guest leaves inside take their region from it.
    pub fence: Option<(u64, u64)>,
    /// The RM's part of a VA space on page tables of ours (owntables.rs `RM_RANGE`): the host's
    /// own buffers land there, and no guest leaf can. `None`: the RM's tables.
    pub rm_range: Option<(u64, u64)>,
    /// A VA space of the guest's nvidia-uvm with replayable faults (uvmhost.rs): on page tables of
    /// ours, and without the RM's part, so the context buffers are ours to map.
    pub faults: bool,
    /// The owned-GFXP slots' private VA window (gfxpslot.rs `SLOT_VA_BASE`): above every VA a
    /// guest allocator gives out, never mirrored, so no guest leaf can land on a slot VA.
    pub slot_window: Option<(u64, u64)>,
}

impl Layout {
    /// The default layout with the guest RM's kernel range fenced (F2b, runs P20-P23). Both RMs
    /// place their kernel buffers first fit from [`GUEST_RM_VA_BASE`], so without the fence the
    /// host's own set B lands on VAs a Windows process maps later (host 0x51, guest leaf
    /// refused 0x1a, a GR or PBDMA MMU fault there). The fence is allocated before any host
    /// buffer, so the host's first fit lands above it.
    pub fn fenced() -> Self {
        Layout {
            fence: Some((GUEST_RM_VA_BASE, GUEST_RM_VA_BASE + FENCE_SIZE)),
            ..Layout::default()
        }
    }

    /// Whether `[lo, hi)` lies wholly inside the fence.
    pub fn in_fence(&self, lo: u64, hi: u64) -> bool {
        self.fence.is_some_and(|(a, b)| lo >= a && hi <= b)
    }

    /// The layout of a shadow VA space built for a video channel.
    pub fn video() -> Self {
        let base = GUEST_RM_VA_BASE - HOST_AREA_SIZE;
        // gvaspaceReserveSplitVaSpace: vasStart > 4 GiB moves the server-RM range to
        // vasStart + 4 GiB.
        let server = base + SERVER_RM_VA_START;
        Layout {
            va_base: base,
            host_area: (base, GUEST_RM_VA_BASE),
            host_server: (server, server + SERVER_RM_VA_SIZE),
            ..Layout::default()
        }
    }

    /// The layout on page tables of ours, for every kind of channel: the RM has a range of its
    /// own, so nothing of the host's can land on a guest VA and no fence is needed.
    pub fn own_tables() -> Self {
        Layout {
            host_area: (owntables::RM_VA, owntables::RM_VA + owntables::RM_SIZE),
            rm_range: Some(owntables::RM_RANGE),
            ..Layout::default()
        }
    }

    /// [`Layout::own_tables`] with replayable faults.
    pub fn uvm() -> Self {
        Layout { faults: true, ..Layout::own_tables() }
    }

    /// Whether the host's own buffers have an area no guest leaf can touch.
    pub fn has_host_area(&self) -> bool {
        self.host_area.0 < self.host_area.1
    }

    /// The same layout with the owned-GFXP slot VA window `window` held out of the mirror.
    pub fn with_slot_window(self, window: Option<(u64, u64)>) -> Self {
        Layout {
            slot_window: window,
            ..self
        }
    }

    /// Why guest VAs `[lo, hi)` cannot be mirrored in this layout, if they cannot.
    pub fn unmirrorable(&self, lo: u64, hi: u64) -> Option<&'static str> {
        let hit = |(a, b): (u64, u64)| lo < b && hi > a;
        if self.slot_window.is_some_and(hit) {
            return Some("in the owned-GFXP slot VA window");
        }
        if self.rm_range.is_some_and(hit) {
            return Some("in the host RM's part of a VA space on our own page tables");
        }
        if self.va_base == 0 {
            return None;
        }
        if lo < self.va_base {
            Some("below the video shadow VAS base (a 32-bit pointer allocation)")
        } else if hit(self.host_area) {
            Some("in the host-only area (the guest's server-RM range)")
        } else if hit(self.host_server) {
            Some("in the host RM's server-RM range of the video shadow VAS")
        } else {
            None
        }
    }

    /// The `NV_VASPACE_ALLOCATION_PARAMETERS.flags` of this layout: the default layout
    /// starts at VA 0; the video layout's base is its own and needs no flag.
    pub fn alloc_flags(&self) -> u32 {
        if self.va_base == 0 {
            VAS_ALLOW_ZERO_ADDRESS
        } else {
            0
        }
    }

    /// Whether `va` lies in the host-only area.
    pub fn in_host_area(&self, va: u64) -> bool {
        va >= self.host_area.0 && va < self.host_area.1
    }

    /// The VA no sparse object may cover, merged and ascending: the set-B ranges `exclude`
    /// (the host maps its own buffers there), what [`Self::unmirrorable`] names, and
    /// everything from [`SHADOW_VA_END`] up.
    pub fn sparse_blocked(&self, exclude: &[(u64, u64)]) -> Vec<(u64, u64)> {
        let mut v: Vec<(u64, u64)> = exclude.to_vec();
        v.push((SHADOW_VA_END, u64::MAX));
        v.extend(self.slot_window);
        v.extend(self.rm_range);
        if self.va_base != 0 {
            v.extend([(0, self.va_base), self.host_area, self.host_server]);
        }
        v.retain(|(lo, hi)| lo < hi);
        crate::ptcache::merge_ranges(v)
    }
}

/// The host RM calls the shadow makes, behind a trait so the plan logic runs against a fake
/// host in the unit tests. [`HostMemory`] implements it with the RM escapes. The ZCULL
/// binding of a host GR context into this VA space is among them (zcull.rs): the shadow
/// takes it back before it unmaps its range.
pub trait ShadowHost: crate::zcull::Host + owntables::Host {
    /// `NV50_MEMORY_VIRTUAL` fixed at `va` (hostmem.rs `alloc_virtual_fixed`).
    fn alloc_virtual_fixed(
        &mut self,
        vas: u32,
        va: u64,
        size: u64,
        page_bytes: Option<u64>,
        force_align: bool,
    ) -> Result<u32, u32>;
    /// A placeholder of the fence at exactly `[va, va + size)` on 4 KiB boundaries, never mapped
    /// (hostmem.rs `alloc_placeholder`).
    fn alloc_placeholder(&mut self, vas: u32, va: u64, size: u64) -> Result<u32, u32> {
        self.alloc_virtual_fixed(vas, va, size, Some(0x1000), true)
    }
    /// A sparse `NV50_MEMORY_VIRTUAL` at exactly `[va, va + size)` (hostmem.rs
    /// `alloc_sparse_fixed`): its unmapped VA reads zero without a fault.
    fn alloc_sparse_fixed(&mut self, vas: u32, va: u64, size: u64) -> Result<u32, u32>;
    /// `RM_MAP_MEMORY_DMA` (NVOS46) at a fixed VA; `defer` skips the RM's TLB invalidate.
    #[allow(clippy::too_many_arguments)]
    fn map_dma_fixed(
        &self,
        h_dma: u32,
        h_mem: u32,
        offset: u64,
        length: u64,
        va: u64,
        page_size: u32,
        snoop: bool,
        kind: Option<u8>,
        defer: bool,
        cache: bool,
    ) -> u32;
    /// `RM_UNMAP_MEMORY_DMA` (NVOS47); `defer` skips the RM's TLB invalidate.
    fn unmap_dma(&self, h_dma: u32, h_mem: u32, va: u64, length: u64, defer: bool) -> u32;
    /// `RM_FREE`.
    fn free_object(&mut self, handle: u32) -> Result<(), u32>;
    /// `NV0080_CTRL_CMD_DMA_INVALIDATE_TLB` of the VA space.
    fn invalidate_vas(&self, vas: u32) -> u32;
    /// A gather descriptor over the pages `(registered descriptor, offset)`, in this order;
    /// `cached`: for GPU cacheable maps (hostmem.rs `gather`).
    fn gather(&mut self, pages: &[(u32, u64)], cached: bool) -> Result<u32, String>;
    /// Free a gather descriptor.
    fn free_gather(&mut self, handle: u32) -> u32;
    /// Page tables of ours are about to map guest RAM GPU cacheable (hostmem.rs
    /// `before_own_cacheable_map`): evict the L2; its status.
    fn before_own_cacheable_map(&self) -> u32;
    /// `NV0080_CTRL_CMD_DMA_GET_PTE_INFO` of `va` in the VA space `vas` (read-only; the
    /// D16b audit, compslice.rs).
    fn pte_info(&self, vas: u32, va: u64) -> Result<[PteBlock; 5], u32>;
}

impl ShadowHost for HostMemory {
    fn alloc_virtual_fixed(
        &mut self,
        vas: u32,
        va: u64,
        size: u64,
        page_bytes: Option<u64>,
        force_align: bool,
    ) -> Result<u32, u32> {
        HostMemory::alloc_virtual_fixed(self, vas, va, size, page_bytes, force_align)
    }
    fn alloc_placeholder(&mut self, vas: u32, va: u64, size: u64) -> Result<u32, u32> {
        HostMemory::alloc_placeholder(self, vas, va, size)
    }
    fn alloc_sparse_fixed(&mut self, vas: u32, va: u64, size: u64) -> Result<u32, u32> {
        HostMemory::alloc_sparse_fixed(self, vas, va, size)
    }
    fn map_dma_fixed(
        &self,
        h_dma: u32,
        h_mem: u32,
        offset: u64,
        length: u64,
        va: u64,
        page_size: u32,
        snoop: bool,
        kind: Option<u8>,
        defer: bool,
        cache: bool,
    ) -> u32 {
        HostMemory::map_dma_fixed(self, h_dma, h_mem, offset, length, va, page_size, snoop, kind, defer, cache)
    }
    fn unmap_dma(&self, h_dma: u32, h_mem: u32, va: u64, length: u64, defer: bool) -> u32 {
        HostMemory::unmap_dma(self, h_dma, h_mem, va, length, defer)
    }
    fn free_object(&mut self, handle: u32) -> Result<(), u32> {
        HostMemory::free_object(self, handle)
    }
    fn invalidate_vas(&self, vas: u32) -> u32 {
        HostMemory::invalidate_vas(self, vas)
    }
    fn gather(&mut self, pages: &[(u32, u64)], cached: bool) -> Result<u32, String> {
        HostMemory::gather(self, pages, cached)
    }
    fn free_gather(&mut self, handle: u32) -> u32 {
        HostMemory::free_gather(self, handle)
    }
    fn before_own_cacheable_map(&self) -> u32 {
        HostMemory::before_own_cacheable_map(self)
    }
    fn pte_info(&self, vas: u32, va: u64) -> Result<[PteBlock; 5], u32> {
        HostMemory::pte_info(self, vas, va)
    }
}

/// A plan that takes the worker this long gets a line with its host calls.
pub const SLOW_PLAN: Duration = Duration::from_millis(20);

/// The kinds of host RM call the shadow makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    Map,
    Unmap,
    ObjectAlloc,
    ObjectFree,
    Invalidate,
    Gather,
    GatherFree,
}

const KINDS: usize = 7;
const CALL_NAMES: [&str; KINDS] = [
    "map",
    "unmap",
    "object alloc",
    "object free",
    "invalidate",
    "gather alloc",
    "gather free",
];

/// Host RM calls by kind, with the time spent in them, and what the region free list saved.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct RmCalls {
    pub n: [u64; KINDS],
    pub us: [u64; KINDS],
    /// Region objects taken from the free list instead of allocated.
    pub reused: u64,
    /// Region objects put on the free list instead of freed.
    pub pooled: u64,
}

impl RmCalls {
    fn add(&mut self, c: Call, t0: Instant) {
        let dt = t0.elapsed();
        self.n[c as usize] += 1;
        self.us[c as usize] += dt.as_micros() as u64;
        crate::flight::span(CALL_NAMES[c as usize], t0, 0, 0);
        crate::profile::record(
            crate::profile::Key::Shadow(CALL_NAMES[c as usize]),
            dt,
            0,
            None,
            "",
        );
    }

    pub fn count(&self, c: Call) -> u64 {
        self.n[c as usize]
    }

    pub fn total(&self) -> u64 {
        self.n.iter().sum()
    }

    pub fn since(&self, before: &RmCalls) -> RmCalls {
        let mut d = RmCalls::default();
        for i in 0..KINDS {
            d.n[i] = self.n[i] - before.n[i];
            d.us[i] = self.us[i] - before.us[i];
        }
        d.reused = self.reused - before.reused;
        d.pooled = self.pooled - before.pooled;
        d
    }

    /// `RM calls N: map N (U us), unmap N (U us), ...; regions reused R, pooled P`.
    pub fn line(&self) -> String {
        let parts: Vec<String> = (0..KINDS)
            .map(|i| format!("{} {} ({} us)", CALL_NAMES[i], self.n[i], self.us[i]))
            .collect();
        format!(
            "RM calls {}: {}; regions reused {}, pooled {}",
            self.total(),
            parts.join(", "),
            self.reused,
            self.pooled
        )
    }
}

/// `nvos46_flags::PAGE_SIZE_*` for a guest page size.
fn page_size_flag(size: u64) -> u32 {
    use nvrm_abi::nvgpu::nvos46_flags as f;
    match size {
        0x1000 => f::PAGE_SIZE_4KB,
        0x1_0000 => f::PAGE_SIZE_BIG,
        _ => f::PAGE_SIZE_HUGE,
    }
}

/// A leaf resolved against the reservation and the registered sysmem descriptors.
#[derive(Debug, PartialEq, Eq)]
enum Resolved {
    Vidmem { offset: u64 },
    Sysmem { h_mem: u32, offset: u64 },
    Refused(&'static str),
}

/// The D16/D17 filter: the **whole** leaf `[pa, pa + size)` must lie in the reservation
/// `[base, end)` (vidmem) or in one registered descriptor `(handle, iova, size)`
/// (sysmem). With a compression policy (`comp`, D16b) the kind must also be on the Turing
/// allowlist (0x00-0x06, 0x08-0x0E). Which kind the leaf is then mapped with is
/// [`map_kind`]'s answer: never a compressible one without a policy (D16).
fn resolve_leaf(
    t: &Target,
    size: u64,
    kind: u8,
    base: u64,
    end: u64,
    descs: &[(u32, u64, u64)],
    comp: Option<&Policy>,
) -> Resolved {
    match comp {
        Some(_) if !compslice::allowlisted(kind) => {
            return Resolved::Refused("kind outside the Turing allowlist 0x00-0x06, 0x08-0x0E (D16b)");
        }
        _ => {}
    }
    match t {
        Target::Fb(pa) => {
            if *pa >= base && pa.saturating_add(size) <= end {
                Resolved::Vidmem { offset: pa - base }
            } else {
                Resolved::Refused("vidmem outside the reservation")
            }
        }
        Target::Sys(iova) => {
            for (h, ib, isz) in descs {
                if *iova >= *ib && iova.saturating_add(size) <= *ib + *isz {
                    return Resolved::Sysmem {
                        h_mem: *h,
                        offset: iova - ib,
                    };
                }
            }
            Resolved::Refused("sysmem outside the registered guest-RAM ranges")
        }
        _ => Resolved::Refused("no physical target"),
    }
}

/// The target a guest leaf resolves by: a sysmem leaf at the guest's DMA address becomes
/// the registered host IOVA of the same guest pages. A failed translation is refused;
/// its numeric address may equal another page's host IOVA. The leaf's identity for
/// the diff stays the guest's address.
fn host_target(sys_mem: &GuestMemory, t: &Target, size: u64) -> Option<Target> {
    match t {
        Target::Sys(iova) => sys_mem
            .host_iova(*iova, size)
            .map(Target::Sys),
        _ => Some(*t),
    }
}

/// What a guest leaf points at: the identity the mirror diffs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Leaf {
    pub target: Target,
    pub size: u64,
    pub kind: u8,
    /// Mapped GPU cacheable on the host: guest RAM whose guest PTE is not volatile, with
    /// `LVFIO_SYSMEM_GPU_CACHE=1` ([`ShadowFront::sys_cache`]). Otherwise the mapping
    /// keeps the host allocation's attribute, which is volatile for guest RAM.
    pub cached: bool,
    /// The access the guest takes away (ptcache.rs `PROT_*`), on a VA space with replayable
    /// faults ([`Layout::faults`]): the guest's nvidia-uvm waits for the fault. 0 elsewhere.
    pub prot: u8,
}

pub fn kind_override(kind: u8) -> Option<u8> {
    (0x00..=0x06).contains(&kind).then_some(kind)
}

/// The kind override a leaf that passed [`resolve_leaf`] is mapped with, and why a
/// compressible kind was downgraded. Without a compression policy it is
/// [`kind_override`], and for a compressible kind its uncompressed twin (D16): the guest is
/// told that there is no compression, but the Windows driver still picks such kinds for
/// render targets. They were refused until 2026-12-22, so the first draw of 3DMark Time
/// Spy into one ended in a host Xid 31. With a policy it is [`Policy::kind_use`]: every mapping
/// then carries an explicit kind, so none takes the compressed reservation's own kind
/// 0x09. The message kind stays what it is, or a shader's message would be a write to memory.
/// `vid_off` is the leaf's reservation offset when it resolved to vidmem.
fn map_kind(
    kind: u8,
    size: u64,
    vid_off: Option<u64>,
    comp: Option<&Policy>,
) -> Result<(Option<u8>, Option<&'static str>), &'static str> {
    if compslice::message(kind) {
        return match vid_off {
            Some(_) => Ok((Some(kind), None)),
            None => Err("the scheduler's message kind on guest RAM"),
        };
    }
    match comp.map(|p| p.kind_use(kind, size, vid_off)) {
        None if compslice::compressible(kind) => {
            Ok((compslice::uncompressed(kind), Some("no compression for this VM (D16)")))
        }
        None => Ok((kind_override(kind), None)),
        Some(KindUse::Map(k)) => Ok((Some(k), None)),
        Some(KindUse::Downgrade(k, why)) => Ok((Some(k), Some(why))),
        Some(KindUse::Refuse(why)) => Err(why),
    }
}

/// The page class of a region object: 2 MiB pages, or 4 KiB/64 KiB pages under the
/// default page-size attribute. A PD0 entry is either a 2 MiB PTE or a dual PDE, so a
/// region never needs both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Huge,
    Small,
}

fn class_of(size: u64) -> Class {
    if size >= REGION {
        Class::Huge
    } else {
        Class::Small
    }
}

#[derive(Clone, Copy, Debug)]
struct Region {
    /// The region's virtual object; `None`: per-leaf objects (the region object was
    /// refused, or the region touches an excluded set-B range).
    handle: Option<u32>,
    class: Class,
}

/// One live RM mapping `[va, va + size)`: one or more leaves mapped by one call.
#[derive(Clone, Copy, Debug)]
struct Run {
    size: u64,
    h_dma: u32,
    h_mem: u32,
    /// A per-leaf virtual object, freed with the mapping.
    own_object: bool,
    /// The offset in `h_mem` its first byte maps, and the snoop setting: with them a leaf
    /// the host unmapped behind a freed object is mapped again as it was
    /// ([`ShadowVas::stored`]).
    off: u64,
    snoop: bool,
    /// Mapped GPU cacheable: its pages have their home in `h_mem` (cachehome.rs).
    cached: bool,
}

/// A sparse host object `[start, end)`, keyed by its start ([`ShadowVas::sparse`]).
#[derive(Clone, Copy, Debug)]
struct SparseObj {
    end: u64,
    handle: u32,
}

/// A plain virtual object over exactly one coalesced run of leaves `[start, end)`, keyed by
/// its start ([`ShadowVas::run_objs`]): what a region that holds sparse VA has instead of a
/// region object. `runs` counts the RM mappings in it (a partial unmap splits the run; the
/// object goes with its last piece). One that spans several whole regions is a block
/// ([`ShadowVas::fill_blocks`]): its regions have no region object, and it may hold more
/// than one run.
#[derive(Clone, Copy, Debug)]
struct RunObj {
    end: u64,
    handle: u32,
    runs: usize,
}

impl RunObj {
    fn is_block(&self, start: u64) -> bool {
        self.end - start > REGION
    }
}

/// One unit for [`ShadowVas::apply`] to work on: a plan's unit with everything it should
/// hold (`full`), or leaves to map again after the object they were in went (the rest of
/// the unit stays as it is).
struct Work<'a> {
    unit: u64,
    want: std::borrow::Cow<'a, [ToMap]>,
    full: bool,
}

/// Whether `units` (ascending) holds `unit`.
fn holds_unit(units: &[(u64, Vec<ToMap>)], unit: u64) -> bool {
    units.binary_search_by_key(&unit, |u| u.0).is_ok()
}

/// Put `m` into `want` (ascending by VA) unless it has a leaf there.
fn also_want(want: &mut std::borrow::Cow<[ToMap]>, m: ToMap) {
    if let Err(i) = want.binary_search_by_key(&m.va, |w| w.va) {
        want.to_mut().insert(i, m);
    }
}

/// What one sync did about sparse ranges, for its note.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
struct SparseSync {
    made: u64,
    freed: u64,
    refused: u64,
    /// Region objects replaced by per-leaf objects, the leaves mapped again and the time
    /// they were unmapped for at most.
    converted: u64,
    converted_leaves: u64,
    converted_us: u64,
    /// Objects freed although part of them is still sparse or mapped, and the leaves mapped
    /// again after them.
    cut: u64,
    cut_leaves: u64,
    /// Leaves mapped into sparse objects.
    inside: u64,
    /// Pieces left for the next sync: something of the shadow's own still holds VA there.
    blocked: u64,
}

/// Sparse work since the VAS was created, for the summary.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct SparseStats {
    pub made: u64,
    pub freed: u64,
    pub refused: u64,
    pub converted: u64,
    pub converted_leaves: u64,
    pub converted_max_us: u64,
    pub cut: u64,
    pub cut_leaves: u64,
    pub inside: u64,
    /// Run objects made (`RunObj`).
    pub run_objects: u64,
}

#[derive(Clone, Copy, Debug)]
struct MappedLeaf {
    leaf: Leaf,
    /// The VA of the run holding it.
    run: u64,
    /// The kind override it was mapped with ([`map_kind`]).
    map_kind: Option<u8>,
}

/// A leaf to map: VA, leaf, backing handle, offset in it, snoop (sysmem), the kind override
/// the filter chose ([`map_kind`]; part of the diff, so a policy change maps the leaf
/// again), and whether it is mapped GPU cacheable ([`Leaf::cached`], unless its pages' home
/// does not allow it: cachehome.rs `place`).
#[derive(Clone, Copy, Debug)]
struct ToMap {
    va: u64,
    leaf: Leaf,
    h_mem: u32,
    off: u64,
    snoop: bool,
    map_kind: Option<u8>,
    cached: bool,
}

/// Group sorted leaves into runs one RM call can map: contiguous VA, same page size and
/// kind, same backing handle and snoop, adjacent offsets, and inside one region (a run
/// never crosses its 2 MiB virtual object). Returns index ranges into `items`.
fn coalesce(items: &[ToMap]) -> Vec<std::ops::Range<usize>> {
    coalesce_in(items, REGION)
}

/// [`coalesce`] for a virtual object of another size: a run never crosses a multiple of
/// `bound` (a power of two).
fn coalesce_in(items: &[ToMap], bound: u64) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < items.len() {
        let mut j = i + 1;
        while j < items.len() {
            let (p, n) = (&items[j - 1], &items[j]);
            let ok = n.va == p.va + p.leaf.size
                && n.leaf.size == p.leaf.size
                && n.leaf.kind == p.leaf.kind
                && n.leaf.prot == p.leaf.prot
                && n.cached == p.cached
                && n.map_kind == p.map_kind
                && n.h_mem == p.h_mem
                && n.snoop == p.snoop
                && n.off == p.off + p.leaf.size
                && n.va & !(bound - 1) == items[i].va & !(bound - 1);
            if !ok {
                break;
            }
            j += 1;
        }
        out.push(i..j);
        i = j;
    }
    out
}

/// `ranges` less `cut`: both ascending and merged, and so is the answer.
fn subtract(ranges: &[(u64, u64)], cut: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut i = 0;
    for &(lo, hi) in ranges {
        let mut at = lo;
        while i < cut.len() && cut[i].1 <= at {
            i += 1;
        }
        let mut j = i;
        while j < cut.len() && cut[j].0 < hi {
            if cut[j].0 > at {
                out.push((at, cut[j].0));
            }
            at = at.max(cut[j].1);
            j += 1;
        }
        if at < hi {
            out.push((at, hi));
        }
    }
    out
}

/// Whether `[lo, hi)` overlaps one of `ranges` (ascending and merged).
fn overlaps(ranges: &[(u64, u64)], lo: u64, hi: u64) -> bool {
    let i = ranges.partition_point(|(_, e)| *e <= lo);
    ranges.get(i).is_some_and(|(s, _)| *s < hi)
}

/// The bytes `ranges` cover.
fn bytes_of(ranges: &[(u64, u64)]) -> u64 {
    ranges.iter().map(|(lo, hi)| hi - lo).sum()
}

/// The pieces of the sparse range `[lo, hi)` (4 KiB aligned) that one sparse host object
/// each holds exactly (hostmem.rs `alloc_sparse_fixed`): the whole 2 MiB units in one
/// piece, and what is left in the unit before and after them as a 64 KiB aligned middle
/// between 4 KiB ends. A piece under 2 MiB never crosses a unit, so it shares its region
/// only with that region's leaves.
fn sparse_pieces(lo: u64, hi: u64) -> Vec<(u64, u64)> {
    fn part(a: u64, b: u64, out: &mut Vec<(u64, u64)>) {
        let (m0, m1) = ((a + BIG_PAGE - 1) & !(BIG_PAGE - 1), b & !(BIG_PAGE - 1));
        if m0 >= m1 {
            return out.push((a, b));
        }
        if a < m0 {
            out.push((a, m0));
        }
        out.push((m0, m1));
        if m1 < b {
            out.push((m1, b));
        }
    }
    let mut out = Vec::new();
    let (u0, u1) = ((lo + REGION - 1) & !(REGION - 1), hi & !(REGION - 1));
    if u0 > u1 || (u0 == u1 && (lo == u0 || hi == u1)) {
        // Inside one unit.
        part(lo, hi, &mut out);
        return out;
    }
    if lo < u0 {
        part(lo, u0, &mut out);
    }
    if u0 < u1 {
        out.push((u0, u1));
    }
    if u1 < hi {
        part(u1, hi, &mut out);
    }
    out
}

/// Where a sparse piece the host refused is halved for another try: between whole 2 MiB
/// units, then between 64 KiB pages; `None` for one 64 KiB page and for a 4 KiB piece.
fn split_sparse(a: u64, b: u64) -> Option<u64> {
    [REGION, BIG_PAGE]
        .into_iter()
        .filter(|g| a % g == 0 && b % g == 0)
        .find_map(|g| ((b - a) / g >= 2).then(|| a + (b - a) / g / 2 * g))
}

/// Counters for the sync lines and the exit summary.
#[derive(Default, Debug, Clone)]
pub struct ShadowStats {
    pub syncs: u64,
    /// Resync requests answered without a walk (no page-table write since the last).
    pub skipped: u64,
    /// Syncs that walked the whole tree (the first sync).
    pub full_walks: u64,
    /// Syncs that re-read tables in guest sysmem (unwatchable), and the nodes re-read.
    pub sys_syncs: u64,
    pub sys_nodes: u64,
    /// Table blocks read over all syncs, and 2 MiB units diffed.
    pub table_reads: u64,
    pub units_diffed: u64,
    /// RM map calls (each one run) and the leaves they mapped.
    pub maps: u64,
    pub leaves_mapped: u64,
    pub unmaps: u64,
    pub partial_unmaps: u64,
    pub unmap_failed: u64,
    /// Leaves whose map (or per-leaf object) the host refused, counted once per leaf.
    pub map_failed: u64,
    /// Leaves refused because the device's mapping budget was reached.
    pub over_budget: u64,
    /// Leaves left unmapped because the host was exhausted (a NO_MEMORY answer or the
    /// host VRAM floor, hostfloor.rs) earlier in the same sync: no call was made for them.
    pub exhausted: u64,
    /// Syncs that stopped mapping on an exhausted host.
    pub exhausted_syncs: u64,
    /// Leaves the D16/D17 filter refused, counted once per leaf.
    pub refused: u64,
    pub region_objects: u64,
    pub regions_freed: u64,
    pub regions_refused: u64,
    pub leaf_objects: u64,
    /// Blocks made (`ShadowVas::fill_blocks`), the regions they span, blocks freed whole when the
    /// guest emptied them, and blocks taken apart (their other leaves mapped again).
    pub blocks: u64,
    pub block_units: u64,
    pub blocks_emptied: u64,
    pub blocks_broken: u64,
    /// Region objects freed whole with their mappings, and the runs they held.
    pub bulk_frees: u64,
    pub bulk_runs: u64,
    /// Gather descriptors made, the leaves they carry, and the ones the host refused.
    pub gathers: u64,
    pub gathered_leaves: u64,
    pub gathers_refused: u64,
    /// `DMA_INVALIDATE_TLB` calls the RM refused (each turns the deferral off).
    pub invalidate_failed: u64,
    pub max_sync_us: u128,
    pub total_sync_us: u128,
    /// Every physical address ever mapped (isolation evidence, P20 item 3a): the vidmem
    /// PA extent `[lo, hi)` of all maps, and the maps per registered sysmem chunk (its
    /// IOVA base). Everything here passed the filter, so it lies in this device's own
    /// reservation and registered guest RAM by construction; the log lets a checker
    /// compare it with the other VM's ranges.
    pub vid_extent: Option<(u64, u64)>,
    pub sys_chunks: BTreeMap<u64, u64>,
    /// RM map calls made GPU cacheable ([`Leaf::cached`]) and their bytes.
    pub cached_maps: u64,
    pub cached_bytes: u64,
}

impl ShadowStats {
    fn note_mapped(&mut self, t: &Target, size: u64, h_mem: u32, descs: &[(u32, u64, u64)]) {
        match t {
            Target::Fb(pa) => {
                let (lo, hi) = self.vid_extent.unwrap_or((*pa, *pa + size));
                self.vid_extent = Some((lo.min(*pa), hi.max(*pa + size)));
            }
            Target::Sys(iova) => {
                // An alias leaf (host_target) is counted under the descriptor it maps from.
                if let Some((_, base, _)) = descs
                    .iter()
                    .find(|(_, b, sz)| *iova >= *b && *iova < *b + *sz)
                    .or_else(|| descs.iter().find(|(h, _, _)| *h == h_mem))
                {
                    *self.sys_chunks.entry(*base).or_insert(0) += 1;
                }
            }
            _ => {}
        }
    }

    /// `mapped PAs: vidmem [lo, hi); sysmem chunks base:n ...` (every map so far).
    pub fn extents(&self) -> String {
        format!(
            "mapped PAs so far: vidmem {}; sysmem chunks {}{}",
            self.vid_extent
                .map(|(lo, hi)| format!("[{lo:#x}, {hi:#x})"))
                .unwrap_or_else(|| "none".into()),
            if self.sys_chunks.is_empty() {
                "none".into()
            } else {
                self.sys_chunks
                    .iter()
                    .map(|(b, n)| format!("{b:#x}:{n}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            },
            if self.cached_maps > 0 {
                format!("; {} GPU cacheable sysmem map(s) of {:#x} bytes", self.cached_maps, self.cached_bytes)
            } else {
                String::new()
            }
        )
    }
}

/// The device-wide budget of live RM mappings, shared by its shadow VA spaces.
#[derive(Clone, Debug)]
pub struct MapBudget {
    pub live: Arc<AtomicUsize>,
    /// The most live mappings the device had at once.
    pub peak: Arc<AtomicUsize>,
    pub limit: usize,
    /// The live mappings on page tables of our own and the most there were: a count of their
    /// own, so that they leave the RM's budget to the VA spaces that need it.
    own: (Arc<AtomicUsize>, Arc<AtomicUsize>),
    /// Where the device's GPU cacheable guest pages are mapped from.
    homes: crate::cachehome::CacheHomes,
}

impl MapBudget {
    pub fn new(limit: usize) -> Self {
        MapBudget {
            live: Arc::new(AtomicUsize::new(0)),
            peak: Arc::new(AtomicUsize::new(0)),
            limit,
            own: Default::default(),
            homes: Default::default(),
        }
    }

    /// The device's budget: [`DEFAULT_MAP_BUDGET`] live mappings, [`CACHED_MAP_BUDGET`]
    /// where guest RAM is mapped GPU cacheable.
    pub fn device(sys_cache: bool) -> Self {
        MapBudget::new(if sys_cache { CACHED_MAP_BUDGET } else { DEFAULT_MAP_BUDGET })
    }

    /// The same device's budget for a VA space on page tables of our own.
    pub fn on_own_tables(&self) -> Self {
        let (live, peak) = self.own.clone();
        MapBudget { live, peak, limit: OWN_MAP_BUDGET, ..self.clone() }
    }

    /// For the exit log.
    pub fn line(&self) -> String {
        let mut line = format!(
            "RM mappings: {} live now, at most {} at once, budget {}",
            self.live(),
            self.peak.load(Ordering::Relaxed),
            self.limit
        );
        let own_peak = self.own.1.load(Ordering::Relaxed);
        if own_peak > 0 {
            line += &format!(
                "; on our own tables: {} live now, at most {own_peak} at once, budget {OWN_MAP_BUDGET}",
                self.own.0.load(Ordering::Relaxed)
            );
        }
        line
    }

    /// The same for the GPU cacheable pages (cachehome.rs).
    pub fn homes_line(&self) -> String {
        self.homes.lock().line()
    }

    pub fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    fn add(&self, n: isize) {
        if n >= 0 {
            let live = self.live.fetch_add(n as usize, Ordering::Relaxed) + n as usize;
            self.peak.fetch_max(live, Ordering::Relaxed);
        } else {
            self.live.fetch_sub((-n) as usize, Ordering::Relaxed);
        }
    }
}

/// The part of a sync that reads the guest (the server thread, which owns the FB
/// store): which 2 MiB units changed and what each should hold after the filter.
#[derive(Debug, Default, Clone)]
pub struct Plan {
    pub root: u64,
    /// Per unit: every leaf that passed the filter, with its backing, ascending by VA.
    units: Vec<(u64, Vec<ToMap>)>,
    /// The guest's sparse ranges for the shadow to mirror (merged, ascending; less set B
    /// and what the layout cannot hold), when they changed since the last plan of this
    /// root; `None`: as they were.
    pub sparse: Option<Vec<(u64, u64)>>,
    pub exclude: Vec<(u64, u64)>,
    /// Refusal lines of this walk (each leaf once).
    pub notes: Vec<String>,
    pub full: bool,
    pub reads: usize,
    /// Nodes whose table lives in guest sysmem, re-read by this walk (ptcache.rs).
    pub sys_nodes: usize,
    pub truncated: bool,
    pub walked: usize,
    pub want: usize,
    pub excluded: usize,
    pub refused_now: usize,
    pub refused_total: u64,
    /// Compressible leaves of this plan mapped with their uncompressed twin (D16b).
    pub downgraded: usize,
    pub walk_us: u128,
    /// Set by the worker: how long the plan waited in its queue.
    pub queued_us: u128,
    /// FB ranges the walk update of this plan took out of the walk (ptcache.rs
    /// `Update::removed`): the host shadow maps them until the plan is applied. The worker's
    /// submit keeps them for the BAR1 pool (mirror.rs `Mirror::shadow_in_flight`).
    pub ghosts: Vec<(u64, u64)>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        !self.maps() && self.notes.is_empty()
    }

    /// Whether applying it to page tables of our own takes some microseconds only.
    pub fn is_small(&self) -> bool {
        self.sparse.is_none() && self.units.len() <= 64 && self.leaves() <= 1024
    }

    /// The leaves it carries.
    pub fn leaves(&self) -> usize {
        self.units.iter().map(|(_, w)| w.len()).sum()
    }

    /// Whether it changes mappings, not only notes.
    pub fn maps(&self) -> bool {
        !self.units.is_empty() || self.sparse.is_some()
    }
}

/// The card does not write its L2 through ([`refuse_sys_cache`]).
static SYS_CACHE_REFUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `LVFIO_SYSMEM_GPU_CACHE=1` (settings.rs; off by default), on a card whose L2 writes through.
pub fn sys_cache_enabled() -> bool {
    std::env::var("LVFIO_SYSMEM_GPU_CACHE").as_deref() == Ok("1") && !SYS_CACHE_REFUSED.load(std::sync::atomic::Ordering::Relaxed)
}

/// No guest RAM is mapped GPU cacheable in this process. A write-back L2 keeps lines that are
/// not in memory yet: after a device that died they could reach pages that belong to somebody
/// else by then (llm/research/l2-cache-sysmem-2026-10-13.md).
pub fn refuse_sys_cache() {
    SYS_CACHE_REFUSED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Device-wide, since the start: the RM map calls asked GPU cacheable that the host accepted,
/// the leaves they mapped and their bytes ([`Leaf::cached`]; for the device log).
static CACHEABLE_MAPS: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// `CACHEABLE_MAPS`: `(calls, leaves, bytes)`.
pub fn cacheable_maps() -> (u64, u64, u64) {
    let n = |i: usize| CACHEABLE_MAPS[i].load(std::sync::atomic::Ordering::Relaxed);
    (n(0), n(1), n(2))
}

/// Diagnostic: where a walk's system-memory leaves lie, cached and volatile (ptcache.rs
/// `census_sys_span`); empty without one.
fn sys_spans(c: &crate::ptcache::WalkCache) -> String {
    [(false, "cached"), (true, "volatile")]
        .iter()
        .filter_map(|(vol, name)| {
            let (n, first, last) = c.census_sys_span(*vol)?;
            Some(format!(
                "; sys {name} in {n} unit(s) of VA [{first:#x}, {:#x})",
                last + crate::ptcache::UNIT
            ))
        })
        .collect()
}

/// The server-thread side of a shadow VA space: the walk, the filter and the refusal log.
pub struct ShadowFront {
    pub root: u64,
    exclude: Vec<(u64, u64)>,
    refused: BTreeMap<u64, Leaf>,
    refused_total: u64,
    /// Units whose last plan wanted a leaf (for a sweep when the exclusions change).
    live_units: BTreeSet<u64>,
    /// The VA layout of the shadow VAS ([`Layout`]): guest leaves it cannot mirror are refused.
    pub layout: Layout,
    pub skipped: u64,
    /// Malformed entries of the root's tree at the last plan.
    malformed: usize,
    /// The verdict of [`wrong_root`] at the last plan.
    wrong_root: bool,
    /// Whether the walk was cut at one of its caps at the last plan.
    truncated: bool,
    /// The census of the tree's sparse entries when last noted, and (diagnostic, the D3D12
    /// fault at VA 0) the raw entries along VA 0 at the last plan (ptcache.rs `Sparse`,
    /// `describe_va`).
    sparse_noted: crate::ptcache::Sparse,
    va0: Option<[u64; 7]>,
    /// The walk's sparse stamp at the last plan, the ranges the last plan that named them
    /// gave the shadow, and the bytes of the guest's ranges left out of them.
    sparse_gen: u64,
    sparse_sent: Vec<(u64, u64)>,
    sparse_left_out: u64,
    /// Diagnostic (the L2 cache lead): the leaf census when last noted, and the census with
    /// the most leaf bytes any plan saw (ptcache.rs `Census`).
    census_noted: crate::ptcache::Census,
    census_peak: crate::ptcache::Census,
    /// Where the peak's system-memory leaves lay ([`sys_spans`]).
    census_peak_span: String,
    /// When the spans were last looked up.
    census_at: Option<Instant>,
    /// `LVFIO_SYSMEM_GPU_CACHE=1`: a guest-RAM leaf whose guest PTE is not volatile is
    /// mapped GPU cacheable ([`Leaf::cached`]); the guest's cache maintenance then has to
    /// reach the host (mirror.rs `forward_guest_l2`).
    pub sys_cache: bool,
    /// The compression policy (D16b, compslice.rs); `None` keeps D16.
    pub comp: Option<Arc<Policy>>,
    /// The policy generation the last plan used: a change re-plans every unit.
    comp_gen: u64,
    /// Compressible leaves mapped downgraded, each noted once.
    downgraded: BTreeMap<u64, Leaf>,
    /// The last [`RECENT_UNITS`] units the plans changed: when, and how many leaves each was
    /// planned with ([`Self::unit_history`]).
    recent: std::collections::VecDeque<(u64, Instant, usize)>,
}

impl ShadowFront {
    /// Whether the guest's leaf at `va` was refused at the last plan (`resolve_leaf`).
    pub fn refuses(&self, va: u64) -> bool {
        self.refused.contains_key(&va)
    }

    /// The last changes of `va`'s 2 MiB unit, newest first, for the report of a fault: how
    /// long ago each was planned and with how many leaves.
    pub fn unit_history(&self, va: u64) -> String {
        let unit = va & !(REGION - 1);
        let mut hits = self.recent.iter().rev().filter(|(u, _, _)| *u == unit).peekable();
        if hits.peek().is_none() {
            return format!("unit not among the last {} changed", self.recent.len());
        }
        let hits: Vec<String> =
            hits.take(6).map(|(_, t, n)| format!("{n} leaves {} us ago", t.elapsed().as_micros())).collect();
        format!("unit planned with {}", hits.join(", before that "))
    }

    pub fn new(root: u64) -> Self {
        ShadowFront {
            root,
            exclude: vec![(u64::MAX, u64::MAX)],
            refused: BTreeMap::new(),
            refused_total: 0,
            live_units: BTreeSet::new(),
            layout: Layout::default(),
            skipped: 0,
            malformed: 0,
            wrong_root: false,
            truncated: false,
            sparse_noted: crate::ptcache::Sparse::default(),
            va0: None,
            sparse_gen: 0,
            sparse_sent: Vec::new(),
            sparse_left_out: 0,
            census_noted: crate::ptcache::Census::default(),
            census_peak: crate::ptcache::Census::default(),
            census_peak_span: String::new(),
            census_at: None,
            sys_cache: sys_cache_enabled(),
            comp: None,
            comp_gen: 0,
            downgraded: BTreeMap::new(),
            recent: Default::default(),
        }
    }

    /// Whether the next sync has work: the guest wrote a table page of this root, or the
    /// exclusions changed, or the compression policy changed.
    pub fn needs_sync(&self, fb: &FakeFb, exclude: &[(u64, u64)]) -> bool {
        exclude != self.exclude.as_slice()
            || fb.tables_dirty(Target::Fb(self.root))
            || fb.pool_rediff_pending(self.root)
            || self.comp_stale()
    }

    /// The compression policy changed since the last plan (an audit violation stopped
    /// compressible maps, compslice.rs `Policy::violation`).
    fn comp_stale(&self) -> bool {
        self.comp
            .as_ref()
            .is_some_and(|p| p.generation() != self.comp_gen)
    }

    /// Diagnostic: the root's leaf census now (the last noted one without `fb`), the census
    /// at its most leaf bytes, and the guest's L2 cache maintenance so far; for the teardown.
    pub fn census_line(&self, fb: Option<&FakeFb>) -> String {
        let now = fb
            .and_then(|fb| fb.with_walk(Target::Fb(self.root), |c| c.census()))
            .unwrap_or(self.census_noted);
        format!(
            "shadow: root {:#x}: census at teardown: {}; at its peak: {}{}; {} [diagnostic]",
            self.root,
            now.describe(),
            self.census_peak.describe(),
            self.census_peak_span,
            crate::channel::l2_maintenance_line(),
        )
    }

    /// Walk what changed (ptcache.rs) and filter it (D16/D17): the plan for [`ShadowVas::apply`].
    /// `None` when nothing needs doing (no table written since the last plan).
    #[allow(clippy::too_many_arguments)]
    pub fn plan(
        &mut self,
        fb: &FakeFb,
        sys_mem: &GuestMemory,
        base: u64,
        end: u64,
        reservation: u32,
        exclude: &[(u64, u64)],
        descs: &[(u32, u64, u64)],
    ) -> Option<Plan> {
        let t0 = Instant::now();
        if !self.needs_sync(fb, exclude) {
            self.skipped += 1;
            return None;
        }
        let exclude_changed = exclude != self.exclude.as_slice();
        self.exclude = exclude.to_vec();
        let comp = self.comp.clone();
        let comp_changed = self.comp_stale();
        if let Some(p) = &comp {
            self.comp_gen = p.generation();
        }
        let root = Target::Fb(self.root);
        let upd = fb.walk_update(Some(sys_mem), root, MAX_LEAVES);
        let mut units: BTreeSet<u64> = upd.changed.iter().copied().collect();
        // P21 design H: a page this root maps moved into or out of the BAR1 pool.
        let pool_moved = fb.take_pool_rediff(self.root);
        // A wrong root (ptcache.rs, malformed entries): none of its leaves is mapped, and a
        // change of that verdict re-plans every unit.
        let (malformed, leaves) = fb.with_walk(root, |c| (c.malformed(), c.leaf_count())).unwrap_or((0, 0));
        let wrong_root = wrong_root(malformed, leaves);
        let verdict_changed = wrong_root != self.wrong_root;
        self.wrong_root = wrong_root;
        if verdict_changed {
            crate::guest_log!("shadow: root {:#x}: {}: {malformed} malformed table entries, {leaves} leaves", self.root,
                if wrong_root { "looks wrong, none of its leaves is mapped" } else { "is a root again" });
        }
        let malformed_note = (malformed != self.malformed || verdict_changed).then(|| match malformed {
            0 => format!("shadow: root {:#x}: no malformed table entries left [P17]", self.root),
            n => format!(
                "shadow: root {:#x}: {n} malformed table entries, neither followed nor mapped{} [P17]",
                self.root,
                if wrong_root { "; the root looks wrong (a lower-level table?), none of its leaves is mapped" } else { "" }
            ),
        });
        self.malformed = malformed;
        let truncated = fb.with_walk(root, |c| c.truncated) == Some(true);
        let truncated_note = (truncated != self.truncated).then(|| match truncated {
            true => format!(
                "shadow: root {:#x}: the page tables pass a cap of the walk (ptcache.rs); the rest is not mirrored, and the GPU faults there",
                self.root
            ),
            false => format!("shadow: root {:#x}: the page tables fit the walk's caps again", self.root),
        });
        self.truncated = truncated;
        if let Some(line) = truncated_note.as_ref().filter(|_| truncated) {
            // The first one also in the device log; the trace has them all.
            static LOGGED: std::sync::Once = std::sync::Once::new();
            LOGGED.call_once(|| eprintln!("vfio-user-nvgpu: {line}"));
        }
        // Sparse entries read as zero on the card: their ranges go to the shadow when the
        // walk's stamp, set B or the verdict on the root changed (a wrong root mirrors none).
        let (sparse, va0, sparse_gen) = fb
            .with_walk(root, |c| (c.sparse(), c.va_words(0), c.sparse_generation()))
            .unwrap_or_default();
        let mut sparse_plan = None;
        if sparse_gen != self.sparse_gen || exclude_changed || verdict_changed {
            self.sparse_gen = sparse_gen;
            let all = match wrong_root {
                true => Vec::new(),
                false => fb.with_walk(root, |c| c.sparse_ranges()).unwrap_or_default(),
            };
            let want = subtract(&all, &self.layout.sparse_blocked(exclude));
            self.sparse_left_out = bytes_of(&all) - bytes_of(&want);
            if want != self.sparse_sent {
                self.sparse_sent = want.clone();
                sparse_plan = Some(want);
            }
        }
        // The census, noted when sparse entries first appear, when their number doubles or
        // halves, and (diagnostic) whenever the raw entries along VA 0 change.
        let (now, before) = (sparse.total(), self.sparse_noted.total());
        let sparse_note = ((now == 0) != (before == 0) || (now != 0 && (now >= 2 * before || 2 * now <= before)))
            .then(|| {
                self.sparse_noted = sparse;
                let lowest = fb.with_walk(root, |c| c.sparse_lowest()).flatten();
                format!(
                    "shadow: root {:#x}: {} sparse table entries ({} directory, {} of 64 KiB, {} of 4 KiB), lowest VA {}; {} [diagnostic]",
                    self.root,
                    now,
                    sparse.dirs,
                    sparse.ptes[1],
                    sparse.ptes[2],
                    lowest.map_or("none".into(), |va| format!("{va:#x}")),
                    match (wrong_root, self.sparse_left_out) {
                        (true, _) => "none of them is mirrored: the root looks wrong".to_string(),
                        (false, 0) => format!(
                            "the shadow mirrors them as {} sparse range(s) of {:#x} bytes (read zero, writes dropped, no fault)",
                            self.sparse_sent.len(),
                            bytes_of(&self.sparse_sent)
                        ),
                        (false, out) => format!(
                            "the shadow mirrors them as {} sparse range(s) of {:#x} bytes (read zero, writes dropped, no fault); {out:#x} bytes of them lie in set B or outside the layout and are not mirrored (they fault)",
                            self.sparse_sent.len(),
                            bytes_of(&self.sparse_sent)
                        ),
                    },
                )
            });
        let va0_note = (Some(va0) != self.va0).then(|| {
            self.va0 = Some(va0);
            let now = fb.with_walk(root, |c| c.describe_va(0)).unwrap_or_default();
            format!("shadow: root {:#x}: VA 0 is now {now} [diagnostic]", self.root)
        });
        // Diagnostic: the leaves by page size, aperture and the guest's volatile and
        // read-only bits, noted when a class of bytes appears, vanishes, doubles or halves.
        let census = fb.with_walk(root, |c| c.census()).unwrap_or_default();
        let peak = census.total_bytes() > self.census_peak.total_bytes();
        // At most once a second: a guest that maps and unmaps at every call moves it each time.
        let due = self.census_at.is_none_or(|t| t.elapsed().as_secs() >= 1);
        let moved = due && census.moved(&self.census_noted);
        let spans = if moved || (due && peak) {
            self.census_at = Some(Instant::now());
            fb.with_walk(root, sys_spans).unwrap_or_default()
        } else {
            String::new()
        };
        if peak {
            self.census_peak = census;
            if due {
                self.census_peak_span = spans.clone();
            }
        }
        let census_note = moved.then(|| {
            self.census_noted = census;
            format!(
                "shadow: root {:#x}: census: {}{spans}; {} [diagnostic]",
                self.root,
                census.describe(),
                crate::channel::l2_maintenance_line(),
            )
        });
        if exclude_changed || upd.full || pool_moved || verdict_changed || comp_changed {
            if let Some(all) = fb.with_walk(root, |c| c.units_with_leaves()) {
                units.extend(all);
            }
            units.extend(self.live_units.iter().copied());
            units.extend(self.refused.keys().map(|va| va & !(REGION - 1)));
        }
        let mut plan = Plan {
            root: self.root,
            exclude: exclude.to_vec(),
            full: upd.full,
            reads: upd.reads,
            sys_nodes: upd.sys_nodes,
            truncated,
            ghosts: upd.removed.clone(),
            sparse: sparse_plan,
            ..Default::default()
        };
        plan.notes.extend(malformed_note);
        plan.notes.extend(truncated_note);
        plan.notes.extend(sparse_note);
        plan.notes.extend(va0_note);
        plan.notes.extend(census_note);
        let mut logged = 0usize;
        for &u in &units {
            // P21 design H: leaves on pool pages point there (fb.rs `remap`).
            let leaves = fb.remap_leaves(
                fb.with_walk(root, |c| c.unit_leaves(u).to_vec())
                    .unwrap_or_default(),
            );
            plan.walked += leaves.len();
            let mut want_u: Vec<ToMap> = Vec::with_capacity(leaves.len());
            let old: Vec<u64> = self.refused.range(u..u + REGION).map(|(v, _)| *v).collect();
            let mut refused_u: BTreeMap<u64, Leaf> = BTreeMap::new();
            let old_down: Vec<u64> = self.downgraded.range(u..u + REGION).map(|(v, _)| *v).collect();
            let mut down_u: BTreeMap<u64, Leaf> = BTreeMap::new();
            // The guest-RAM leaves the guest lets the card cache (ptcache.rs).
            let cached_sys = if self.sys_cache {
                fb.with_walk(root, |c| c.unit_cached_sys(u).to_vec()).unwrap_or_default()
            } else {
                Vec::new()
            };
            // What the guest forbids on a page (read-only, no atomics): only tables of ours can say it.
            let protected = if self.layout.rm_range.is_some() {
                fb.with_walk(root, |c| c.unit_protected(u).to_vec()).unwrap_or_default()
            } else {
                Vec::new()
            };
            for (va, t, size, kind) in &leaves {
                if exclude.iter().any(|(lo, hi)| va < hi && va + size > *lo) {
                    plan.excluded += 1;
                    continue;
                }
                let leaf = Leaf {
                    target: *t,
                    size: *size,
                    kind: *kind,
                    cached: matches!(t, Target::Sys(_)) && cached_sys.binary_search(va).is_ok(),
                    prot: protected.binary_search_by_key(va, |p| p.0).map_or(0, |i| protected[i].1),
                };
                let resolved = match self.layout.unmirrorable(*va, va + size) {
                    _ if wrong_root => Resolved::Refused("the root holds malformed entries (wrong root?)"),
                    Some(why) => Resolved::Refused(why),
                    // The device's private pages (the owned-GFXP slots among them) are never
                    // a guest leaf's target (fb.rs `FbLayout::private_ranges`).
                    None if matches!(t, Target::Fb(pa) if fb.private_overlaps(*pa, *size)) => {
                        Resolved::Refused("the device's private pages")
                    }
                    // A compute object's page for messages to the scheduler (compslice.rs
                    // `SMSKED_MESSAGE`): the RM puts the channel's number where the address
                    // goes and the card ignores it. Ours is the slice's first page.
                    None if compslice::message(*kind) && matches!(t, Target::Fb(_)) => Resolved::Vidmem { offset: 0 },
                    None => host_target(sys_mem, t, *size).map_or(
                        Resolved::Refused("sysmem guest address outside registered RAM"),
                        |host| resolve_leaf(&host, *size, *kind, base, end, descs, comp.as_deref()),
                    ),
                };
                // The kind the leaf is mapped with (D16b: the allowlist, compslice.rs).
                let outcome = match resolved {
                    Resolved::Vidmem { offset } => map_kind(*kind, *size, Some(offset), comp.as_deref())
                        .map(|(mk, down)| (reservation, offset, false, mk, down)),
                    Resolved::Sysmem { h_mem, offset } => map_kind(*kind, *size, None, comp.as_deref())
                        .map(|(mk, down)| (h_mem, offset, true, mk, down)),
                    Resolved::Refused(why) => Err(why),
                };
                match outcome {
                    Ok((h_mem, off, snoop, map_kind, down)) => {
                        if let Some(why) = down {
                            if self.downgraded.get(va) != Some(&leaf) && logged < LOG_PER_SYNC {
                                logged += 1;
                                plan.notes.push(format!(
                                    "shadow: DOWNGRADED leaf va {va:#x} -> {t:x?} size {size:#x} kind {kind:#x} mapped as {:#x}: {why} [D16/D16b]",
                                    map_kind.unwrap_or(*kind)
                                ));
                            }
                            down_u.insert(*va, leaf);
                            plan.downgraded += 1;
                        }
                        want_u.push(ToMap {
                            va: *va,
                            leaf,
                            h_mem,
                            off,
                            snoop,
                            map_kind,
                            cached: leaf.cached && snoop,
                        });
                    }
                    Err(why) => {
                        if self.refused.get(va) != Some(&leaf) {
                            self.refused_total += 1;
                            if logged < LOG_PER_SYNC {
                                logged += 1;
                                plan.notes.push(format!(
                                    "shadow: REFUSED leaf va {va:#x} -> {t:x?} size {size:#x} kind {kind:#x}: {why} (never mapped) [D16/D17]"
                                ));
                            }
                        }
                        refused_u.insert(*va, leaf);
                    }
                }
            }
            for v in old {
                self.refused.remove(&v);
            }
            self.refused.extend(refused_u);
            for v in old_down {
                self.downgraded.remove(&v);
            }
            self.downgraded.extend(down_u);
            if want_u.is_empty() {
                self.live_units.remove(&u);
            } else {
                self.live_units.insert(u);
            }
            want_u.sort_by_key(|m| m.va);
            if self.recent.len() == RECENT_UNITS {
                self.recent.pop_front();
            }
            self.recent.push_back((u, t0, want_u.len()));
            plan.want += want_u.len();
            plan.units.push((u, want_u));
        }
        plan.refused_now = self.refused.len();
        plan.refused_total = self.refused_total;
        plan.walk_us = t0.elapsed().as_micros();
        Some(plan)
    }
}

/// A host-managed shadow VA space (c1s): the guest's set-A mappings mirrored at their
/// own VAs by fixed `RM_MAP_MEMORY_DMA` into per-region `NV50_MEMORY_VIRTUAL` objects,
/// so a GR channel placed on this VAS resolves the guest's work while the host RM owns
/// the GR context (set B) in the same VAS. The guest's promoted-context VA ranges are
/// excluded (the host builds those).
pub struct ShadowVas {
    pub vas: u32,
    /// The fence's placeholder objects by start: `(end, handle)` ([`Layout::fenced`]).
    fence: BTreeMap<u64, (u64, u32)>,
    /// The fenced range, when there is a fence.
    fence_span: Option<(u64, u64)>,
    /// Fence changes: pieces carved out for regions, pieces put back, placeholders refused.
    pub fence_stats: (u64, u64, u64),
    /// Fence pieces freed by a batched carve of many per-leaf objects
    /// (`fence_carve_many`), and the regions carved that way.
    pub fence_batched: u64,
    pub fence_batch_regions: u64,
    /// Fence lines for the next sync's notes.
    fence_notes: Vec<String>,
    /// Set by the teardown: freed regions are not fenced again.
    tearing_down: bool,
    /// Set-B ranges carved out of the fence (the host maps promoted buffers there itself).
    fence_b: Vec<(u64, u64)>,
    /// The VAS start the host RM took (vaspace_api.c:423): 0 with [`VAS_ALLOW_ZERO_ADDRESS`],
    /// [`RM_RESERVED_VA_BASE`] where the host ignored the flag, the base of the video layout.
    pub va_start: u64,
    regions: BTreeMap<u64, Region>,
    /// Mirrored leaves by VA.
    mapped: BTreeMap<u64, MappedLeaf>,
    /// Live RM mappings by VA.
    runs: BTreeMap<u64, Run>,
    /// Leaves the host refused to map (or the budget refused), not retried until the
    /// guest changes them.
    failed: BTreeMap<u64, Leaf>,
    pub stats: ShadowStats,
    budget: MapBudget,
    /// The budget refusal was logged since the budget last had room.
    budget_logged: bool,
    /// Incremental teardown progress.
    teardown_objects: Vec<u32>,
    teardown_unmapped: usize,
    teardown_freed: usize,
    /// Coalesce contiguous leaves into one RM mapping (on; the unit tests turn it off to
    /// compare with one mapping per leaf).
    coalesce: bool,
    /// Map and unmap with the RM's TLB invalidate deferred to [`Self::settle`] (off: measured
    /// without gain, memory-model.md §7.5). Turned off for good when an invalidate fails.
    defer_tlb: bool,
    /// Free an emptied region's object with its mappings in one call (on; off: one unmap
    /// per run, for the unit tests).
    bulk_on: bool,
    /// A deferred map or unmap was made since the last invalidate of the VAS.
    tlb_owed: bool,
    /// The L2 was evicted in this [`Self::apply`]. One evict does for all its maps: the guest
    /// writes a page for a new use only once the apply that took its old mapping away is done.
    l2_evicted: bool,
    /// Nobody reads the notes of [`Self::apply`]: its summary line is left out. The guest waits
    /// for the plan, and the line took more than half of a small one (memory-free note).
    pub quiet: bool,
    /// Empty region objects kept for reuse, by region VA (`pool_on`, on). Every one of them had all its runs unmapped by the RM without a failure.
    pool: BTreeMap<u64, Region>,
    pool_on: bool,
    /// Host RM calls by kind, since the VAS was created.
    pub calls: RmCalls,
    /// Lines of [`Self::settle`] for the next sync line.
    settle_notes: Vec<String>,
    /// The call counters when the teardown started (the teardown line reports its own).
    teardown_calls0: Option<RmCalls>,
    /// Mappings the teardown removed with their region object.
    teardown_bulk: usize,
    /// Map scattered sysmem stretches through gather descriptors (on; off: run by run from
    /// the registered descriptors, for the unit tests).
    gather_on: bool,
    /// Live gather descriptors and the runs mapped from each.
    gathers: BTreeMap<u32, usize>,
    /// Gather descriptors no run uses any more, freed at the next safe point.
    gathers_idle: Vec<u32>,
    /// The compression policy (D16b, compslice.rs) whose PTE audit this VAS runs; `None`:
    /// no audit (D16).
    pub comp: Option<Arc<Policy>>,
    /// Live sparse objects by start VA (the module docs, "Sparse ranges"). None of them
    /// overlaps a region object, a pooled one, a per-leaf object or a fence piece.
    sparse: BTreeMap<u64, SparseObj>,
    /// The guest's sparse ranges as of the last plan that named them (merged, ascending).
    sparse_want: Vec<(u64, u64)>,
    /// Pieces of them the host refused (start -> end), not tried again until the guest's
    /// ranges change.
    sparse_refused: BTreeMap<u64, u64>,
    /// Wanted pieces may be missing: the next sync looks ([`Self::alloc_sparse`]).
    sparse_todo: bool,
    pub sparse_stats: SparseStats,
    /// Gather descriptors held alive for leaves that are mapped again later in the same
    /// sync ([`Self::hold_gathers`]).
    gather_holds: Vec<u32>,
    /// Live run objects by start VA ([`RunObj`]).
    run_objs: BTreeMap<u64, RunObj>,
    /// Consecutive regions share one object ([`Self::fill_blocks`]; on, the unit tests also run
    /// it off).
    blocks_on: bool,
    /// Leaves of a block that went with a run the RM would not split, in regions the unmap was
    /// not for: mapped again in the same sync ([`Self::unmap_piece`]).
    lost: Vec<ToMap>,
    /// The 2 MiB regions that have held sparse VA since the VAS was made, at most
    /// [`SPARSE_UNITS_MAX`]: they never get a region object again, so a sparse entry that
    /// comes and goes (a Windows process writes one 64 KiB PTE three times in half a
    /// second) replaces a region object once, not every time.
    sparse_units: BTreeSet<u64>,
    /// The host GR contexts that save ZCULL into a guest buffer of this VAS (zcull.rs).
    pub zcull: crate::zcull::Leases,
    /// Lines of the leases for the next sync's notes.
    zcull_notes: Vec<String>,
    /// Page tables of ours instead of the RM's (owntables.rs), and their line once they are gone.
    own: Option<owntables::Tables>,
    own_line: Option<String>,
    /// The faults of this VA space and its context buffers ([`Layout::faults`]).
    uvm: Option<crate::uvmhost::Space>,
}

/// Whether the mirrored leaves `mapped` cover every byte of `[lo, hi)`: `Ok` describes them
/// (count, the first leaf, how many are guest RAM); `Err(va)`: the first VA no host mapping
/// of the shadow backs.
fn covered_in(mapped: &BTreeMap<u64, MappedLeaf>, lo: u64, hi: u64) -> Result<String, u64> {
    let mut at = lo;
    let (mut leaves, mut sys, mut first) = (0usize, 0usize, None);
    while at < hi {
        match mapped.range(..=at).next_back() {
            Some((va, m)) if at < va.saturating_add(m.leaf.size) => {
                at = va.saturating_add(m.leaf.size);
                leaves += 1;
                sys += usize::from(matches!(m.leaf.target, Target::Sys(_)));
                first.get_or_insert(m.leaf);
            }
            _ => return Err(at),
        }
    }
    Ok(match first {
        Some(l) => format!(
            "{leaves} leaf/leaves, {sys} in guest RAM, first {:x?} size {:#x} kind {:#x}",
            l.target, l.size, l.kind
        ),
        None => "empty".into(),
    })
}

impl ShadowVas {
    /// A fresh normal (host-managed) `FERMI_VASPACE_A`.
    pub fn new(hm: &mut HostMemory, budget: MapBudget, layout: &Layout) -> Result<Self, u32> {
        if layout.rm_range.is_some() {
            let opened = if layout.faults { hm.open_uvm_vas() } else { hm.open_own_vas() };
            let (vas, tables) = opened.map_err(|(st, e)| {
                crate::guest_log!("ERROR shadow: no VA space on our own page tables: {e} [host]");
                st
            })?;
            return Ok(Self::with_own_tables(vas, budget.on_own_tables(), tables));
        }
        let device = hm.device();
        let mut vp = sys::NV_VASPACE_ALLOCATION_PARAMETERS::default();
        vp.flags = layout.alloc_flags();
        vp.vaBase = layout.va_base;
        vp.vaSize = 1 << 47;
        vp.bigPageSize = 64 * 1024;
        // SAFETY: plain-data alloc params viewed as bytes.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(
                &mut vp as *mut _ as *mut u8,
                std::mem::size_of::<sys::NV_VASPACE_ALLOCATION_PARAMETERS>(),
            )
        };
        let vas = hm.alloc_object(device, sys::FERMI_VASPACE_A, bytes, "shadow-vaspace")?;
        // The RM returns the base it took (vaspace_api.c:419): a video layout the host did
        // not honour is refused (its host area would not be the host's first fit).
        if layout.va_base != 0 && vp.vaBase != layout.va_base {
            let _ = hm.free_object(vas);
            return Err(0x1f); // NV_ERR_INVALID_ARGUMENT
        }
        let mut sv = Self::with_vas(vas, budget);
        sv.va_start = vp.vaBase;
        if let Some((lo, hi)) = layout.fence {
            // Before any host buffer exists in this VAS: the host's first fit lands above.
            if let Err(st) = sv.fence_up(hm, lo, hi) {
                sv.fence_notes.push(format!(
                    "WARN: shadow VAS {vas:#x}: fence [{lo:#x}, {hi:#x}) refused {st:#x}; host buffers may land on guest VAs there [host]"
                ));
            }
        }
        Ok(sv)
    }

    /// Hold `[lo, hi)` with one placeholder virtual object (no mapping, no page tables).
    pub fn fence_up<H: ShadowHost>(&mut self, h: &mut H, lo: u64, hi: u64) -> Result<(), u32> {
        self.fence_span = Some((lo, hi));
        let hd = h.alloc_placeholder(self.vas, lo, hi - lo)?;
        self.fence.insert(lo, (hi, hd));
        Ok(())
    }

    /// Before a region or leaf object at `[lo, hi)`: free the fence pieces overlapping it and
    /// put back what is left of them around it, under the same host lock (nothing else can
    /// allocate in this VAS in between).
    fn fence_carve<H: ShadowHost>(&mut self, h: &mut H, lo: u64, hi: u64) {
        let hit: Vec<(u64, u64, u32)> = self
            .fence
            .range(..hi)
            .filter(|(a, (b, _))| **a < hi && *b > lo)
            .map(|(a, (b, hd))| (*a, *b, *hd))
            .collect();
        for (a, b, hd) in hit {
            self.fence.remove(&a);
            self.free_virtual(h, hd);
            self.fence_stats.0 += 1;
            for (pa, pb) in [(a, lo.max(a)), (hi.min(b), b)] {
                if pa < pb {
                    self.fence_piece(h, pa, pb);
                }
            }
        }
    }

    /// [`Self::fence_carve`] for many spans at once (sorted or not, not overlapping each
    /// other): each fence piece that overlaps one of them is freed once, and what is left of
    /// it outside every span goes back as one piece per gap. The per-leaf objects of a region
    /// that touches set B were carved one at a time: one free and two allocations per leaf,
    /// 140-200 ms of frees in the first plan of every Windows D3D device's VAS (C82).
    fn fence_carve_many<H: ShadowHost>(&mut self, h: &mut H, spans: &[(u64, u64)]) {
        let mut spans: Vec<(u64, u64)> = spans.iter().copied().filter(|(a, b)| a < b).collect();
        if spans.is_empty() {
            return;
        }
        spans.sort_unstable();
        let lo = spans[0].0;
        let hi = spans.iter().map(|s| s.1).max().expect("not empty");
        let hit: Vec<(u64, u64, u32)> = self
            .fence
            .range(..hi)
            .filter(|(a, (b, _))| **a < hi && *b > lo)
            .filter(|(a, (b, _))| spans.iter().any(|(s, e)| **a < *e && *b > *s))
            .map(|(a, (b, hd))| (*a, *b, *hd))
            .collect();
        for (a, b, hd) in hit {
            self.fence.remove(&a);
            self.free_virtual(h, hd);
            self.fence_stats.0 += 1;
            self.fence_batched += 1;
            let mut cur = a;
            for &(s, e) in spans.iter().filter(|(s, e)| *s < b && *e > a) {
                if cur < s {
                    self.fence_piece(h, cur, s);
                }
                cur = cur.max(e);
            }
            if cur < b {
                self.fence_piece(h, cur, b);
            }
        }
    }

    /// Put `[u, u + REGION)` back into the fence after its region object went.
    fn fence_back<H: ShadowHost>(&mut self, h: &mut H, u: u64) {
        self.fence_back_range(h, u, u + REGION);
    }

    /// Put `[lo, hi)` back into the fence when nothing of the shadow uses it any more: no run,
    /// no region or pooled object, no sparse object, no carved set-B range, no fence piece
    /// (not during the teardown).
    fn fence_back_range<H: ShadowHost>(&mut self, h: &mut H, lo: u64, hi: u64) {
        let inside = self.fence_span.is_some_and(|(a, b)| lo >= a && hi <= b);
        let overlaps = |a: u64, b: u64| a < hi && b > lo;
        let units = (lo & !(REGION - 1)..hi).step_by(REGION as usize);
        if !inside
            || self.tearing_down
            || units.clone().any(|u| {
                self.regions.get(&u).is_some_and(|r| r.handle.is_some())
                    || self.pool.contains_key(&u)
            })
            || self
                .runs
                .range(..hi)
                .next_back()
                .is_some_and(|(v, r)| overlaps(*v, v + r.size))
            || self.runs.range(lo..hi).next().is_some()
            || self.sparse_overlaps(lo, hi)
            || self.run_objs.range(..hi).next_back().is_some_and(|(_, o)| o.end > lo)
            || self.fence_b.iter().any(|(a, b)| overlaps(*a, *b))
            || self.fence.range(..hi).any(|(a, (b, _))| overlaps(*a, *b))
        {
            return;
        }
        self.fence_stats.1 += 1;
        self.fence_piece(h, lo, hi);
    }

    /// At each sync: carve the set-B ranges inside the fence (the host maps promoted buffers
    /// there itself, at the guest's VA) and put back those the guest no longer promotes.
    fn fence_sync_b<H: ShadowHost>(&mut self, h: &mut H, exclude: &[(u64, u64)]) {
        let Some((a, b)) = self.fence_span else {
            return;
        };
        let now: Vec<(u64, u64)> = exclude
            .iter()
            .filter(|(lo, hi)| *lo < b && *hi > a)
            .map(|(lo, hi)| ((*lo).max(a), (*hi).min(b)))
            .collect();
        if now == self.fence_b {
            return;
        }
        let gone: Vec<(u64, u64)> = self
            .fence_b
            .iter()
            .filter(|r| !now.contains(r))
            .copied()
            .collect();
        for (lo, hi) in &now {
            self.fence_carve(h, *lo, *hi);
        }
        self.fence_b = now;
        for (lo, hi) in gone {
            self.fence_back_range(h, lo, hi);
        }
    }

    /// Hold `[lo, hi)` again. A placeholder with page tables cost the host about 5 ms to make and
    /// 10 ms to free for the fence's 512 MiB, at every carve: 130 ms in the first plan of a
    /// Windows D3D device's VAS, which its first channel waits for (2026-12-22).
    fn fence_piece<H: ShadowHost>(&mut self, h: &mut H, lo: u64, hi: u64) {
        match h.alloc_placeholder(self.vas, lo, hi - lo) {
            Ok(hd) => {
                self.fence.insert(lo, (hi, hd));
            }
            Err(st) => {
                self.fence_stats.2 += 1;
                self.fence_notes.push(format!(
                    "WARN: shadow VAS {:#x}: fence piece [{lo:#x}, {hi:#x}) refused {st:#x}: a hole in the fence [host]",
                    self.vas
                ));
            }
        }
    }

    /// The shadow of an existing VA space handle, with the switches from the environment.
    pub fn with_vas(vas: u32, budget: MapBudget) -> Self {
        ShadowVas {
            vas,
            fence: BTreeMap::new(),
            fence_span: None,
            fence_stats: (0, 0, 0),
            fence_batched: 0,
            fence_batch_regions: 0,
            fence_notes: Vec::new(),
            tearing_down: false,
            fence_b: Vec::new(),
            va_start: 0,
            regions: BTreeMap::new(),
            mapped: BTreeMap::new(),
            runs: BTreeMap::new(),
            failed: BTreeMap::new(),
            stats: ShadowStats::default(),
            budget,
            budget_logged: false,
            teardown_objects: Vec::new(),
            teardown_unmapped: 0,
            teardown_freed: 0,
            coalesce: true,
            defer_tlb: false,
            bulk_on: true,
            tlb_owed: false,
            l2_evicted: false,
            quiet: false,
            pool: BTreeMap::new(),
            pool_on: true,
            calls: RmCalls::default(),
            settle_notes: Vec::new(),
            teardown_calls0: None,
            teardown_bulk: 0,
            gather_on: true,
            gathers: BTreeMap::new(),
            gathers_idle: Vec::new(),
            comp: None,
            sparse: BTreeMap::new(),
            sparse_want: Vec::new(),
            sparse_refused: BTreeMap::new(),
            sparse_todo: false,
            sparse_stats: SparseStats::default(),
            gather_holds: Vec::new(),
            run_objs: BTreeMap::new(),
            blocks_on: true,
            lost: Vec::new(),
            sparse_units: BTreeSet::new(),
            zcull: crate::zcull::Leases::default(),
            zcull_notes: Vec::new(),
            own: None,
            own_line: None,
            uvm: None,
        }
    }

    /// The shadow of VA space `vas` on page tables of ours: one TLB invalidate per plan, and no
    /// gathers, because a scattered page costs one PTE like any other.
    pub fn with_own_tables(vas: u32, budget: MapBudget, tables: owntables::Tables) -> Self {
        ShadowVas {
            own: Some(tables),
            defer_tlb: true,
            gather_on: false,
            ..Self::with_vas(vas, budget)
        }
    }

    /// Report the faults of this VA space to `session`, and have the channels' context buffers
    /// mapped here ([`Layout::faults`]).
    pub fn attach_uvm(&mut self, session: Arc<crate::uvmhost::Session>) {
        self.uvm = Some(crate::uvmhost::Space::new(session));
    }

    pub fn has_uvm(&self) -> bool {
        self.uvm.is_some()
    }

    /// Make host channel `channel` ready to run here (uvmhost.rs `Space::bind`).
    pub fn uvm_bind(&mut self, hm: &mut HostMemory, channel: u32) -> Result<(crate::uvmhost::Bound, String), String> {
        match (&mut self.uvm, &mut self.own) {
            (Some(u), Some(own)) => u.bind(hm, own, channel),
            _ => Err("this shadow VA space has no replayable faults".into()),
        }
    }

    /// Stop channel `id` for good. While an access of the VA space waits for a page, nothing may
    /// fault until the channel is off the card.
    pub fn uvm_stop(&mut self, hm: &std::sync::Mutex<HostMemory>, id: u32) -> Vec<String> {
        let (Some(u), Some(own)) = (&mut self.uvm, &mut self.own) else { return Vec::new() };
        let mut notes = Vec::new();
        let t0 = Instant::now();
        let open = u.session.stats().open;
        let flood = open > 0 && !own.is_flooded();
        let lock = || hm.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if flood {
            if let Err(e) = own.flood(&*lock(), true) {
                notes.push(format!("ERROR uvm: channel {id}: {e}; it stops with {open} access(es) waiting [host]"));
            }
        }
        if let Err(e) = u.session.stop(id) {
            notes.push(format!("ERROR uvm: channel {id}: {e} [host]"));
        }
        if flood {
            if let Err(e) = own.flood(&*lock(), false) {
                notes.push(format!("ERROR uvm: {e} [host]"));
            }
            notes.push(format!(
                "uvm: channel {id} stopped with {open} access(es) waiting for a page, in {} us [host]",
                t0.elapsed().as_micros()
            ));
        }
        notes
    }

    /// Unmap the context buffers of channel `id`, which the RM has freed.
    pub fn uvm_forget(&mut self, hm: &std::sync::Mutex<HostMemory>, id: u32) -> Vec<String> {
        let (Some(u), Some(own)) = (&mut self.uvm, &mut self.own) else { return Vec::new() };
        let mut h = hm.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        u.unmap(&mut h, own, id);
        own.commit(&*h).err().map(|e| format!("ERROR uvm: context buffers of channel {id}: {e} [host]")).into_iter().collect()
    }

    /// End the waiting accesses at `at`, `(VA, VEID)`, as errors.
    pub fn uvm_cancel(&mut self, hm: &std::sync::Mutex<HostMemory>, at: &[(u64, u16)]) -> Vec<String> {
        use crate::owntables::Host;
        let Some(own) = &self.own else { return Vec::new() };
        let h = hm.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let cancel = |(va, veid): &(u64, u16)| h.cancel_fault(own.root(), *va, *veid).err();
        at.iter().filter_map(cancel).map(|e| format!("ERROR uvm: {e} [host]")).collect()
    }

    /// Let every waiting access of the VA space end, without its page: its programs are dead.
    pub fn uvm_flood(&mut self, hm: &std::sync::Mutex<HostMemory>) -> Vec<String> {
        let Some(own) = &mut self.own else { return Vec::new() };
        let h = hm.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        own.flood(&*h, true).err().map(|e| format!("ERROR uvm: {e} [host]")).into_iter().collect()
    }

    /// The PTE the card has for `va`, 0 without one.
    pub fn uvm_entry(&self, va: u64) -> u64 {
        self.own.as_ref().map_or(0, |own| own.entry(va))
    }

    /// A virtual object at `[va, va + size)`.
    fn new_object<H: ShadowHost>(&mut self, h: &mut H, va: u64, size: u64, page: Option<u64>, force: bool) -> Result<u32, u32> {
        let t0 = Instant::now();
        let r = match &mut self.own {
            Some(own) => own.alloc_object(h, va, size, false),
            None => h.alloc_virtual_fixed(self.vas, va, size, page, force),
        };
        self.calls.add(Call::ObjectAlloc, t0);
        r
    }

    /// Whether deferred TLB invalidation is on (the switch, and no invalidate failed yet).
    pub fn defers_tlb(&self) -> bool {
        self.defer_tlb
    }

    /// Pay the TLB invalidate that deferred maps and unmaps owe the VAS: one
    /// `DMA_INVALIDATE_TLB` of the whole VAS (hostmem.rs `invalidate_vas`). Called before
    /// any virtual object is freed (the RM frees its page tables with it), at the end of
    /// every plan (before the worker reports it done, so before the doorbell barrier lets a
    /// channel run) and at the end of every teardown step. A refused invalidate turns the
    /// deferral off for this VAS, so every later map and unmap invalidates the whole VAS
    /// itself again, and is logged as an ERROR.
    pub fn settle<H: ShadowHost>(&mut self, h: &H) {
        if !self.tlb_owed {
            return;
        }
        self.tlb_owed = false;
        let t0 = Instant::now();
        if let Some(own) = &mut self.own {
            let r = own.commit(h);
            self.calls.add(Call::Invalidate, t0);
            if let Err(e) = r {
                // The card may still use what was unmapped; nothing of it is used again before
                // an invalidate that works.
                self.stats.invalidate_failed += 1;
                self.tlb_owed = true;
                let line = format!("ERROR shadow: VA space {:#x} on our own page tables: {e} [host]", self.vas);
                crate::guest_log!("{line}");
                self.settle_notes.push(line);
            }
            return;
        }
        let st = h.invalidate_vas(self.vas);
        self.calls.add(Call::Invalidate, t0);
        if st != sys::NV_OK {
            self.stats.invalidate_failed += 1;
            self.defer_tlb = false;
            let line = format!(
                "ERROR shadow: DMA_INVALIDATE_TLB of shadow VAS {:#x} refused {st:#x}; deferred TLB invalidation is off for this VAS from now on (every map and unmap invalidates the VAS itself) [host]",
                self.vas
            );
            crate::guest_log!("{line}");
            self.settle_notes.push(line);
        }
    }

    /// Whether a TLB invalidate failed and is still to be made.
    pub fn owes_invalidate(&self) -> bool {
        self.tlb_owed
    }

    /// Whether its mappings are entries in page tables of our own, not objects of the host RM.
    pub fn has_own_tables(&self) -> bool {
        self.own.is_some()
    }

    /// Try an invalidate that failed on page tables of ours again until it works or `within` is
    /// over, with the host free for others between the tries: the guest's invalidate completes
    /// with the plan, and what it unmapped may belong to another process from then on.
    pub fn settle_again<H: ShadowHost>(&mut self, hm: &std::sync::Mutex<H>, within: Duration) {
        let end = Instant::now() + within;
        let mut pause = Duration::from_millis(1);
        while self.tlb_owed && self.own.is_some() && Instant::now() < end {
            std::thread::sleep(pause.min(end.saturating_duration_since(Instant::now())));
            pause *= 2;
            self.settle(&*hm.lock().unwrap());
        }
    }

    /// Free a virtual object: the owed invalidate first, then `RM_FREE`.
    fn free_virtual<H: ShadowHost>(&mut self, h: &mut H, handle: u32) {
        if let Some(own) = &mut self.own {
            let t0 = Instant::now();
            if let Err(st) = own.free_object(h, handle) {
                self.settle_notes.push(format!("ERROR shadow: object {handle:#x} of our own page tables not freed: {st:#x} [host]"));
            }
            self.tlb_owed |= own.owed();
            self.calls.add(Call::ObjectFree, t0);
            return;
        }
        self.settle(&*h);
        let t0 = Instant::now();
        let _ = h.free_object(handle);
        self.calls.add(Call::ObjectFree, t0);
    }

    /// Free a region object together with its mappings: one `RM_FREE`, in which the RM first
    /// unmaps every mapping made into the object (the resource server's auto-unmap of the
    /// context's back-references, `_clientUnmapInterBackRefMappings`, rs_client.c:1347-1400,
    /// each through `virtmemUnmapFrom` with its own TLB invalidate) and then frees the
    /// object's VA range. The shadow forgets the region's runs and leaves. The owed
    /// invalidate of deferred calls is paid first ([`Self::free_virtual`]).
    fn free_region_whole<H: ShadowHost>(&mut self, h: &mut H, u: u64, hd: u32) -> usize {
        self.zcull_before_unmap(&*h, u, u + REGION);
        let runs: Vec<u64> = self.runs.range(u..u + REGION).map(|(v, _)| *v).collect();
        for v in &runs {
            if let Some(r) = self.runs.remove(v) {
                self.run_gone(&r);
            }
        }
        self.budget.add(-(runs.len() as isize));
        let gone: Vec<u64> = self.mapped.range(u..u + REGION).map(|(v, _)| *v).collect();
        for v in gone {
            self.mapped.remove(&v);
        }
        self.regions.remove(&u);
        self.free_virtual(h, hd);
        self.fence_back(h, u);
        self.stats.regions_freed += 1;
        self.stats.bulk_frees += 1;
        self.stats.bulk_runs += runs.len() as u64;
        // The gathers only this region used, after the object (and its mappings) is gone.
        self.free_idle_gathers(h);
        runs.len()
    }

    /// Free the pooled region objects that overlap an excluded (set-B) range: the host RM
    /// builds its own buffers there.
    fn purge_pool<H: ShadowHost>(&mut self, h: &mut H, exclude: &[(u64, u64)]) {
        let hit: Vec<u64> = exclude
            .iter()
            .filter(|(lo, hi)| lo < hi)
            .flat_map(|(lo, hi)| self.pool.range((lo + 1).saturating_sub(REGION)..*hi).map(|(rv, _)| *rv))
            .collect();
        for rv in hit {
            if let Some(hd) = self.pool.remove(&rv).and_then(|r| r.handle) {
                self.free_virtual(h, hd);
                self.stats.regions_freed += 1;
                self.fence_back(h, rv);
            }
        }
    }

    /// Whether a sparse object overlaps `[lo, hi)`.
    fn sparse_overlaps(&self, lo: u64, hi: u64) -> bool {
        self.sparse.range(..hi).next_back().is_some_and(|(_, o)| o.end > lo)
    }

    /// Whether the 2 MiB region at `u` holds sparse VA, is about to or did before: a sparse
    /// object overlaps it, one of the guest's sparse ranges does, or it is remembered
    /// ([`Self::sparse_units`]). Its leaves outside the sparse objects then live in run
    /// objects and per-leaf objects, never in a region object.
    fn touches_sparse(&self, u: u64) -> bool {
        self.sparse_units.contains(&u)
            || overlaps(&self.sparse_want, u, u + REGION)
            || self.sparse_overlaps(u, u + REGION)
    }

    /// The sparse object or run object that holds all of `[lo, hi)`: `(start, handle,
    /// whether it is a sparse object)`.
    fn sparse_container(&self, lo: u64, hi: u64) -> Option<(u64, u32, bool)> {
        let sparse = self.sparse.range(..=lo).next_back().filter(|(_, o)| hi <= o.end);
        let run = self.run_objs.range(..=lo).next_back().filter(|(_, o)| hi <= o.end);
        sparse
            .map(|(a, o)| (*a, o.handle, true))
            .or(run.map(|(a, o)| (*a, o.handle, false)))
    }

    /// The run objects of region `u` that hold VA the guest made sparse (part of their run
    /// was unmapped and turned sparse): each must go before the sparse object is made.
    fn run_objs_over_sparse(&self, u: u64) -> Vec<u64> {
        let first = self.run_objs.range(..u).next_back().filter(|(_, o)| o.end > u);
        first
            .into_iter()
            .chain(self.run_objs.range(u..u + REGION))
            .filter(|(lo, o)| overlaps(&self.sparse_want, **lo, o.end))
            .map(|(lo, _)| *lo)
            .collect()
    }

    /// The runs `runs` of `todo` ([`coalesce`]) cut where the sparse object or run object
    /// that holds the leaves changes, each with that object: a run is mapped into one
    /// virtual object.
    #[allow(clippy::type_complexity)]
    fn by_container(
        &self,
        todo: &[ToMap],
        runs: Vec<std::ops::Range<usize>>,
    ) -> Vec<(std::ops::Range<usize>, Option<(u64, u32, bool)>)> {
        if self.sparse.is_empty() && self.run_objs.is_empty() {
            return runs.into_iter().map(|r| (r, None)).collect();
        }
        let of = |m: &ToMap| self.sparse_container(m.va, m.va + m.leaf.size);
        let mut out = Vec::new();
        for r in runs {
            let mut i = r.start;
            while i < r.end {
                let c = of(&todo[i]);
                let mut j = i + 1;
                while j < r.end && of(&todo[j]) == c {
                    j += 1;
                }
                out.push((i..j, c));
                i = j;
            }
        }
        out
    }

    /// The mirrored leaf at `va` as it was mapped: its backing from its run. A GPU
    /// cacheable leaf names its registered page: its home may be another one by the time it
    /// is mapped again.
    fn stored(&self, va: u64, m: &MappedLeaf) -> Option<ToMap> {
        let run = self.runs.get(&m.run)?;
        let (mut h_mem, mut off) = (run.h_mem, run.off + (va - m.run));
        if run.cached {
            (h_mem, off) = self.budget.homes.lock().page(h_mem, off);
        }
        Some(ToMap {
            va,
            leaf: m.leaf,
            h_mem,
            off,
            snoop: run.snoop,
            map_kind: m.map_kind,
            cached: m.leaf.cached && run.snoop,
        })
    }

    /// Keep the gather descriptors `leaves` map from alive until [`Self::release_holds`]:
    /// the leaves are about to lose their mappings with a freed object and are mapped again
    /// later in the sync.
    fn hold_gathers(&mut self, leaves: &[ToMap]) {
        let held: BTreeSet<u32> = leaves.iter().map(|m| m.h_mem).collect();
        for g in held {
            if let Some(c) = self.gathers.get_mut(&g) {
                *c += 1;
                self.gather_holds.push(g);
            }
        }
    }

    /// Let go of the gathers [`Self::hold_gathers`] kept; one no run uses any more is freed.
    fn release_holds<H: ShadowHost>(&mut self, h: &mut H) {
        for g in std::mem::take(&mut self.gather_holds) {
            self.gather_runs(g, -1);
        }
        self.free_idle_gathers(h);
    }

    /// Whether sparse object `[lo, o.end)` still holds only what it may: every VA in it is
    /// sparse in the guest, or under a leaf that lies wholly in the object and that the
    /// guest wants (`planned`: the units this sync changes, each with all its leaves by VA)
    /// or, in a unit the sync leaves alone, that is mapped into the object. A VA that is
    /// neither would read zero on the host where the guest has nothing or a page the
    /// shadow could not map.
    fn sparse_holds(&self, lo: u64, o: &SparseObj, planned: &BTreeMap<u64, &[ToMap]>) -> bool {
        for (a, b) in subtract(&[(lo, o.end)], &self.sparse_want) {
            let mut at = a;
            while at < b {
                let leaf = match planned.get(&(at & !(REGION - 1))) {
                    Some(want) => want
                        .partition_point(|m| m.va <= at)
                        .checked_sub(1)
                        .map(|i| (want[i].va, want[i].leaf.size)),
                    None => self
                        .mapped
                        .range(..=at)
                        .next_back()
                        .filter(|(_, m)| self.runs.get(&m.run).is_some_and(|r| r.h_dma == o.handle))
                        .map(|(va, m)| (*va, m.leaf.size)),
                };
                match leaf {
                    Some((va, size)) if va >= lo && at < va + size && va + size <= o.end => at = va + size,
                    _ => return false,
                }
            }
        }
        true
    }

    /// Free sparse object `lo` together with the mappings made into it (one `RM_FREE`: the
    /// RM unmaps them and clears the sparse state, gpu_vaspace.c:1565-1612). Returns the
    /// leaves that were mapped into it, as they were mapped; with `hold` their gathers stay
    /// alive for mapping them again ([`Self::hold_gathers`]).
    fn free_sparse_whole<H: ShadowHost>(&mut self, h: &mut H, lo: u64, hold: bool) -> Vec<ToMap> {
        let Some(o) = self.sparse.remove(&lo) else {
            return Vec::new();
        };
        self.sparse_stats.freed += 1;
        self.free_with_mappings(h, lo, o.end, o.handle, hold)
    }

    /// Free run object `lo` with the mappings left in it, as [`Self::free_sparse_whole`].
    fn free_run_obj_whole<H: ShadowHost>(&mut self, h: &mut H, lo: u64, hold: bool) -> Vec<ToMap> {
        let Some(o) = self.run_objs.remove(&lo) else {
            return Vec::new();
        };
        self.free_with_mappings(h, lo, o.end, o.handle, hold)
    }

    /// `RM_FREE` of virtual object `handle` over `[lo, end)` with the mappings made into it:
    /// the shadow forgets its runs and leaves and returns the leaves as they were mapped. A
    /// ZCULL binding into the range is taken back first, also when the leaves come back later
    /// in the sync: the context may run in between.
    fn free_with_mappings<H: ShadowHost>(&mut self, h: &mut H, lo: u64, end: u64, handle: u32, hold: bool) -> Vec<ToMap> {
        self.zcull_before_unmap(&*h, lo, end);
        let o = SparseObj { end, handle };
        let runs: Vec<(u64, Run)> = self
            .runs
            .range(lo..o.end)
            .filter(|(_, r)| r.h_dma == o.handle)
            .map(|(v, r)| (*v, *r))
            .collect();
        let mut leaves = Vec::new();
        for (rv, r) in &runs {
            let inside: Vec<(u64, MappedLeaf)> =
                self.mapped.range(*rv..rv + r.size).map(|(va, m)| (*va, *m)).collect();
            leaves.extend(inside.iter().filter_map(|(va, m)| self.stored(*va, m)));
            for (va, _) in inside {
                self.mapped.remove(&va);
            }
        }
        if hold {
            self.hold_gathers(&leaves);
        }
        for (rv, r) in &runs {
            self.runs.remove(rv);
            self.run_gone(r);
        }
        self.budget.add(-(runs.len() as isize));
        self.free_virtual(h, o.handle);
        self.fence_back_range(h, lo, o.end);
        if !hold {
            self.free_idle_gathers(h);
        }
        leaves
    }

    /// Queue `leaves` (lost with a freed object) for mapping again, per unit, unless the
    /// sync still has the unit before it (`pending`: its plan maps what it wants).
    fn map_again<'a>(
        leaves: Vec<ToMap>,
        pending: &[(u64, Vec<ToMap>)],
        work: &mut std::collections::VecDeque<Work<'a>>,
    ) {
        let mut by: BTreeMap<u64, Vec<ToMap>> = BTreeMap::new();
        for m in leaves {
            by.entry(m.va & !(REGION - 1)).or_default().push(m);
        }
        for (unit, want) in by.into_iter().filter(|(u, _)| !holds_unit(pending, *u)) {
            work.push_back(Work {
                unit,
                want: std::borrow::Cow::Owned(want),
                full: false,
            });
        }
    }

    /// Before a sparse object at `[a, b)`: free what of the shadow's own holds VA there
    /// without a leaf (pooled region objects, emptied region objects). `false` when a leaf
    /// is still mapped there: the piece waits for the next sync.
    fn clear_for_sparse<H: ShadowHost>(&mut self, h: &mut H, a: u64, b: u64) -> bool {
        let first = a & !(REGION - 1);
        let pooled: Vec<u64> = self.pool.range(first..b).map(|(u, _)| *u).collect();
        for u in pooled {
            if let Some(hd) = self.pool.remove(&u).and_then(|r| r.handle) {
                self.free_virtual(h, hd);
                self.stats.regions_freed += 1;
            }
        }
        let held: Vec<(u64, u32)> = self
            .regions
            .range(first..b)
            .filter_map(|(u, r)| r.handle.map(|hd| (*u, hd)))
            .collect();
        for (u, hd) in held {
            if self.runs.range(u..u + REGION).next().is_some() {
                return false;
            }
            self.regions.remove(&u);
            self.free_virtual(h, hd);
            self.stats.regions_freed += 1;
        }
        self.runs.range(..b).next_back().is_none_or(|(v, r)| v + r.size <= a)
            && self.run_objs.range(..b).next_back().is_none_or(|(_, o)| o.end <= a)
    }

    /// Make the sparse objects the guest's ranges still lack: every piece
    /// ([`sparse_pieces`]) of `sparse_want` that no object covers. A piece the host refuses
    /// is halved ([`split_sparse`]) and tried again, [`SPARSE_REFUSALS_PER_SYNC`] times per
    /// sync; what stays refused is remembered and left unmapped, so it faults as before.
    /// Returns the status when the host is out of memory (nothing more is tried then).
    fn alloc_sparse<H: ShadowHost>(&mut self, h: &mut H, sp: &mut SparseSync, notes: &mut Vec<String>) -> Option<u32> {
        self.sparse_todo = false;
        let held: Vec<(u64, u64)> = self.sparse.iter().map(|(lo, o)| (*lo, o.end)).collect();
        let mut stack: Vec<(u64, u64)> = subtract(&self.sparse_want, &held)
            .into_iter()
            .flat_map(|(a, b)| sparse_pieces(a, b))
            .collect();
        stack.reverse();
        let mut halvings = SPARSE_REFUSALS_PER_SYNC;
        while let Some((a, b)) = stack.pop() {
            if self.sparse_refused.get(&a) == Some(&b) {
                continue;
            }
            if self.sparse.len() >= SPARSE_OBJECTS_MAX {
                if self.sparse_refused.is_empty() {
                    notes.push(format!(
                        "shadow: sparse: {SPARSE_OBJECTS_MAX} sparse objects in shadow VAS {:#x}; ranges from va {a:#x} on are not mirrored and fault [host protection]",
                        self.vas
                    ));
                }
                self.sparse_refused.insert(a, b);
                continue;
            }
            if !self.clear_for_sparse(h, a, b) {
                self.sparse_todo = true;
                sp.blocked += 1;
                continue;
            }
            self.fence_carve(h, a, b);
            let t0 = Instant::now();
            let r = match &mut self.own {
                Some(own) => {
                    self.tlb_owed = true;
                    own.alloc_object(h, a, b - a, true)
                }
                None => h.alloc_sparse_fixed(self.vas, a, b - a),
            };
            self.calls.add(Call::ObjectAlloc, t0);
            let st = match r {
                Ok(handle) => {
                    self.sparse.insert(a, SparseObj { end: b, handle });
                    self.sparse_stats.made += 1;
                    sp.made += 1;
                    continue;
                }
                Err(st) => st,
            };
            self.fence_back_range(h, a, b);
            self.sparse_stats.refused += 1;
            sp.refused += 1;
            if crate::hostfloor::is_exhaustion(st) {
                self.sparse_todo = true;
                notes.push(format!(
                    "shadow: sparse: object [{a:#x}, {b:#x}) refused {st:#x}: the host is out of memory; the sparse ranges still missing are tried again at the next sync [host protection]"
                ));
                return Some(st);
            }
            match split_sparse(a, b).filter(|_| halvings > 0) {
                Some(mid) => {
                    halvings -= 1;
                    stack.push((mid, b));
                    stack.push((a, mid));
                }
                None => {
                    self.sparse_refused.insert(a, b);
                    if self.sparse_refused.len() <= LOG_PER_SYNC {
                        notes.push(format!(
                            "shadow: sparse: object [{a:#x}, {b:#x}) refused {st:#x} (VA the host holds itself?); not mirrored, a read there faults; not tried again until the guest's sparse ranges change [host]"
                        ));
                    }
                }
            }
        }
        None
    }

    /// `sparse: ...` for the summary: the objects live now and the work since the VAS was made.
    fn sparse_line(&self) -> String {
        let t = &self.sparse_stats;
        let held: Vec<(u64, u64)> = self.sparse.iter().map(|(lo, o)| (*lo, o.end)).collect();
        format!(
            "; sparse: {} guest range(s) of {:#x} bytes, {} sparse object(s) over {:#x} bytes live ({:#x} bytes not mirrored); {} made, {} freed, {} refused, {} leaf/leaves mapped into them, {} region or run object(s) replaced ({} leaves mapped again, at most {} us unmapped), {} object(s) cut ({} leaves mapped again), {} run object(s) made ({} live) in {} region(s) kept without a region object",
            self.sparse_want.len(),
            bytes_of(&self.sparse_want),
            self.sparse.len(),
            bytes_of(&held),
            bytes_of(&subtract(&self.sparse_want, &held)),
            t.made,
            t.freed,
            t.refused,
            t.inside,
            t.converted,
            t.converted_leaves,
            t.converted_max_us,
            t.cut,
            t.cut_leaves,
            t.run_objects,
            self.run_objs.len(),
            self.sparse_units.len(),
        )
    }

    /// Leaves mirrored now.
    pub fn mapped_leaves(&self) -> usize {
        self.mapped.len()
    }

    /// Live RM mappings of this VAS.
    pub fn live_maps(&self) -> usize {
        self.runs.len()
    }

    /// The mirrored leaf covering `va`, if any: `(leaf va, leaf)`.
    pub fn lookup(&self, va: u64) -> Option<(u64, Leaf)> {
        self.mapped
            .range(..=va)
            .next_back()
            .filter(|(lva, m)| va < **lva + m.leaf.size)
            .map(|(lva, m)| (*lva, m.leaf))
    }

    /// Diagnostic proof that every byte of `[start, end)` is backed by mappings accepted
    /// by the host RM.
    pub fn coverage(&self, start: u64, end: u64) -> String {
        let mut at = start;
        let mut leaves = 0usize;
        let mut first = None;
        let mut last = None;
        while at < end {
            let Some((base, leaf)) = self.lookup(at) else {
                return format!("gap at {at:#x} after {leaves} leaf/leaves");
            };
            let next = base.saturating_add(leaf.size);
            if next <= at {
                return format!("invalid leaf at {base:#x} size {:#x}", leaf.size);
            }
            first.get_or_insert((base, leaf));
            last = Some((base, leaf));
            leaves += 1;
            at = next.min(end);
        }
        format!(
            "covered [{start:#x}, {end:#x}) by {leaves} leaf/leaves; first {first:?}; last {last:?}"
        )
    }

    /// Whether every byte of `[lo, hi)` is a mirrored guest leaf (set A, mapped on the host);
    /// `Err(va)`: the first gap.
    pub fn covered(&self, lo: u64, hi: u64) -> Result<(), u64> {
        covered_in(&self.mapped, lo, hi).map(|_| ())
    }

    /// Before host mappings in `[lo, hi)` go: the ZCULL bindings into the range are taken
    /// back first (zcull.rs), under the host lock the unmap runs under.
    fn zcull_before_unmap<H: ShadowHost>(&mut self, h: &H, lo: u64, hi: u64) {
        if !self.zcull.is_empty() {
            let n = self.zcull.before_unmap(h, lo, hi);
            self.zcull_notes.extend(n);
        }
    }

    /// A ZCULL request of the mirror (mirror.rs `Job::Zcull`), in order with this root's
    /// plans: bound now when its range is mirrored, else by the plan that completes it.
    pub fn zcull_request<H: ShadowHost>(&mut self, hm: &std::sync::Mutex<H>, op: crate::zcull::Op) -> Vec<String> {
        let h = hm.lock().unwrap();
        let mapped = &self.mapped;
        self.zcull.request(&*h, op, &|lo, hi| covered_in(mapped, lo, hi))
    }

    /// Unmap the mirrored leaves at `vas` (ascending): one NVOS47 per contiguous piece of
    /// a run; a piece that is not the whole run splits it (the RM keeps the rest mapped).
    /// A partial unmap the RM refuses unmaps the whole run; its other leaves are then no
    /// longer mirrored and the caller maps them again.
    fn unmap_leaves<H: ShadowHost>(&mut self, hm: &mut H, vas: &[u64]) {
        let mut i = 0;
        while i < vas.len() {
            let Some(first) = self.mapped.get(&vas[i]).copied() else {
                i += 1;
                continue;
            };
            let run_va = first.run;
            let s = vas[i];
            let mut e = s + first.leaf.size;
            let mut j = i + 1;
            while j < vas.len() {
                match self.mapped.get(&vas[j]) {
                    Some(m) if m.run == run_va && vas[j] == e => {
                        e += m.leaf.size;
                        j += 1;
                    }
                    _ => break,
                }
            }
            self.unmap_piece(hm, run_va, s, e);
            i = j;
        }
    }

    /// One `RM_UNMAP_MEMORY_DMA`, deferred when the switch is on (the VAS then owes an
    /// invalidate).
    fn rm_unmap<H: ShadowHost>(&mut self, hm: &mut H, run: &Run, va: u64, len: u64) -> u32 {
        let t0 = Instant::now();
        let st = match &mut self.own {
            Some(own) => own.unmap(hm, va, len).err().unwrap_or(sys::NV_OK),
            None => hm.unmap_dma(run.h_dma, run.h_mem, va, len, self.defer_tlb),
        };
        self.calls.add(Call::Unmap, t0);
        self.tlb_owed |= self.defer_tlb;
        self.stats.unmaps += 1;
        st
    }

    fn unmap_piece<H: ShadowHost>(&mut self, hm: &mut H, run_va: u64, s: u64, e: u64) {
        let Some(run) = self.runs.get(&run_va).copied() else {
            return;
        };
        let run_end = run_va + run.size;
        let whole = s == run_va && e == run_end;
        self.zcull_before_unmap(&*hm, s, e);
        let st = self.rm_unmap(hm, &run, s, e - s);
        if st == sys::NV_OK && whole {
            self.drop_run(hm, run_va, run);
        } else if st == sys::NV_OK {
            self.stats.partial_unmaps += 1;
            self.runs.remove(&run_va);
            let mut n: isize = -1;
            if s > run_va {
                self.runs.insert(
                    run_va,
                    Run {
                        size: s - run_va,
                        ..run
                    },
                );
                n += 1;
            }
            if e < run_end {
                self.runs.insert(
                    e,
                    Run {
                        size: run_end - e,
                        off: run.off + (e - run_va),
                        ..run
                    },
                );
                n += 1;
                for (_, m) in self.mapped.range_mut(e..run_end) {
                    m.run = e;
                }
            }
            self.budget.add(n);
            if run.cached {
                let mut homes = self.budget.homes.lock();
                homes.unmapped(run.h_mem, run.off + (s - run_va), e - s);
                homes.runs(run.h_mem, n);
            } else {
                self.gather_runs(run.h_mem, n);
            }
            if let Some(o) = self.run_obj_mut(run_va, run.h_dma) {
                o.runs = o.runs.saturating_add_signed(n);
            }
            let gone: Vec<u64> = self.mapped.range(s..e).map(|(va, _)| *va).collect();
            for va in gone {
                self.mapped.remove(&va);
            }
        } else {
            self.stats.unmap_failed += 1;
            if !whole {
                // The RM refused the split: take the whole run down; the caller maps its
                // other leaves again. A block's run reaches into regions the caller does not
                // work on: their leaves are kept in `lost` for it.
                let (first, last) = (s & !(REGION - 1), (e - 1) & !(REGION - 1));
                let others: Vec<ToMap> = self
                    .mapped
                    .range(run_va..run_end)
                    .filter(|(va, _)| !(first..=last).contains(&(**va & !(REGION - 1))))
                    .filter_map(|(va, m)| self.stored(*va, m))
                    .collect();
                self.lost.extend(others);
                self.zcull_before_unmap(&*hm, run_va, run_end);
                let st2 = self.rm_unmap(hm, &run, run_va, run.size);
                if st2 != sys::NV_OK {
                    self.stats.unmap_failed += 1;
                }
            }
            self.drop_run(hm, run_va, run);
        }
    }

    /// Forget a run whose mapping is gone (and free its per-leaf object).
    fn drop_run<H: ShadowHost>(&mut self, hm: &mut H, run_va: u64, run: Run) {
        self.runs.remove(&run_va);
        self.budget.add(-1);
        let gone: Vec<u64> = self
            .mapped
            .range(run_va..run_va + run.size)
            .map(|(va, _)| *va)
            .collect();
        for va in gone {
            self.mapped.remove(&va);
        }
        if run.own_object {
            self.free_virtual(hm, run.h_dma);
            self.fence_back_range(hm, run_va, run_va + run.size);
        } else if let Some((lo, o)) = self.run_obj_mut(run_va, run.h_dma).map(|o| {
            o.runs = o.runs.saturating_sub(1);
            *o
        }).and_then(|o| self.run_objs.range(..=run_va).next_back().map(|(lo, _)| (*lo, o))) {
            // The last mapping in a run object: the object goes with it.
            if o.runs == 0 {
                self.run_objs.remove(&lo);
                self.free_virtual(hm, o.handle);
                self.fence_back_range(hm, lo, o.end);
            }
        }
        self.run_gone(&run);
        self.free_idle_gathers(hm);
    }

    /// The run object `handle` that holds `va`, if `handle` is one.
    fn run_obj_mut(&mut self, va: u64, handle: u32) -> Option<&mut RunObj> {
        self.run_objs
            .range_mut(..=va)
            .next_back()
            .map(|(_, o)| o)
            .filter(|o| o.handle == handle && va < o.end)
    }

    /// `run` is gone: a gather descriptor no run uses any more becomes idle.
    fn run_gone(&mut self, run: &Run) {
        if !run.cached {
            return self.gather_runs(run.h_mem, -1);
        }
        let mut homes = self.budget.homes.lock();
        homes.unmapped(run.h_mem, run.off, run.size);
        if homes.runs(run.h_mem, -1) {
            self.gathers_idle.push(run.h_mem);
        }
    }

    /// `n` uses of `h_mem` more or less, when it is a gather descriptor of this shadow.
    fn gather_runs(&mut self, h_mem: u32, n: isize) {
        if let Some(c) = self.gathers.get_mut(&h_mem) {
            *c = c.saturating_add_signed(n);
            if *c == 0 {
                self.gathers.remove(&h_mem);
                self.gathers_idle.push(h_mem);
            }
        }
    }

    /// Free the idle gather descriptors, after the owed invalidate: their mappings are gone.
    fn free_idle_gathers<H: ShadowHost>(&mut self, h: &mut H) {
        if self.gathers_idle.is_empty() {
            return;
        }
        self.settle(&*h);
        for g in std::mem::take(&mut self.gathers_idle) {
            let t0 = Instant::now();
            let _ = h.free_gather(g);
            self.calls.add(Call::GatherFree, t0);
        }
    }

    /// Map scattered sysmem stretches through gather descriptors: every maximal
    /// VA-contiguous stretch of 4 KiB sysmem leaves in `todo` (sorted by VA; one unit) with
    /// one kind, snoop and cache setting, at least [`GATHER_MIN_LEAVES`] leaves and at least
    /// [`GATHER_MIN_RUNS`] coalesced runs, gets one gather descriptor of its pages in VA
    /// order, and its leaves are rewritten to that backing at offsets 0, 4 KiB, ...: they
    /// then coalesce into one run. The pages are the ones the filter resolved (each leaf's
    /// registered descriptor and offset); a stretch the host refuses keeps its leaves as
    /// they were. A GPU cacheable leaf ends a stretch when its page already has a home or is
    /// in the stretch: a gather would give the page a second IOVA, and the card's L2 would
    /// hold it under two addresses (cachehome.rs). The gather becomes the home of its pages;
    /// the caller places the leaves. `again`: the leaves are mapped again after their object
    /// went, and the ones that are not cacheable name the backing they had.
    /// Returns the gathers made.
    fn gather_stretches<H: ShadowHost>(&mut self, h: &mut H, todo: &mut [ToMap], again: bool, notes: &mut Vec<String>) -> Vec<u32> {
        const PAGE: u64 = 0x1000;
        let homes = self.budget.homes.clone();
        let eligible = |m: &ToMap| {
            m.snoop
                && m.leaf.size == PAGE
                && matches!(m.leaf.target, Target::Sys(_))
                && if m.cached { homes.lock().unused((m.h_mem, m.off)) } else { !again }
        };
        let mut made = Vec::new();
        let mut i = 0;
        while i < todo.len() {
            if !eligible(&todo[i]) {
                i += 1;
                continue;
            }
            let mut inside = BTreeSet::from([(todo[i].h_mem, todo[i].off)]);
            let mut j = i + 1;
            while j < todo.len()
                && eligible(&todo[j])
                && todo[j].va == todo[j - 1].va + PAGE
                && todo[j].leaf.kind == todo[i].leaf.kind
                && todo[j].cached == todo[i].cached
                && (!todo[j].cached || inside.insert((todo[j].h_mem, todo[j].off)))
            {
                j += 1;
            }
            if j - i >= GATHER_MIN_LEAVES && coalesce(&todo[i..j]).len() >= GATHER_MIN_RUNS {
                let pages: Vec<(u32, u64)> = todo[i..j].iter().map(|m| (m.h_mem, m.off)).collect();
                let t0 = Instant::now();
                let r = h.gather(&pages, todo[i].cached);
                self.calls.add(Call::Gather, t0);
                match r {
                    Ok(g) => {
                        self.stats.gathers += 1;
                        self.stats.gathered_leaves += (j - i) as u64;
                        if todo[i].cached {
                            homes.lock().claim(g, pages);
                        } else {
                            self.gathers.insert(g, 0);
                            for (k, m) in todo[i..j].iter_mut().enumerate() {
                                m.h_mem = g;
                                m.off = k as u64 * PAGE;
                            }
                        }
                        made.push(g);
                    }
                    Err(e) => {
                        self.stats.gathers_refused += 1;
                        if self.stats.gathers_refused <= 3 {
                            notes.push(format!(
                                "shadow: gather of {} leaves from va {:#x} refused ({e}); mapped run by run [host]",
                                j - i,
                                todo[i].va
                            ));
                        }
                    }
                }
            }
            i = j;
        }
        made
    }

    /// What the plan empties of the blocks, before the units one by one: a block whose last
    /// leaves go is freed whole (one `RM_FREE`, as [`Self::free_region_whole`]), else each
    /// contiguous piece that goes is one unmap. A block the plan's set B reaches into is taken
    /// apart first: the host RM builds its own buffers there, and an object in the way would
    /// refuse them. Returns the leaves unmapped, and the ones to map again.
    fn empty_blocks<H: ShadowHost>(&mut self, h: &mut H, plan: &Plan) -> (usize, Vec<ToMap>) {
        let (mut n, mut again) = (0, Vec::new());
        let units = |lo: u64, end: u64| {
            let at = |va| plan.units.partition_point(|(u, _)| *u < va);
            &plan.units[at(lo)..at(end)]
        };
        let blocks: Vec<(u64, u64)> =
            self.run_objs.iter().filter(|(lo, o)| o.is_block(**lo)).map(|(lo, o)| (*lo, o.end)).collect();
        for (lo, end) in blocks {
            if plan.exclude.iter().any(|(a, b)| *a < end && *b > lo) {
                let lost = self.free_run_obj_whole(h, lo, true);
                n += lost.len();
                self.stats.blocks_broken += 1;
                again.extend(lost);
                continue;
            }
            let planned = units(lo, end);
            if !planned.iter().any(|(_, w)| w.is_empty()) {
                continue;
            }
            let goes = |va: &u64| {
                let i = planned.binary_search_by_key(&(va & !(REGION - 1)), |u| u.0);
                i.is_ok_and(|i| planned[i].1.is_empty())
            };
            let (gone, kept): (Vec<u64>, Vec<u64>) = self.mapped.range(lo..end).map(|(va, _)| *va).partition(goes);
            n += gone.len();
            if kept.is_empty() {
                self.free_run_obj_whole(h, lo, false);
                self.stats.blocks_emptied += 1;
            } else {
                self.unmap_leaves(h, &gone);
                again.append(&mut self.lost);
            }
        }
        (n, again)
    }

    /// Whether the plan fills the free region `u` wholly with uncached video memory in pages
    /// of one size, and nothing else has a say in it: `Some(page size)`.
    fn block_unit(&self, u: u64, want: &[ToMap], exclude: &[(u64, u64)]) -> Option<u64> {
        let size = want.first()?.leaf.size;
        let mut at = u;
        for m in want {
            if m.va != at || m.leaf.size != size || m.cached || m.snoop || !matches!(m.leaf.target, Target::Fb(_)) {
                return None;
            }
            at += size;
        }
        let end = u + REGION;
        (at == end
            && !self.regions.contains_key(&u)
            && self.mapped.range(u..end).next().is_none()
            && self.failed.range(u..end).next().is_none()
            && self.run_objs.range(..end).next_back().is_none_or(|(_, o)| o.end <= u)
            && !self.touches_sparse(u)
            && !exclude.iter().any(|(lo, hi)| u < *hi && end > *lo))
        .then_some(size)
    }

    /// Consecutive regions the plan fills, two or more of them with pages of one size
    /// ([`Self::block_unit`]): one virtual object over all of them (a [`RunObj`]) and one map
    /// per piece that is contiguous in the backing. What the host refuses is left to the units
    /// one by one. A leaf the guest later maps into a hole of a block goes into the block's
    /// object ([`Self::by_container`]). Returns the maps made and their leaves; the blocks
    /// mapped whole go to `filled`.
    fn fill_blocks<H: ShadowHost>(
        &mut self,
        h: &mut H,
        plan: &Plan,
        audit_left: &mut usize,
        notes: &mut Vec<String>,
        descs: &[(u32, u64, u64)],
        filled: &mut Vec<(u64, u64)>,
    ) -> (usize, usize) {
        let (mut n_map, mut n_leaves) = (0, 0);
        let mut i = 0;
        while i < plan.units.len() {
            let (u, want) = &plan.units[i];
            let Some(size) = self.block_unit(*u, want, &plan.exclude) else {
                i += 1;
                continue;
            };
            let mut j = i + 1;
            while j < plan.units.len()
                && j - i < BLOCK_UNITS_MAX
                && plan.units[j].0 == u + (j - i) as u64 * REGION
                && self.block_unit(plan.units[j].0, &plan.units[j].1, &plan.exclude) == Some(size)
            {
                j += 1;
            }
            let units = &plan.units[i..j];
            i = j;
            let (lo, hi) = (*u, u + units.len() as u64 * REGION);
            let items: Vec<ToMap> = units.iter().flat_map(|(_, w)| w.iter().copied()).collect();
            let runs = coalesce_in(&items, 1 << 63);
            if units.len() < 2 || self.budget.live() + runs.len() > self.budget.limit {
                continue;
            }
            // Emptied region objects kept for reuse hold this VA.
            let pooled: Vec<u64> = self.pool.range(lo..hi).map(|(rv, _)| *rv).collect();
            for rv in pooled {
                if let Some(hd) = self.pool.remove(&rv).and_then(|r| r.handle) {
                    self.free_virtual(h, hd);
                    self.stats.regions_freed += 1;
                }
            }
            self.fence_carve(h, lo, hi);
            let Ok(hd) = self.new_object(h, lo, hi - lo, Some(size), false) else {
                self.fence_back_range(h, lo, hi);
                continue;
            };
            let (mut made, pieces) = (0, runs.len());
            for r in runs {
                let piece = &items[r];
                let (p0, len) = (piece[0], piece.len() as u64 * size);
                if self.rm_map(h, hd, &p0, len) != sys::NV_OK {
                    break;
                }
                self.record_run(p0.va, len, hd, p0.h_mem, false, piece, descs);
                self.audit(&*h, &p0, audit_left, notes);
                made += 1;
                n_leaves += piece.len();
            }
            n_map += made;
            if made == 0 {
                self.free_virtual(h, hd);
                self.fence_back_range(h, lo, hi);
                continue;
            }
            if made == pieces {
                filled.push((lo, hi));
            }
            self.run_objs.insert(lo, RunObj { end: hi, handle: hd, runs: made });
            self.stats.blocks += 1;
            self.stats.block_units += units.len() as u64;
        }
        (n_map, n_leaves)
    }

    /// Apply a [`Plan`]: per unit, unmap what the guest removed or changed, drop a region
    /// object of the wrong class, and map what is new, coalesced into runs. The host RM lock
    /// is taken per unit, so a long plan never holds it for more than one unit's RM calls.
    /// Sparse ranges (the module docs): the sparse objects that hold more than they may go
    /// before the units, the ones still missing are made after them, when the leaves the
    /// guest turned sparse are unmapped.
    /// Returns `(changed, notes)`, the first note the one-line summary of the sync unless
    /// [`Self::quiet`].
    pub fn apply<H: ShadowHost>(
        &mut self,
        hm: &std::sync::Mutex<H>,
        plan: &Plan,
        descs: &[(u32, u64, u64)],
    ) -> (bool, Vec<String>) {
        let t0 = Instant::now();
        let calls0 = self.calls;
        self.l2_evicted = false;
        let exclude = &plan.exclude;
        let mut notes = Vec::new();
        let mut logged = 0usize;
        let live0 = self.runs.len();
        let (mut n_unmap, mut n_map, mut n_leaves, mut n_fail, mut n_budget) =
            (0usize, 0usize, 0usize, 0usize, 0usize);
        // The host answered NO_MEMORY (or the floor refused) in this sync: nothing more is
        // allocated or mapped until the next sync; the leaves left are failed, retried when
        // the guest changes them (the guest's access faults on its own channel meanwhile).
        let mut exhausted: Option<u32> = None;
        let mut n_exhausted = 0usize;
        let mut audit_left = AUDIT_PER_APPLY;
        if !self.pool.is_empty() {
            let mut h = hm.lock().unwrap();
            self.purge_pool(&mut *h, exclude);
        }
        if self.fence_span.is_some() {
            let mut h = hm.lock().unwrap();
            self.fence_sync_b(&mut *h, exclude);
        }
        let mut sp = SparseSync::default();
        if let Some(w) = &plan.sparse {
            self.sparse_want = w.clone();
            self.sparse_refused.clear();
            self.sparse_todo = true;
        }
        // The plan's units, and behind them the units whose leaves are mapped again after
        // an object they were in went.
        let mut work: std::collections::VecDeque<Work> = plan
            .units
            .iter()
            .map(|(u, w)| Work {
                unit: *u,
                want: std::borrow::Cow::Borrowed(w.as_slice()),
                full: true,
            })
            .collect();
        // The plan's units not taken up yet: they come first and in order.
        let mut pending = plan.units.as_slice();
        if !self.sparse.is_empty() || self.sparse_todo {
            let planned: BTreeMap<u64, &[ToMap]> = plan.units.iter().map(|(u, w)| (*u, w.as_slice())).collect();
            // The objects this sync can change: all of them when the guest's sparse ranges
            // changed, else the ones in the plan's units.
            let check: BTreeSet<u64> = match plan.sparse {
                Some(_) => self.sparse.keys().copied().collect(),
                None => plan
                    .units
                    .iter()
                    .flat_map(|(u, _)| {
                        let before = self.sparse.range(..*u).next_back().filter(|(_, o)| o.end > *u);
                        before.into_iter().chain(self.sparse.range(*u..*u + REGION)).map(|(lo, _)| *lo)
                    })
                    .collect(),
            };
            let gone: Vec<u64> = check
                .into_iter()
                .filter(|lo| self.sparse.get(lo).is_some_and(|o| !self.sparse_holds(*lo, o, &planned)))
                .collect();
            if !gone.is_empty() || self.sparse_todo {
                let mut h = hm.lock().unwrap();
                for lo in gone {
                    // An object with a VA that is neither sparse nor under a leaf in it: freed
                    // whole before a unit is touched, so no unmap returns such a VA to sparse.
                    // What is still sparse of it is made again below; its leaves in units
                    // this sync leaves alone are mapped again.
                    let end = self.sparse.get(&lo).map_or(lo, |o| o.end);
                    let lost = self.free_sparse_whole(&mut *h, lo, true);
                    n_unmap += lost.len();
                    sp.freed += 1;
                    let again: Vec<ToMap> =
                        lost.into_iter().filter(|m| !holds_unit(pending, m.va & !(REGION - 1))).collect();
                    if !again.is_empty() || overlaps(&self.sparse_want, lo, end) {
                        sp.cut += 1;
                        sp.cut_leaves += again.len() as u64;
                        self.sparse_stats.cut += 1;
                        self.sparse_stats.cut_leaves += again.len() as u64;
                    }
                    Self::map_again(again, pending, &mut work);
                    self.sparse_todo = true;
                }
                // A region object in the way of a missing piece, in a unit the plan leaves
                // alone: the unit is taken up so its leaves move to per-leaf objects.
                let held: Vec<(u64, u64)> = self.sparse.iter().map(|(lo, o)| (*lo, o.end)).collect();
                for (a, b) in subtract(&self.sparse_want, &held) {
                    let regions = self.regions.range(a & !(REGION - 1)..b);
                    let regions = regions.filter(|(_, r)| r.handle.is_some()).map(|(u, _)| *u);
                    // A run object the same way (part of its run turned sparse).
                    let before = self.run_objs.range(..a).next_back().filter(|(_, o)| o.end > a);
                    let objs = before.into_iter().chain(self.run_objs.range(a..b));
                    let units: BTreeSet<u64> =
                        regions.chain(objs.map(|(lo, _)| a.max(*lo) & !(REGION - 1))).collect();
                    for unit in units.into_iter().filter(|u| !holds_unit(pending, *u)) {
                        work.push_back(Work {
                            unit,
                            want: std::borrow::Cow::Owned(Vec::new()),
                            full: false,
                        });
                    }
                }
            }
        }
        if self.run_objs.iter().any(|(lo, o)| o.is_block(*lo)) {
            let mut h = hm.lock().unwrap();
            let (n, again) = self.empty_blocks(&mut *h, plan);
            n_unmap += n;
            Self::map_again(again, pending, &mut work);
        }
        let mut filled = Vec::new();
        if self.blocks_on && self.coalesce && plan.units.len() > 1 {
            let mut h = hm.lock().unwrap();
            let (m, l) = self.fill_blocks(&mut *h, plan, &mut audit_left, &mut notes, descs, &mut filled);
            n_map += m;
            n_leaves += l;
        }
        while let Some(Work { unit: u, mut want, full }) = work.pop_front() {
            if full {
                pending = &pending[1..];
                // Mapped whole with its block, and still there.
                let done = filled.iter().any(|(lo, hi)| (*lo..*hi).contains(&u));
                if done && self.mapped.contains_key(&u) {
                    continue;
                }
            }
            if !want.is_sorted_by(|a, b| a.va < b.va) {
                let by: BTreeMap<u64, ToMap> = want.iter().map(|m| (m.va, *m)).collect();
                want = by.into_values().collect();
            }
            // A failed leaf is retried once the guest changes it.
            let failed_u: Vec<u64> = match full && !self.failed.is_empty() {
                true => self.failed.range(u..u + REGION).map(|(v, _)| *v).collect(),
                false => Vec::new(),
            };
            for v in failed_u {
                let now = want.binary_search_by_key(&v, |m| m.va).ok().map(|i| want[i].leaf);
                if now != self.failed.get(&v).copied() {
                    self.failed.remove(&v);
                }
            }
            // What the mirror holds beside what is wanted. A leaf whose kind override changed
            // (a D16b policy change) is mapped again.
            let mut unmap: Vec<u64> = Vec::new();
            // What is wanted and not there, as the mirror stands now.
            let mut todo: Vec<ToMap> = Vec::new();
            let mut wanted = want.iter().peekable();
            for (va, m) in self.mapped.range(u..u + REGION) {
                while let Some(w) = wanted.next_if(|w| w.va < *va) {
                    todo.push(*w);
                }
                match wanted.next_if(|w| w.va == *va) {
                    Some(w) if !full || (w.leaf, w.map_kind) == (m.leaf, m.map_kind) => {}
                    w => {
                        todo.extend(w);
                        if full {
                            unmap.push(*va);
                        }
                    }
                }
            }
            todo.extend(wanted);
            let todo_any = !todo.is_empty();
            let need = want.first().map(|m| class_of(m.leaf.size));
            let stale = full && self.regions.get(&u).is_some_and(|reg| Some(reg.class) != need);
            // The region holds sparse VA, is about to or did: no region object in it.
            let sparse_here = (!self.sparse.is_empty() || !self.sparse_want.is_empty() || !self.sparse_units.is_empty())
                && self.touches_sparse(u);
            if sparse_here && self.sparse_units.len() < SPARSE_UNITS_MAX {
                self.sparse_units.insert(u);
            }
            let convert = sparse_here && !stale && self.regions.get(&u).is_some_and(|r| r.handle.is_some());
            // Run objects of the region over VA that is sparse now: replaced below.
            let over_sparse = match sparse_here && !self.run_objs.is_empty() {
                true => self.run_objs_over_sparse(u),
                false => Vec::new(),
            };
            if unmap.is_empty() && !stale && !convert && over_sparse.is_empty() && !todo_any {
                continue;
            }
            let mut h = hm.lock().unwrap();
            // The guest emptied a region with many runs: one RM_FREE of its object instead
            // of one unmap per run (nothing is left to map in it).
            if full && need.is_none() && self.bulk_on {
                let hd = self.regions.get(&u).and_then(|r| r.handle);
                if let Some(hd) = hd.filter(|_| self.runs.range(u..u + REGION).count() >= BULK_MIN_RUNS) {
                    n_unmap += unmap.len();
                    self.free_region_whole(&mut *h, u, hd);
                    continue;
                }
            }
            let unmap_failed0 = self.stats.unmap_failed;
            let left = self.mapped.len() - unmap.len();
            let replaced = stale || convert || !over_sparse.is_empty();
            n_unmap += unmap.len();
            self.unmap_leaves(&mut *h, &unmap);
            Self::map_again(std::mem::take(&mut self.lost), pending, &mut work);
            // A sparse range arrived in a region that has a region object: the object is
            // freed with the leaves still mapped in it, and they are mapped again below in
            // per-leaf objects. They are unmapped from here until then; the time is counted.
            let mut converting = None;
            if let Some(hd) = self.regions.get(&u).and_then(|r| r.handle).filter(|_| convert) {
                let kept: Vec<ToMap> = self
                    .mapped
                    .range(u..u + REGION)
                    .filter_map(|(va, m)| self.stored(*va, m))
                    .collect();
                converting = Some((Instant::now(), kept.len() as u64));
                if !full {
                    // Mapped again as they were (a plan's own leaves name their backing).
                    self.hold_gathers(&kept);
                }
                self.free_region_whole(&mut *h, u, hd);
                for m in kept {
                    also_want(&mut want, m);
                }
            }
            // A run object over VA the guest turned sparse: the object goes with what is
            // still mapped in it, and those leaves are mapped again below, around the VA.
            for lo in over_sparse {
                let t = converting.map_or_else(Instant::now, |(t, _)| t);
                let block = self.run_objs.get(&lo).is_some_and(|o| o.is_block(lo));
                let kept = self.free_run_obj_whole(&mut *h, lo, !full || block);
                converting = Some((t, converting.map_or(0, |(_, n)| n) + kept.len() as u64));
                self.stats.blocks_broken += u64::from(block);
                // A block's leaves in other units are mapped again there.
                let (mine, others): (Vec<ToMap>, Vec<ToMap>) =
                    kept.into_iter().partition(|m| m.va & !(REGION - 1) == u);
                Self::map_again(others, pending, &mut work);
                for m in mine {
                    also_want(&mut want, m);
                }
            }
            if stale {
                let inside: Vec<u64> = self.mapped.range(u..u + REGION).map(|(v, _)| *v).collect();
                self.unmap_leaves(&mut *h, &inside);
                if let Some(reg) = self.regions.remove(&u) {
                    if let Some(hd) = reg.handle {
                        // The free list takes a region only when the guest emptied it and
                        // the RM unmapped every run in it: a pooled object holds no leaf.
                        let clean = need.is_none()
                            && !sparse_here
                            && self.stats.unmap_failed == unmap_failed0
                            && self.runs.range(u..u + REGION).next().is_none()
                            && self.mapped.range(u..u + REGION).next().is_none()
                            && !exclude.iter().any(|(lo, hi)| u < *hi && u + REGION > *lo);
                        if self.pool_on && clean && self.pool.len() < REGION_POOL_MAX {
                            self.pool.insert(u, reg);
                            self.calls.pooled += 1;
                        } else {
                            self.free_virtual(&mut *h, hd);
                            self.stats.regions_freed += 1;
                            if need.is_none() {
                                self.fence_back(&mut *h, u);
                            }
                        }
                    }
                }
            }
            // Map what is wanted and not mirrored: not what it was above when an object went, or
            // when an unmap was refused or took more down.
            if replaced || self.stats.unmap_failed != unmap_failed0 || self.mapped.len() != left {
                let mut held = self.mapped.range(u..u + REGION).map(|(va, _)| *va).peekable();
                todo.clear();
                todo.extend(want.iter().filter(|m| {
                    while held.next_if(|va| *va < m.va).is_some() {}
                    held.peek() != Some(&m.va)
                }));
            }
            debug_assert!(todo.iter().map(|m| m.va).eq(want.iter().map(|m| m.va).filter(|va| !self.mapped.contains_key(va))));
            if !self.failed.is_empty() {
                todo.retain(|m| self.failed.get(&m.va) != Some(&m.leaf));
            }
            let made = if self.gather_on && exhausted.is_none() {
                self.gather_stretches(&mut *h, &mut todo, !full, &mut notes)
            } else {
                Vec::new()
            };
            // Every GPU cacheable leaf through its page's home.
            for m in todo.iter_mut().filter(|m| m.cached) {
                (m.h_mem, m.off, m.cached) = self.budget.homes.lock().place(m.h_mem, m.off, m.leaf.size);
            }
            let mut leaf_object_failures = 0usize;
            // Regions whose per-leaf objects had the fence carved for all of them at once.
            let mut carved: BTreeSet<u64> = BTreeSet::new();
            let mut batch_spans: Vec<(u64, u64)> = Vec::new();
            // The unit's leaves lost with a sparse object freed in this pass: the unit is
            // taken up again for them and for what the pass left unmapped.
            let mut again: Option<Vec<ToMap>> = None;
            'runs: for (r, inside) in self.by_container(&todo, coalesce(&todo)) {
                let items = &todo[r];
                let first = items[0];
                let rv = first.va & !(REGION - 1);
                let class = class_of(first.leaf.size);
                if let Some((olo, ohd, in_sparse)) = inside {
                    // Leaves over VA a sparse object holds: mapped into it. The RM keeps the
                    // rest of the object sparse and returns their VA to sparse at the unmap.
                    // Leaves over VA a run object still holds go into it the same way.
                    let pieces: Vec<&[ToMap]> = match self.coalesce {
                        true => vec![items],
                        false => items.chunks(1).collect(),
                    };
                    for piece in pieces {
                        let p0 = piece[0];
                        let len: u64 = piece.iter().map(|m| m.leaf.size).sum();
                        let mut unfit = false;
                        let refused = if exhausted.is_some() {
                            Some("the host is out of memory".to_string())
                        } else if self.budget.live() >= self.budget.limit {
                            Some(format!("the mapping budget of {} is reached", self.budget.limit))
                        } else {
                            let st = self.rm_map(&mut *h, ohd, &p0, len);
                            if crate::hostfloor::is_exhaustion(st) {
                                exhausted = Some(st);
                            }
                            // A block does not take the leaf (another page size): it is taken
                            // apart, and the leaf gets an object of its own.
                            unfit = st != sys::NV_OK
                                && exhausted.is_none()
                                && self.run_objs.get(&olo).is_some_and(|o| o.is_block(olo));
                            (st != sys::NV_OK).then(|| format!("the host refused the map {st:#x}"))
                        };
                        let Some(why) = refused else {
                            self.record_run(p0.va, len, ohd, p0.h_mem, false, piece, descs);
                            self.audit(&*h, &p0, &mut audit_left, &mut notes);
                            n_map += 1;
                            n_leaves += piece.len();
                            match self.run_obj_mut(p0.va, ohd) {
                                Some(o) => o.runs += 1,
                                None => {
                                    sp.inside += piece.len() as u64;
                                    self.sparse_stats.inside += piece.len() as u64;
                                }
                            }
                            continue;
                        };
                        if !in_sparse && !unfit {
                            // A plain object: the leaves fail as anywhere else.
                            self.stats.map_failed += piece.len() as u64;
                            n_fail += piece.len();
                            for m in piece {
                                self.failed.insert(m.va, m.leaf);
                            }
                            if logged < LOG_PER_SYNC {
                                logged += 1;
                                notes.push(format!(
                                    "shadow: map va {:#x} size {len:#x} ({} leaves) into its run object refused: {why} [host]",
                                    p0.va,
                                    piece.len()
                                ));
                            }
                            continue;
                        }
                        // Unmapped, the leaf's VA would read zero in its object: the object
                        // goes (its sparse VA is made again after the units), and its leaves
                        // and this one are mapped outside it.
                        let lost = match in_sparse {
                            true => self.free_sparse_whole(&mut *h, olo, true),
                            false => self.free_run_obj_whole(&mut *h, olo, true),
                        };
                        n_unmap += lost.len();
                        if in_sparse {
                            sp.freed += 1;
                            sp.cut += 1;
                            sp.cut_leaves += lost.len() as u64;
                            self.sparse_stats.cut += 1;
                            self.sparse_stats.cut_leaves += lost.len() as u64;
                            self.sparse_todo = true;
                        } else {
                            self.stats.blocks_broken += 1;
                        }
                        if logged < LOG_PER_SYNC {
                            logged += 1;
                            notes.push(format!(
                                "shadow: leaf va {:#x} size {len:#x} not mapped into the {} at {olo:#x}: {why}; the object is freed, {} leaf/leaves of it mapped again [host]",
                                p0.va,
                                if in_sparse { "sparse object" } else { "block" },
                                lost.len()
                            ));
                        }
                        let (mine, others): (Vec<ToMap>, Vec<ToMap>) =
                            lost.into_iter().partition(|m| m.va & !(REGION - 1) == u);
                        Self::map_again(others, pending, &mut work);
                        again = Some(mine);
                        break 'runs;
                    }
                    continue;
                }
                if exhausted.is_some() || leaf_object_failures >= LEAF_OBJECT_FAILURES_PER_REGION {
                    for m in items {
                        self.failed.insert(m.va, m.leaf);
                    }
                    n_exhausted += items.len();
                    continue;
                }
                if !self.regions.contains_key(&rv) {
                    // Set B and sparse VA both keep a region object out of the region.
                    let touches_b =
                        sparse_here || exclude.iter().any(|(lo, hi)| rv < *hi && rv + REGION > *lo);
                    // A pooled object of this region: taken back when its class fits,
                    // freed otherwise.
                    let mut reuse = None;
                    if let Some(reg) = self.pool.remove(&rv) {
                        match reg.handle {
                            Some(hd) if !touches_b && reg.class == class => {
                                self.calls.reused += 1;
                                reuse = Some(hd);
                            }
                            Some(hd) => {
                                self.free_virtual(&mut *h, hd);
                                self.stats.regions_freed += 1;
                            }
                            None => {}
                        }
                    }
                    let handle = if touches_b {
                        None
                    } else if reuse.is_some() {
                        reuse
                    } else {
                        let page = match class {
                            Class::Huge => Some(REGION),
                            Class::Small => None,
                        };
                        self.fence_carve(&mut *h, rv, rv + REGION);
                        match self.new_object(&mut *h, rv, REGION, page, false) {
                            Ok(hd) => {
                                self.stats.region_objects += 1;
                                Some(hd)
                            }
                            Err(st) => {
                                self.stats.regions_refused += 1;
                                if crate::hostfloor::is_exhaustion(st) {
                                    exhausted = Some(st);
                                }
                                if logged < LOG_PER_SYNC {
                                    logged += 1;
                                    notes.push(format!(
                                        "shadow: region {rv:#x} ({class:?}) object refused {st:#x}; {} [host]",
                                        if exhausted.is_some() {
                                            "the host is out of memory: no per-leaf fallback, the rest of this sync is left unmapped"
                                        } else {
                                            "per-leaf objects there"
                                        }
                                    ));
                                }
                                None
                            }
                        }
                    };
                    if exhausted.is_some() {
                        // Not recorded: the next sync tries the region object again.
                        for m in items {
                            self.failed.insert(m.va, m.leaf);
                        }
                        n_exhausted += items.len();
                        continue;
                    }
                    self.regions.insert(rv, Region { handle, class });
                }
                let region = self.regions[&rv].handle;
                // A region that holds sparse VA: the run gets one object of exactly its size
                // and one map. A single leaf, a region under set B and a refused object take
                // the per-leaf path below.
                if region.is_none()
                    && sparse_here
                    && self.coalesce
                    && items.len() > 1
                    && self.budget.live() < self.budget.limit
                    && !exclude.iter().any(|(lo, hi)| rv < *hi && rv + REGION > *lo)
                {
                    let len: u64 = items.iter().map(|m| m.leaf.size).sum();
                    self.fence_carve(&mut *h, first.va, first.va + len);
                    let st = match self.new_object(&mut *h, first.va, len, Some(first.leaf.size), true) {
                        Ok(hd) => match self.rm_map(&mut *h, hd, &first, len) {
                            sys::NV_OK => {
                                self.record_run(first.va, len, hd, first.h_mem, false, items, descs);
                                self.run_objs.insert(first.va, RunObj { end: first.va + len, handle: hd, runs: 1 });
                                self.sparse_stats.run_objects += 1;
                                self.audit(&*h, &first, &mut audit_left, &mut notes);
                                n_map += 1;
                                n_leaves += items.len();
                                continue;
                            }
                            st => {
                                self.free_virtual(&mut *h, hd);
                                st
                            }
                        },
                        Err(st) => st,
                    };
                    self.fence_back_range(&mut *h, first.va, first.va + len);
                    if crate::hostfloor::is_exhaustion(st) {
                        exhausted = Some(st);
                    }
                }
                if exhausted.is_some() {
                    for m in items {
                        self.failed.insert(m.va, m.leaf);
                    }
                    n_exhausted += items.len();
                    continue;
                }
                // Without a region object every leaf gets its own object and mapping.
                let pieces: Vec<&[ToMap]> = match region {
                    Some(_) if self.coalesce => vec![items],
                    _ => items.chunks(1).collect(),
                };
                // Per-leaf objects inside the fence: carve the fence once for every leaf of the
                // region this sync maps (the per-piece carve below then finds nothing to carve).
                // Only when every one of them will be tried, so no carved span is left
                // without its object.
                if region.is_none() && self.fence_span.is_some() && !carved.contains(&rv) {
                    let spans: Vec<(u64, u64)> = todo
                        .iter()
                        .filter(|m| m.va >= rv && m.va < rv + REGION)
                        .map(|m| (m.va, m.va + m.leaf.size))
                        .collect();
                    if spans.len() > 1
                        && exhausted.is_none()
                        && leaf_object_failures < LEAF_OBJECT_FAILURES_PER_REGION
                        && self.budget.live() + spans.len() <= self.budget.limit
                    {
                        self.fence_carve_many(&mut *h, &spans);
                        self.fence_batch_regions += 1;
                        batch_spans.extend(spans);
                    }
                    carved.insert(rv);
                }
                for piece in pieces {
                    if exhausted.is_some() || leaf_object_failures >= LEAF_OBJECT_FAILURES_PER_REGION {
                        for m in piece {
                            self.failed.insert(m.va, m.leaf);
                        }
                        n_exhausted += piece.len();
                        continue;
                    }
                    if self.budget.live() >= self.budget.limit {
                        n_budget += piece.len();
                        self.stats.over_budget += piece.len() as u64;
                        for m in piece {
                            self.failed.insert(m.va, m.leaf);
                        }
                        if !self.budget_logged {
                            self.budget_logged = true;
                            let line = format!(
                                "ERROR shadow: the device's mapping budget of {} live mappings is reached; set-A leaves from va {:#x} on are refused and never mapped (the guest's access faults on its own channel) [host protection]",
                                self.budget.limit, piece[0].va
                            );
                            crate::guest_log!("{line}");
                            notes.push(line);
                        }
                        continue;
                    }
                    let p0 = piece[0];
                    let len: u64 = piece.iter().map(|m| m.leaf.size).sum();
                    let (h_dma, own) = match region {
                        Some(hd) => (hd, false),
                        None => {
                            self.fence_carve(&mut *h, p0.va, p0.va + len);
                            match self.new_object(&mut *h, p0.va, len, Some(p0.leaf.size), true) {
                                Ok(hd) => {
                                    self.stats.leaf_objects += 1;
                                    (hd, true)
                                }
                                Err(st) => {
                                    self.stats.map_failed += 1;
                                    n_fail += 1;
                                    leaf_object_failures += 1;
                                    if crate::hostfloor::is_exhaustion(st) {
                                        exhausted = Some(st);
                                    }
                                    self.failed.insert(p0.va, p0.leaf);
                                    if logged < LOG_PER_SYNC {
                                        logged += 1;
                                        notes.push(format!(
                                            "shadow: map va {:#x} -> {:x?} size {:#x} refused: per-leaf VA object {st:#x} (VA collision with set B?) [host]",
                                            p0.va, p0.leaf.target, p0.leaf.size
                                        ));
                                    }
                                    continue;
                                }
                            }
                        }
                    };
                    let mut st = self.rm_map(&mut *h, h_dma, &p0, len);
                    if st == sys::NV_OK {
                        self.record_run(p0.va, len, h_dma, p0.h_mem, own, piece, descs);
                        self.audit(&*h, &p0, &mut audit_left, &mut notes);
                        n_map += 1;
                        n_leaves += piece.len();
                        continue;
                    }
                    if own {
                        self.free_virtual(&mut *h, h_dma);
                    }
                    if crate::hostfloor::is_exhaustion(st) {
                        // Out of memory: no leaf-by-leaf retry of the run (that was up to
                        // 512 refused calls); the whole run and the rest of the sync fail.
                        exhausted = Some(st);
                        self.stats.map_failed += piece.len() as u64;
                        n_fail += piece.len();
                        for m in piece {
                            self.failed.insert(m.va, m.leaf);
                        }
                        if logged < LOG_PER_SYNC {
                            logged += 1;
                            notes.push(format!(
                                "shadow: map va {:#x} size {len:#x} ({} leaves) refused {st:#x}: the host is out of memory; no leaf-by-leaf retry [host]",
                                p0.va,
                                piece.len()
                            ));
                        }
                        continue;
                    }
                    if piece.len() == 1 {
                        self.stats.map_failed += 1;
                        n_fail += 1;
                        self.failed.insert(p0.va, p0.leaf);
                        if logged < LOG_PER_SYNC {
                            logged += 1;
                            notes.push(format!(
                                "shadow: map va {:#x} -> {:x?} size {:#x} refused {st:#x} [host]",
                                p0.va, p0.leaf.target, p0.leaf.size
                            ));
                        }
                        continue;
                    }
                    // A coalesced map the host refused: leaf by leaf, as before coalescing.
                    for m in piece {
                        st = self.rm_map(&mut *h, h_dma, m, m.leaf.size);
                        if st == sys::NV_OK {
                            self.record_run(m.va, m.leaf.size, h_dma, m.h_mem, false, std::slice::from_ref(m), descs);
                            self.audit(&*h, m, &mut audit_left, &mut notes);
                            n_map += 1;
                            n_leaves += 1;
                        } else {
                            self.stats.map_failed += 1;
                            n_fail += 1;
                            self.failed.insert(m.va, m.leaf);
                            if logged < LOG_PER_SYNC {
                                logged += 1;
                                notes.push(format!(
                                    "shadow: map va {:#x} -> {:x?} size {:#x} refused {st:#x} [host]",
                                    m.va, m.leaf.target, m.leaf.size
                                ));
                            }
                        }
                    }
                }
            }
            // A leaf of a batched carve whose object or map the host refused: its span goes
            // back into the fence (the next sync's retry carves it again).
            for (a, b) in batch_spans {
                self.fence_back_range(&mut *h, a, b);
            }
            // A gather no map took (the host refused them all) is freed again.
            for g in made {
                self.gather_runs(g, 0);
                if self.budget.homes.lock().runs(g, 0) {
                    self.gathers_idle.push(g);
                }
            }
            self.free_idle_gathers(&mut *h);
            if let Some((t, leaves)) = converting {
                let us = t.elapsed().as_micros() as u64;
                sp.converted += 1;
                sp.converted_leaves += leaves;
                sp.converted_us = sp.converted_us.max(us);
                self.sparse_stats.converted += 1;
                self.sparse_stats.converted_leaves += leaves;
                self.sparse_stats.converted_max_us = self.sparse_stats.converted_max_us.max(us);
            }
            if let Some(mine) = again {
                for m in mine {
                    also_want(&mut want, m);
                }
                work.push_back(Work {
                    unit: u,
                    want,
                    full: false,
                });
            }
        }
        // The sparse objects the guest's ranges still lack, now that the leaves the guest
        // turned sparse are unmapped and their objects gone.
        if self.sparse_todo && exhausted.is_none() {
            let mut h = hm.lock().unwrap();
            self.alloc_sparse(&mut *h, &mut sp, &mut notes);
        }
        if !self.gather_holds.is_empty() {
            let mut h = hm.lock().unwrap();
            self.release_holds(&mut *h);
        }
        let sparse_note = (sp.made + sp.freed + sp.refused + sp.converted + sp.cut + sp.blocked > 0).then(|| {
            let held: Vec<(u64, u64)> = self.sparse.iter().map(|(lo, o)| (*lo, o.end)).collect();
            format!(
                "shadow: sparse: shadow VAS {:#x}: {} guest range(s) of {:#x} bytes; mirrored by {} sparse object(s) over {:#x} bytes (read zero, writes dropped), {:#x} bytes not mirrored (they fault); this sync: {} made, {} freed, {} refused, {} leaf/leaves mapped into them, {} region or run object(s) replaced ({} leaves unmapped for at most {} us), {} object(s) cut ({} leaves mapped again), {} piece(s) left for the next sync [diagnostic]",
                self.vas,
                self.sparse_want.len(),
                bytes_of(&self.sparse_want),
                self.sparse.len(),
                bytes_of(&held),
                bytes_of(&subtract(&self.sparse_want, &held)),
                sp.made,
                sp.freed,
                sp.refused,
                sp.inside,
                sp.converted,
                sp.converted_leaves,
                sp.converted_us,
                sp.cut,
                sp.cut_leaves,
                sp.blocked,
            )
        });
        // The invalidate the deferred calls owe, before the worker reports the plan done.
        if self.tlb_owed {
            let h = hm.lock().unwrap();
            self.settle(&*h);
        }
        // A ZCULL lease that waited for its range is bound once this plan mapped it.
        if self.zcull.waiting() {
            let h = hm.lock().unwrap();
            let mapped = &self.mapped;
            let n = self.zcull.settle(&*h, &|lo, hi| covered_in(mapped, lo, hi));
            self.zcull_notes.extend(n);
        }
        if self.budget.live() < self.budget.limit {
            self.budget_logged = false;
        }
        if let Some(st) = exhausted {
            self.stats.exhausted += n_exhausted as u64;
            self.stats.exhausted_syncs += 1;
            notes.push(format!(
                "shadow: the host answered {st:#x} (out of memory or below the host VRAM floor): {n_exhausted} leaf/leaves left unmapped in this sync without an RM call; they are retried when the guest changes them [host protection]"
            ));
        } else if n_exhausted > 0 {
            self.stats.exhausted += n_exhausted as u64;
            notes.push(format!(
                "shadow: {n_exhausted} leaf/leaves left unmapped after {LEAF_OBJECT_FAILURES_PER_REGION} refused per-leaf objects in their region [host]"
            ));
        }
        let us_apply = t0.elapsed().as_micros();
        let us = plan.walk_us + us_apply;
        self.stats.syncs += 1;
        if plan.full {
            self.stats.full_walks += 1;
        }
        if plan.sys_nodes > 0 {
            self.stats.sys_syncs += 1;
            self.stats.sys_nodes += plan.sys_nodes as u64;
        }
        self.stats.table_reads += plan.reads as u64;
        self.stats.units_diffed += plan.units.len() as u64;
        self.stats.refused = plan.refused_total;
        self.stats.max_sync_us = self.stats.max_sync_us.max(us);
        self.stats.total_sync_us += us;
        let mut settle_notes = std::mem::take(&mut self.settle_notes);
        settle_notes.append(&mut self.fence_notes);
        settle_notes.append(&mut self.zcull_notes);
        let changed = n_unmap > 0
            || n_map > 0
            || n_fail > 0
            || n_budget > 0
            || logged > 0
            || sparse_note.is_some()
            || !plan.notes.is_empty()
            || !settle_notes.is_empty();
        let line = (!self.quiet).then(|| {
            format!(
                "shadow: sync {} leaves walked{} in {} unit(s), {} table read(s){} ({} set-A, {} set-B excluded, {} refused now) -> {n_unmap} unmapped, {n_leaves} mapped in {n_map} call(s), {n_fail} failed, {n_budget} over budget; mirrored {} leaves in {} RM mapping(s) ({} before), {} region object(s) + {} leaf object(s) + {} pooled; device live maps {}/{}; totals: {} maps ({} leaves), {} unmaps ({} partial, {} failed), {} map-failed, {} over budget, {} refused, {} region(s) refused; walk {} us, apply {us_apply} us{}, sync {us} us; {}{}; {}",
                plan.walked,
                if plan.full { " [full walk]" } else { "" },
                plan.units.len(),
                plan.reads,
                if plan.truncated { " [TRUNCATED at a walk cap]" } else { "" },
                plan.want,
                plan.excluded,
                plan.refused_now,
                self.mapped.len(),
                self.runs.len(),
                live0,
                self.regions.values().filter(|r| r.handle.is_some()).count(),
                self.runs.values().filter(|r| r.own_object).count(),
                self.pool.len(),
                self.budget.live(),
                self.budget.limit,
                self.stats.maps,
                self.stats.leaves_mapped,
                self.stats.unmaps,
                self.stats.partial_unmaps,
                self.stats.unmap_failed,
                self.stats.map_failed,
                self.stats.over_budget,
                self.stats.refused,
                self.stats.regions_refused,
                plan.walk_us,
                if plan.queued_us > 0 { format!(" after {} us in the worker's queue", plan.queued_us) } else { String::new() },
                self.calls.since(&calls0).line(),
                if self.defer_tlb { " [TLB deferred]" } else { "" },
                self.stats.extents(),
            )
        });
        let mut out: Vec<String> = line.into_iter().collect();
        out.extend(plan.notes.iter().cloned());
        out.extend(settle_notes);
        out.extend(notes);
        out.extend(sparse_note);
        (changed, out)
    }

    /// One `RM_MAP_MEMORY_DMA` of `len` bytes from `m`'s backing at `m.va`, deferred when
    /// the switch is on (the VAS then owes an invalidate).
    fn rm_map<H: ShadowHost>(&mut self, h: &mut H, h_dma: u32, m: &ToMap, len: u64) -> u32 {
        let t0 = Instant::now();
        let mut cached = m.cached;
        if cached && self.own.is_some() && !self.l2_evicted {
            let st = h.before_own_cacheable_map();
            self.l2_evicted = st == sys::NV_OK;
            if !self.l2_evicted {
                crate::guest_log!("ERROR: the L2 evict before a cacheable map failed twice (status {st:#x}): va {:#x} is mapped uncached", m.va);
                cached = false;
            }
        }
        let st = match &mut self.own {
            Some(own) => match h.backing(m.h_mem, m.off, len, m.snoop) {
                Some(b) => {
                    let kind = m.map_kind.unwrap_or(KIND_GENERIC);
                    own.map(h, m.va, len, m.leaf.size, b, owntables::Attr { kind, cached, prot: m.leaf.prot }).err().unwrap_or(sys::NV_OK)
                }
                None => sys::NV_ERR_INVALID_ADDRESS as u32,
            },
            None => h.map_dma_fixed(
                h_dma,
                m.h_mem,
                m.off,
                len,
                m.va,
                page_size_flag(m.leaf.size),
                m.snoop,
                m.map_kind,
                self.defer_tlb,
                m.cached,
            ),
        };
        if cached && st == sys::NV_OK {
            self.stats.cached_maps += 1;
            self.stats.cached_bytes += len;
            for (total, n) in CACHEABLE_MAPS.iter().zip([1, len / m.leaf.size, len]) {
                total.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
            }
        }
        self.calls.add(Call::Map, t0);
        self.tlb_owed |= self.defer_tlb;
        st
    }

    /// D16b invariant (a), sampled: read back the host PTE of a vidmem run just mapped from
    /// the slice with a compressible guest kind (mapped compressible or downgraded) and
    /// check its kind and comptag line against the slice (compslice.rs
    /// `Policy::check_pte`). At most `left` samples; none once the host refused the control
    /// (it is test-only on the host RM). A violation stops compressible maps device-wide
    /// and is an ERROR.
    fn audit<H: ShadowHost>(&mut self, h: &H, m: &ToMap, left: &mut usize, notes: &mut Vec<String>) {
        // Our own PTE carries the line of its page by construction (owntables.rs `pte`).
        let Some(p) = self.comp.clone().filter(|_| self.own.is_none()) else {
            return;
        };
        let (Target::Fb(_), false, Some(kind)) = (m.leaf.target, m.snoop, m.map_kind) else {
            return;
        };
        if *left == 0 || !compslice::compressible(m.leaf.kind) || !p.audit_wanted() {
            return;
        }
        *left -= 1;
        let blocks = match h.pte_info(self.vas, m.va) {
            Ok(b) => b,
            Err(st) => {
                if let Some(l) = p.audit_refused(st) {
                    eprintln!("vfio-user-nvgpu: {l}");
                    notes.push(l);
                }
                return;
            }
        };
        p.audit_answered();
        match p.check_pte(&blocks, m.leaf.size, m.off, kind) {
            Ok(true) => {}
            Ok(false) => {
                if p.kind_mismatch() {
                    notes.push(format!(
                        "WARN compression: the host PTE at va {:#x} carries another kind than the override {kind:#x} (the host changed it) [D16b]",
                        m.va
                    ));
                }
            }
            Err(v) => {
                let what = format!(
                    "shadow VAS {:#x} va {:#x} (slice offset {:#x}, {:#x}-byte page, guest kind {:#x}): {v}",
                    self.vas, m.va, m.off, m.leaf.size, m.leaf.kind
                );
                let line = p.violation(&what).unwrap_or_else(|| {
                    format!("ERROR compression: host PTE audit violation: {what} [D16b invariant (a)]")
                });
                crate::guest_log!("{line}");
                notes.push(line);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_run(
        &mut self,
        va: u64,
        len: u64,
        h_dma: u32,
        h_mem: u32,
        own: bool,
        piece: &[ToMap],
        descs: &[(u32, u64, u64)],
    ) {
        self.runs.insert(
            va,
            Run {
                size: len,
                h_dma,
                h_mem,
                own_object: own,
                off: piece[0].off,
                snoop: piece[0].snoop,
                cached: piece[0].cached,
            },
        );
        self.budget.add(1);
        if piece[0].cached {
            self.budget.homes.lock().mapped(h_mem, piece[0].off, len);
        } else {
            self.gather_runs(h_mem, 1);
        }
        for m in piece {
            self.mapped.insert(
                m.va,
                MappedLeaf {
                    leaf: m.leaf,
                    run: va,
                    map_kind: m.map_kind,
                },
            );
        }
        self.stats.maps += 1;
        self.stats.leaves_mapped += piece.len() as u64;
        let t = piece[0].leaf.target;
        self.stats.note_mapped(&t, len, h_mem, descs);
    }

    pub fn summary(&self) -> String {
        let s = &self.stats;
        format!(
            "{} syncs ({} skipped clean, {} full walks, {} with tables in guest sysmem re-read ({} node(s)), {} table reads, {} units diffed; max {} us, total {} ms), {} maps ({} leaves), {} unmaps ({} partial, {} failed), {} map-failed, {} over budget, {} left unmapped on an exhausted host in {} sync(s), {} refused by the filter, {} region objects ({} freed, {} of them whole with {} mappings, {} refused, {} pooled), {} per-leaf objects, {} block(s) over {} regions ({} emptied whole, {} taken apart), {} gather descriptor(s) for {} leaves ({} refused, {} live); {} leaves in {} RM mappings at the end; {}; TLB invalidation {}{}; {}",
            s.syncs,
            s.skipped,
            s.full_walks,
            s.sys_syncs,
            s.sys_nodes,
            s.table_reads,
            s.units_diffed,
            s.max_sync_us,
            s.total_sync_us / 1000,
            s.maps,
            s.leaves_mapped,
            s.unmaps,
            s.partial_unmaps,
            s.unmap_failed,
            s.map_failed,
            s.over_budget,
            s.exhausted,
            s.exhausted_syncs,
            s.refused,
            s.region_objects,
            s.regions_freed,
            s.bulk_frees,
            s.bulk_runs,
            s.regions_refused,
            self.pool.len(),
            s.leaf_objects,
            s.blocks,
            s.block_units,
            s.blocks_emptied,
            s.blocks_broken,
            s.gathers,
            s.gathered_leaves,
            s.gathers_refused,
            self.gathers.len(),
            self.mapped.len(),
            self.runs.len(),
            self.calls.line(),
            if self.defer_tlb { "deferred" } else { "per call" },
            if s.invalidate_failed > 0 {
                format!(" ({} invalidate(s) FAILED)", s.invalidate_failed)
            } else {
                String::new()
            },
            s.extents()
        ) + &self.comp.as_ref().map(|p| format!("; {}", p.summary())).unwrap_or_default()
            + &self.fence_span.map(|_| self.fence_line()).unwrap_or_default()
            + &if self.sparse_stats != SparseStats::default() { self.sparse_line() } else { Default::default() }
            + &self
                .own
                .as_ref()
                .map(owntables::Tables::line)
                .or_else(|| self.own_line.clone())
                .map(|l| format!("; {l}"))
                .unwrap_or_default()
    }

    /// The fence's work for the summary: pieces freed for regions (of them in batched carves),
    /// ranges put back, placeholders refused, pieces live.
    fn fence_line(&self) -> String {
        format!(
            "; fence: {} piece(s) freed ({} in batched carves of {} region(s)), {} put back, {} refused, {} live",
            self.fence_stats.0,
            self.fence_batched,
            self.fence_batch_regions,
            self.fence_stats.1,
            self.fence_stats.2,
            self.fence.len()
        )
    }

    /// Free the shadow VAS incrementally: unmap its runs `TEARDOWN_BATCH` at a time with
    /// a pause after each batch (every NVOS47 takes the host GPU lock only for itself),
    /// then free its virtual objects the same way, then the VAS. Returns one line.
    pub fn free<H: ShadowHost>(mut self, hm: &std::sync::Mutex<H>) -> String {
        let t0 = Instant::now();
        let mut steps = 0usize;
        while !self.teardown_step(hm) {
            steps += 1;
            std::thread::sleep(TEARDOWN_PAUSE);
        }
        self.teardown_line(steps + 1, t0.elapsed().as_millis())
    }

    /// One bounded step of the incremental teardown: unmap up to `TEARDOWN_BATCH` runs
    /// (deferred, then one invalidate), or free up to `TEARDOWN_BATCH` virtual objects (the
    /// regions, the pooled regions and the per-leaf objects), or finally the VAS. The host
    /// RM lock is held for the step only. Returns true when everything is freed.
    pub fn teardown_step<H: ShadowHost>(&mut self, hm: &std::sync::Mutex<H>) -> bool {
        let mut h = hm.lock().unwrap();
        self.tearing_down = true;
        if self.teardown_calls0.is_none() {
            self.teardown_calls0 = Some(self.calls);
        }
        // No host context may still save into this VAS (its channels were freed before; a
        // lease left over is taken back before the first mapping goes).
        self.zcull_before_unmap(&*h, 0, u64::MAX);
        if !self.sparse.is_empty() {
            // Sparse objects whole, with the mappings made into them: about TEARDOWN_BATCH
            // mappings or objects per step.
            let objs: Vec<(u64, SparseObj)> = self.sparse.iter().map(|(lo, o)| (*lo, *o)).collect();
            let mut taken = 0usize;
            for (lo, o) in objs {
                let n = self.runs.range(lo..o.end).filter(|(_, r)| r.h_dma == o.handle).count();
                if taken > 0 && taken + n + 1 > TEARDOWN_BATCH {
                    break;
                }
                self.free_sparse_whole(&mut *h, lo, false);
                self.teardown_unmapped += n;
                self.teardown_bulk += n;
                self.teardown_freed += 1;
                taken += n + 1;
            }
            return false;
        }
        if !self.runs.is_empty() && self.bulk_on {
            // Region objects whole, with their mappings: about TEARDOWN_BATCH mappings per
            // step, at least one object.
            let regs: Vec<(u64, u32)> = self
                .regions
                .iter()
                .filter_map(|(u, r)| r.handle.map(|hd| (*u, hd)))
                .filter(|(u, _)| self.runs.range(*u..*u + REGION).next().is_some())
                .collect();
            let mut taken = 0usize;
            for (u, hd) in regs {
                let n = self.runs.range(u..u + REGION).count();
                if taken > 0 && taken + n > TEARDOWN_BATCH {
                    break;
                }
                self.free_region_whole(&mut *h, u, hd);
                self.teardown_unmapped += n;
                self.teardown_bulk += n;
                self.teardown_freed += 1;
                taken += n;
            }
            if taken > 0 {
                return false;
            }
        }
        if !self.runs.is_empty() {
            let batch: Vec<(u64, Run)> = self.runs.iter().take(TEARDOWN_BATCH).map(|(v, r)| (*v, *r)).collect();
            for (va, run) in batch {
                if self.rm_unmap(&mut *h, &run, va, run.size) != sys::NV_OK {
                    self.stats.unmap_failed += 1;
                }
                if run.own_object {
                    self.teardown_objects.push(run.h_dma);
                }
                self.runs.remove(&va);
                self.run_gone(&run);
                self.budget.add(-1);
                self.teardown_unmapped += 1;
            }
            self.settle(&*h);
            self.free_idle_gathers(&mut *h);
            return false;
        }
        self.mapped.clear();
        if !self.regions.is_empty() || !self.pool.is_empty() {
            let rs: Vec<u64> = self.regions.keys().copied().collect();
            for r in rs {
                if let Some(hd) = self.regions.remove(&r).and_then(|reg| reg.handle) {
                    self.teardown_objects.push(hd);
                }
            }
            let ps: Vec<u64> = self.pool.keys().copied().collect();
            for r in ps {
                if let Some(hd) = self.pool.remove(&r).and_then(|reg| reg.handle) {
                    self.teardown_objects.push(hd);
                }
            }
        }
        let fenced: Vec<u32> = std::mem::take(&mut self.fence)
            .into_values()
            .map(|(_, hd)| hd)
            .collect();
        self.teardown_objects.extend(fenced);
        // The run objects: their mappings are unmapped by now.
        let run_objs = std::mem::take(&mut self.run_objs);
        self.teardown_objects.extend(run_objs.into_values().map(|o| o.handle));
        if !self.teardown_objects.is_empty() {
            let n = self.teardown_objects.len().min(TEARDOWN_BATCH);
            for o in self.teardown_objects.drain(..n).collect::<Vec<_>>() {
                self.free_virtual(&mut *h, o);
                self.teardown_freed += 1;
            }
            return false;
        }
        let left: Vec<u32> = std::mem::take(&mut self.gathers).into_keys().collect();
        self.gathers_idle.extend(left);
        self.free_idle_gathers(&mut *h);
        if self.vas != 0 {
            self.settle(&*h);
            // The session holds on to the VA space.
            self.uvm = None;
            if let Some(own) = &self.own {
                own.restore_root();
            }
            let t0 = Instant::now();
            let freed = h.free_object(self.vas);
            self.calls.add(Call::ObjectFree, t0);
            if let Some(own) = self.own.take() {
                self.own_line = Some(own.line());
                // A VA space the RM kept still walks them.
                if freed.is_ok() {
                    h.return_chunks(own.into_chunks());
                }
            }
            self.vas = 0;
        }
        true
    }

    pub fn teardown_line(&self, steps: usize, ms: u128) -> String {
        format!(
            "incremental teardown: {} RM mapping(s) unmapped ({} with their region object, {} failed) and {} virtual object(s) freed in {steps} step(s) of at most {TEARDOWN_BATCH} mappings, the host RM lock released between steps, TLB invalidation {}, {ms} ms in total; {}",
            self.teardown_unmapped,
            self.teardown_bulk,
            self.stats.unmap_failed,
            self.teardown_freed,
            if self.defer_tlb { "deferred to one per step" } else { "per call" },
            self.calls.since(&self.teardown_calls0.unwrap_or_default()).line()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod hostile;

    const BASE: u64 = 0x1_0000_0000;
    const END: u64 = 0x2_0000_0000;

    #[test]
    fn the_filter_needs_the_whole_leaf_inside() {
        let descs = [(7u32, 0x7fff_0000_0000u64, 0x4000_0000u64)];
        assert_eq!(
            resolve_leaf(&Target::Fb(BASE), 0x1000, 0, BASE, END, &descs, None),
            Resolved::Vidmem { offset: 0 }
        );
        // A 2 MiB page that starts inside and ends past the reservation is refused.
        assert!(matches!(
            resolve_leaf(&Target::Fb(END - 0x1000), REGION, 0, BASE, END, &descs, None),
            Resolved::Refused(_)
        ));
        assert!(matches!(
            resolve_leaf(&Target::Fb(BASE - 0x1000), 0x1000, 0, BASE, END, &descs, None),
            Resolved::Refused(_)
        ));
        assert_eq!(
            resolve_leaf(&Target::Sys(0x7fff_0000_1000), 0x1000, 0, BASE, END, &descs, None),
            Resolved::Sysmem {
                h_mem: 7,
                offset: 0x1000
            }
        );
        assert!(matches!(
            resolve_leaf(&Target::Sys(0x7fff_3fff_f000), 0x1_0000, 0, BASE, END, &descs, None),
            Resolved::Refused(_)
        ));
        // The address rule is the same for a compressible kind.
        assert!(matches!(
            resolve_leaf(&Target::Fb(END), 0x1_0000, 0x08, BASE, END, &descs, None),
            Resolved::Refused(_)
        ));
    }

    /// D16: without compression no compressible kind reaches the host, whatever the size and
    /// the backing; the leaf is mapped with the uncompressed twin.
    #[test]
    fn without_compression_a_compressible_kind_is_mapped_as_its_twin() {
        for (kind, twin) in
            [(0x08, 0x06), (0x09, 0x06), (0x0A, 0x02), (0x0B, 0x01), (0x0C, 0x03), (0x0D, 0x04), (0x0E, 0x05)]
        {
            for (size, vid) in [(0x1000, None), (0x1_0000, Some(0)), (REGION, Some(REGION))] {
                let (k, why) = map_kind(kind, size, vid, None).unwrap();
                assert_eq!(k, Some(twin), "kind {kind:#x}");
                assert!(why.is_some());
            }
        }
        for kind in 0x00..=0x06 {
            assert_eq!(map_kind(kind, 0x1000, Some(0), None), Ok((Some(kind), None)));
        }
    }

    fn tm(va: u64, pa: u64, size: u64, kind: u8, h: u32) -> ToMap {
        ToMap {
            va,
            leaf: Leaf {
                target: Target::Fb(pa),
                size,
                kind,
                cached: false,
                prot: 0,
            },
            h_mem: h,
            off: pa - BASE,
            snoop: false,
            map_kind: kind_override(kind),
            cached: false,
        }
    }

    #[test]
    fn contiguous_leaves_coalesce_inside_a_region_only() {
        let k = 0x06;
        let items = vec![
            tm(0x1000, BASE + 0x5000, 0x1000, k, 1),
            tm(0x2000, BASE + 0x6000, 0x1000, k, 1), // contiguous: same run
            tm(0x3000, BASE + 0x9000, 0x1000, k, 1), // PA jumps: new run
            tm(0x4000, BASE + 0xA000, 0x1000, 0x00, 1), // kind differs: new run
            tm(0x5000, BASE + 0xB000, 0x1000, 0x00, 2), // backing differs: new run
            tm(REGION - 0x1000, BASE + 0x10_0000, 0x1000, k, 1),
            tm(REGION, BASE + 0x10_1000, 0x1000, k, 1), // crosses the region: new run
            tm(REGION + 0x1000, BASE + 0x10_2000, 0x1_0000, k, 1), // page size differs
        ];
        let runs = coalesce(&items);
        assert_eq!(runs, vec![0..2, 2..3, 3..4, 4..5, 5..6, 6..7, 7..8]);
        // 512 contiguous 4 KiB leaves of one region are one run.
        let many: Vec<ToMap> = (0..512u64)
            .map(|i| tm(0x40_0000 + i * 0x1000, BASE + 0x80_0000 + i * 0x1000, 0x1000, k, 1))
            .collect();
        assert_eq!(coalesce(&many), vec![0..512]);
    }

    #[test]
    fn regions_are_fixed_2mib_and_never_mix_classes() {
        assert_eq!(class_of(0x1000), Class::Small);
        assert_eq!(class_of(0x1_0000), Class::Small);
        assert_eq!(class_of(REGION), Class::Huge);
        assert_eq!(0x100_04e0_1000u64 & !(REGION - 1), 0x100_04e0_0000);
    }

    #[test]
    fn a_leaf_on_a_bar1_pool_page_is_mirrored_to_the_pool_page() {
        // P21 design H (bar1pool.rs): the plan maps a leaf on a remapped page at its pool
        // page, splits a big leaf around it, and re-diffs when only the remap changed.
        let mut fb = FakeFb::new(END + (64 << 20));
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64| ((a >> 12) << 8) | 1 | (6u64 << 56);
        let (root, pd2, pd1, pd0, pt, bt) = (
            BASE,
            BASE + 0x1000,
            BASE + 0x2000,
            BASE + 0x3000,
            BASE + 0x4000,
            BASE + 0x5000,
        );
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0, ((bt >> 8) << 4) | 0b010);
        fb.write_u64(pd0 + 8, vid(pt));
        let x = BASE + 0x10_0000;
        fb.write_u64(pt + 8, pte(x)); // VA 0x1000 -> X (4 KiB)
        fb.write_u64(bt + 8, pte(BASE + 0x20_0000)); // VA 0x10000 -> 64 KiB
        let pool0 = END - (8 << 20);
        fb.set_bar1_pool(0, pool0, 4 << 20, (BASE, pool0));
        let mem = GuestMemory::new();
        let mut front = ShadowFront::new(root);
        let want = |plan: &Plan| -> Vec<(u64, Target, u64, u64)> {
            plan.units
                .iter()
                .flat_map(|(_, w)| w.iter().map(|m| (m.va, m.leaf.target, m.leaf.size, m.off)))
                .collect()
        };
        let p = front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        assert_eq!(want(&p)[0], (0x1000, Target::Fb(x), 0x1000, x - BASE));
        assert!(front.plan(&fb, &mem, BASE, END, 1, &[], &[]).is_none());
        // X and one page of the big leaf move into the pool; the pool poll asks the root
        // to re-diff.
        {
            let mut g = fb.pool_mut();
            let pool = g.as_mut().unwrap();
            pool.table.install(0x3000, x, (BASE, pool0)).unwrap();
            pool.table.install(0x4000, BASE + 0x20_2000, (BASE, pool0)).unwrap();
            pool.rediff.insert(root);
        }
        assert!(front.needs_sync(&fb, &[]));
        let p = front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        let w = want(&p);
        assert_eq!(w.len(), 17);
        assert_eq!(w[0], (0x1000, Target::Fb(pool0 + 0x3000), 0x1000, pool0 + 0x3000 - BASE));
        assert_eq!(w[1], (0x10000, Target::Fb(BASE + 0x20_0000), 0x1000, 0x20_0000));
        assert_eq!(w[3], (0x12000, Target::Fb(pool0 + 0x4000), 0x1000, pool0 + 0x4000 - BASE));
        // The split leaves coalesce around the pool page.
        let items: Vec<ToMap> = p.units.iter().flat_map(|(_, w)| w.iter().copied()).collect();
        assert_eq!(coalesce(&items[1..]).len(), 3);
        assert!(!front.needs_sync(&fb, &[]));
        assert!(p.ghosts.is_empty(), "a re-diff takes nothing out of the walk");
        // The guest drops VA 0x1000: the plan names X by its guest address as taken out of
        // the walk; the host maps it until the plan is applied (bar1-pool.md §14).
        fb.write_u64(pt + 8, 0);
        let p = front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        assert_eq!(p.ghosts, vec![(x, x + 0x1000)]);
    }

    /// The Xid 31 of 2026-09-24 (llm/design/vfio/memory-model.md §2, "The alias in the
    /// device"): a pinned host buffer whose pages the guest placed in the 2 MiB rounding of
    /// its swiotlb alias carries PTEs at alias IOVAs (0xf0_xxxx_x000). Without the guest's
    /// aliases the filter refuses those leaves, the shadow has no PTE there and the copy
    /// engine faults (FAULT_PTE); with them the leaf maps from the registered descriptor
    /// at the page's own offset, and a leaf outside every range stays refused.
    #[test]
    fn gpa_shadow_refuses_unmapped_addresses_equal_to_host_iovas() {
        let mut fb = FakeFb::new(END + (64 << 20));
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let sys = |a: u64| ((a >> 12) << 8) | 0b101 | (6u64 << 56);
        let (root, pd2, pd1, pd0, pt) = (BASE, BASE + 0x1000, BASE + 0x2000, BASE + 0x3000, BASE + 0x4000);
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0 + 8, vid(pt));
        fb.write_u64(pt + 8, sys(0));
        fb.write_u64(pt + 16, sys(0x100000));
        fb.write_u64(pt + 24, sys(0x7f00_0000_0000));
        let low = crate::dmamap::DmaRange { gpa: 0, iova: 0x100000, size: 0x1000 };
        let high = crate::dmamap::DmaRange { gpa: 0x100000, iova: 0x7f00_0000_0000, size: 0x1000 };
        let mut mem = GuestMemory::new();
        mem.set_gpa_mode(true);
        mem.set_table(Some(crate::dmamap::DmaTable::for_gpa_guest(vec![low, high]).unwrap()));
        let want = |p: &Plan| p.units.iter().flat_map(|(_, w)|
            w.iter().map(|m| (m.va, m.h_mem, m.off))).collect::<Vec<_>>();
        let descs = [(7, low.iova, low.size), (8, high.iova, high.size)];
        let p = ShadowFront::new(root).plan(&fb, &mem, BASE, END, 1, &[], &descs).unwrap();
        assert_eq!(want(&p), vec![(0x1000, 7, 0), (0x2000, 8, 0)]);
        assert_eq!(p.refused_now, 1);
        // GPA 0x100000 is gone, while GPA 0 still uses that host IOVA.
        mem.set_table(Some(crate::dmamap::DmaTable::for_gpa_guest(vec![low]).unwrap()));
        let p = ShadowFront::new(root).plan(&fb, &mem, BASE, END, 1, &[], &descs[..1]).unwrap();
        assert_eq!(want(&p), vec![(0x1000, 7, 0)]);
        assert_eq!(p.refused_now, 2);
    }

    #[test]
    fn a_leaf_at_the_guest_alias_maps_from_the_registered_descriptor() {
        let mut fb = FakeFb::new(END + (64 << 20));
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let sys = |a: u64| ((a >> 12) << 8) | 0b101 | (6u64 << 56);
        let (root, pd2, pd1, pd0, pt) = (BASE, BASE + 0x1000, BASE + 0x2000, BASE + 0x3000, BASE + 0x4000);
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0 + 8, vid(pt));
        fb.write_u64(pt + 8, sys(0x7fff_0000_1000)); // VA 0x1000: a registered IOVA
        fb.write_u64(pt + 16, sys(0xF0_0000_1000)); // VA 0x2000: the alias of GPA 0x20_1000
        fb.write_u64(pt + 24, sys(0xF0_0040_0000)); // VA 0x3000: past the alias entry
        let dev = crate::dmamap::DmaTable::parse("0:7fff00000000:40000000").unwrap();
        let guest = dev.with_alias(0x20_0000, 0x1000, crate::dmamap::LOW_ALIAS_IOVA).unwrap();
        let descs = [(7u32, 0x7fff_0000_0000u64, 0x4000_0000u64)];
        let want = |plan: &Plan| -> Vec<(u64, u32, u64, bool)> {
            plan.units
                .iter()
                .flat_map(|(_, w)| w.iter().map(|m| (m.va, m.h_mem, m.off, m.snoop)))
                .collect()
        };
        let mut mem = GuestMemory::new();
        mem.set_table(Some(dev.clone()));
        // Before: only the registered IOVA maps.
        let p = ShadowFront::new(root)
            .plan(&fb, &mem, BASE, END, 1, &[], &descs)
            .unwrap();
        assert_eq!(want(&p), vec![(0x1000, 7, 0x1000, true)]);
        assert_eq!(p.refused_now, 2);
        // With the guest's aliases: the alias leaf maps at GPA 0x20_1000's offset.
        mem.set_aliases(dev.aliases_of(&guest).unwrap());
        let p = ShadowFront::new(root)
            .plan(&fb, &mem, BASE, END, 1, &[], &descs)
            .unwrap();
        assert_eq!(want(&p), vec![(0x1000, 7, 0x1000, true), (0x2000, 7, 0x20_1000, true)]);
        assert_eq!(p.refused_now, 1);
        // The leaf keeps the guest's address as its identity for the diff.
        let t = p.units[0].1[1].leaf.target;
        assert_eq!(t, Target::Sys(0xF0_0000_1000));
        let mut st = ShadowStats::default();
        st.note_mapped(&t, 0x1000, 7, &descs);
        assert_eq!(st.sys_chunks.get(&0x7fff_0000_0000), Some(&1));
    }

    /// `LVFIO_SYSMEM_GPU_CACHE`: a guest-RAM leaf is mapped GPU cacheable exactly when
    /// the switch is on and the guest PTE is not volatile; a volatile neighbour is its own
    /// RM mapping; a change of the bit alone maps the leaf again; video memory is never
    /// asked cacheable.
    #[test]
    fn guest_ram_is_mapped_gpu_cacheable_where_the_guest_pte_is_not_volatile() {
        let mut fb = FakeFb::new(END + (64 << 20));
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let sys = |a: u64| ((a >> 12) << 8) | 0b101 | (6u64 << 56);
        let (root, pd2, pd1, pd0, pt) = (BASE, BASE + 0x1000, BASE + 0x2000, BASE + 0x3000, BASE + 0x4000);
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0 + 8, vid(pt));
        fb.write_u64(pt + 8, sys(0x7fff_0000_1000)); // VA 0x1000: cached
        fb.write_u64(pt + 16, sys(0x7fff_0000_2000)); // VA 0x2000: cached
        fb.write_u64(pt + 24, sys(0x7fff_0000_3000) | 0x8); // VA 0x3000: volatile
        fb.write_u64(pt + 32, ((BASE + 0x10_0000) >> 12) << 8 | 1 | (6u64 << 56)); // VA 0x4000: video
        let mut mem = GuestMemory::new();
        mem.set_table(Some(crate::dmamap::DmaTable::parse("0:7fff00000000:40000000").unwrap()));
        let descs = [(7u32, 0x7fff_0000_0000u64, 0x4000_0000u64)];
        let flags = |p: &Plan| -> Vec<(u64, bool)> {
            p.units.iter().flat_map(|(_, w)| w.iter().map(|m| (m.va, m.leaf.cached))).collect()
        };
        // Off: nothing is asked cacheable, and the three guest-RAM leaves are one mapping.
        let mut off = ShadowFront::new(root);
        off.sys_cache = false;
        let p = off.plan(&fb, &mem, BASE, END, 1, &[], &descs).unwrap();
        assert!(flags(&p).iter().all(|(_, c)| !c), "{:?}", flags(&p));
        let host = Mutex::new(FakeHost::default());
        sv(true, true).apply(&host, &p, &descs);
        let h = host.lock().unwrap();
        assert!(h.cached.borrow().is_empty());
        assert!(h.calls(Call::Map).iter().any(|m| (m.va, m.len) == (0x1000, 0x3000)));
        drop(h);
        // On: the two leaves without the volatile bit, in one cacheable mapping.
        let mut front = ShadowFront::new(root);
        front.sys_cache = true;
        let p = front.plan(&fb, &mem, BASE, END, 1, &[], &descs).unwrap();
        assert_eq!(flags(&p), vec![(0x1000, true), (0x2000, true), (0x3000, false), (0x4000, false)]);
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(true, true);
        s.apply(&host, &p, &descs);
        assert_eq!(*host.lock().unwrap().cached.borrow(), vec![(0x1000, 0x2000)]);
        assert_eq!((s.stats.cached_maps, s.stats.cached_bytes), (1, 0x2000));
        let (calls, leaves, bytes) = cacheable_maps();
        assert!(calls >= 1 && leaves >= 2 && bytes >= 0x2000, "the device-wide count for the log");
        assert!(s.stats.extents().ends_with("1 GPU cacheable sysmem map(s) of 0x2000 bytes"));
        // The guest sets the volatile bit of VA 0x2000: that leaf is mapped again, not cacheable.
        fb.write_u64(pt + 16, sys(0x7fff_0000_2000) | 0x8);
        let p = front.plan(&fb, &mem, BASE, END, 1, &[], &descs).unwrap();
        assert_eq!(flags(&p), vec![(0x1000, true), (0x2000, false), (0x3000, false), (0x4000, false)]);
        let before = host.lock().unwrap().cached.borrow().len();
        s.apply(&host, &p, &descs);
        let h = host.lock().unwrap();
        assert!(h.cached.borrow()[before..].iter().all(|(va, len)| !(*va..*va + *len).contains(&0x2000)));
        assert!(h.calls(Call::Unmap).iter().any(|u| (u.va..u.va + u.len).contains(&0x2000)));
        assert!(h.calls(Call::Map).iter().filter(|m| (m.va..m.va + m.len).contains(&0x2000)).count() >= 2);
    }

    #[test]
    fn the_budget_counts_up_and_down() {
        let b = MapBudget::new(3);
        b.add(2);
        b.add(1);
        assert_eq!(b.live(), 3);
        b.add(-2);
        assert_eq!(b.live(), 1);
        assert_eq!(b.line(), "RM mappings: 1 live now, at most 3 at once, budget 3");
        // Our own tables have a count and a limit of their own, one for the whole device.
        let (o, o2) = (b.on_own_tables(), b.clone().on_own_tables());
        o.add(5);
        o2.add(2);
        o.add(-1);
        assert_eq!((o.live(), o2.live(), b.live(), o.limit), (6, 6, 1, OWN_MAP_BUDGET));
        assert_eq!(
            b.line(),
            "RM mappings: 1 live now, at most 3 at once, budget 3; on our own tables: 6 live now, at most 7 at once, budget 1048576"
        );
    }

    /// Cacheable guest RAM is never gathered, so its device has the larger budget.
    #[test]
    fn cacheable_guest_ram_has_its_own_budget() {
        assert_eq!(MapBudget::device(false).limit, DEFAULT_MAP_BUDGET);
        assert_eq!(MapBudget::device(true).limit, CACHED_MAP_BUDGET);
    }

    // ---- The host RM call batching (memory-model.md §7), against a fake host. ----

    use std::cell::RefCell;
    use std::sync::Mutex;

    /// One host RM call the fake saw: kind, VA (or handle for a free), length, deferred.
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Seen {
        call: Call,
        va: u64,
        len: u64,
        defer: bool,
    }

    /// A fake mapping: backing offset, length, kind override.
    type FakeMap = (u64, u64, Option<u8>);

    #[derive(Default)]
    struct FakeHost {
        seen: RefCell<Vec<Seen>>,
        next: u32,
        /// Unmaps at these VAs fail.
        fail_unmap: Vec<u64>,
        /// The invalidate fails.
        fail_invalidate: bool,
        /// Live mappings `(h_dma, va) -> len`: a free of an object with live mappings is
        /// what the RM would auto-unmap, which the tests assert never happens behind the
        /// shadow's back for a pooled object.
        live: RefCell<BTreeMap<(u32, u64), (u64, u32)>>,
        freed: Vec<u32>,
        /// The gathers made: handle and pages.
        gathered: BTreeMap<u32, Vec<(u32, u64)>>,
        fail_gather: bool,
        /// Every virtual-object allocation answers this status.
        alloc_status: Option<u32>,
        /// Every map answers this status.
        map_status: Option<u32>,
        /// Every map's backing offset, length and kind override by VA: what the host RM
        /// writes into the PTEs.
        maps: RefCell<BTreeMap<u64, FakeMap>>,
        /// The PTE the fake host reports for a mapped backing offset and kind; `None`: the
        /// control is refused as test-only, as on the RTX 2070 host.
        pte: Option<fn(u64, Option<u8>) -> PteBlock>,
        /// The VAs `pte_info` was asked for.
        audited: RefCell<Vec<u64>>,
        /// Live sparse objects: handle -> `[lo, hi)`; every sparse allocation asked for; the
        /// VA ranges in which a sparse allocation answers the status; map VAs refused.
        sparse_live: BTreeMap<u32, (u64, u64)>,
        /// The VA of every live virtual object, sparse or not: handle -> `[lo, hi)`.
        objects: BTreeMap<u32, (u64, u64)>,
        sparse_asked: Vec<(u64, u64)>,
        sparse_refuse: Vec<((u64, u64), u32)>,
        map_refuse: Vec<u64>,
        /// The ZCULL BINDs: `(RM calls seen before it, channel, VA, mode)`.
        zcull: RefCell<Vec<(usize, u32, u64, u32)>>,
        /// The maps asked GPU cacheable: VA and length.
        cached: RefCell<Vec<(u64, u64)>>,
    }

    impl crate::zcull::Host for FakeHost {
        fn zcull_bind(&self, channel: u32, va: u64, mode: u32) -> u32 {
            let at = self.seen.borrow().len();
            self.zcull.borrow_mut().push((at, channel, va, mode));
            sys::NV_OK
        }
        fn zcull_mode(&self, _channel: u32) -> (u32, u32) {
            (sys::NV_OK, self.zcull.borrow().last().map_or(crate::zcull::MODE_NO_CTXSW, |b| b.3))
        }
    }

    impl FakeHost {
        /// The host's VA allocator: no two virtual objects of a VA space share VA.
        fn hold_va(&mut self, handle: u32, va: u64, size: u64) {
            for (h, (lo, hi)) in &self.objects {
                assert!(va + size <= *lo || va >= *hi, "object [{va:#x}, {:#x}) over live object {h:#x} [{lo:#x}, {hi:#x})", va + size);
            }
            self.objects.insert(handle, (va, va + size));
        }
        fn calls(&self, c: Call) -> Vec<Seen> {
            self.seen.borrow().iter().filter(|s| s.call == c).cloned().collect()
        }
        fn kinds(&self) -> Vec<Call> {
            self.seen.borrow().iter().map(|s| s.call).collect()
        }
    }

    impl owntables::Host for FakeHost {}

    impl ShadowHost for FakeHost {
        fn alloc_virtual_fixed(&mut self, _vas: u32, va: u64, size: u64, _p: Option<u64>, _f: bool) -> Result<u32, u32> {
            self.next += 1;
            self.seen.borrow_mut().push(Seen { call: Call::ObjectAlloc, va, len: size, defer: false });
            if let Some(st) = self.alloc_status {
                return Err(st);
            }
            self.hold_va(0x100 + self.next, va, size);
            Ok(0x100 + self.next)
        }
        fn alloc_sparse_fixed(&mut self, _vas: u32, va: u64, size: u64) -> Result<u32, u32> {
            self.next += 1;
            self.seen.borrow_mut().push(Seen { call: Call::ObjectAlloc, va, len: size, defer: false });
            self.sparse_asked.push((va, va + size));
            if let Some((_, st)) = self.sparse_refuse.iter().find(|((lo, hi), _)| va < *hi && va + size > *lo) {
                return Err(*st);
            }
            let h = 0x500 + self.next;
            self.hold_va(h, va, size);
            self.sparse_live.insert(h, (va, va + size));
            Ok(h)
        }
        #[allow(clippy::too_many_arguments)]
        fn map_dma_fixed(&self, h_dma: u32, h_mem: u32, o: u64, len: u64, va: u64, _ps: u32, _s: bool, k: Option<u8>, defer: bool, cache: bool) -> u32 {
            self.seen.borrow_mut().push(Seen { call: Call::Map, va, len, defer });
            if let Some(st) = self.map_status {
                return st;
            }
            if self.map_refuse.contains(&va) {
                return 0x1f;
            }
            // A map lands inside the virtual object it names.
            if let Some((lo, hi)) = self.sparse_live.get(&h_dma) {
                assert!(va >= *lo && va + len <= *hi, "map [{va:#x}, {:#x}) outside sparse object {h_dma:#x}", va + len);
            }
            if cache {
                self.cached.borrow_mut().push((va, len));
            }
            self.maps.borrow_mut().insert(va, (o, len, k));
            self.live.borrow_mut().insert((h_dma, va), (len, h_mem));
            sys::NV_OK
        }
        fn unmap_dma(&self, h_dma: u32, _m: u32, va: u64, len: u64, defer: bool) -> u32 {
            self.seen.borrow_mut().push(Seen { call: Call::Unmap, va, len, defer });
            if self.fail_unmap.contains(&va) {
                return 0x1f;
            }
            self.live.borrow_mut().remove(&(h_dma, va));
            sys::NV_OK
        }
        fn free_object(&mut self, handle: u32) -> Result<(), u32> {
            self.seen.borrow_mut().push(Seen { call: Call::ObjectFree, va: handle as u64, len: 0, defer: false });
            self.sparse_live.remove(&handle);
            self.objects.remove(&handle);
            self.live.borrow_mut().retain(|(h, _), _| *h != handle);
            self.freed.push(handle);
            Ok(())
        }
        fn invalidate_vas(&self, _vas: u32) -> u32 {
            self.seen.borrow_mut().push(Seen { call: Call::Invalidate, va: 0, len: 0, defer: false });
            if self.fail_invalidate {
                0x1f
            } else {
                sys::NV_OK
            }
        }
        fn gather(&mut self, pages: &[(u32, u64)], _cached: bool) -> Result<u32, String> {
            self.seen.borrow_mut().push(Seen { call: Call::Gather, va: 0, len: pages.len() as u64, defer: false });
            if self.fail_gather {
                return Err("refused".into());
            }
            self.next += 1;
            let g = 0x900 + self.next;
            self.gathered.insert(g, pages.to_vec());
            Ok(g)
        }
        fn pte_info(&self, _vas: u32, va: u64) -> Result<[PteBlock; 5], u32> {
            self.audited.borrow_mut().push(va);
            let f = self.pte.ok_or(compslice::NV_ERR_TEST_ONLY_CODE_NOT_ENABLED)?;
            let maps = self.maps.borrow();
            let (mva, (off, _, kind)) = maps.range(..=va).next_back().expect("a mapped VA");
            let mut b = [PteBlock::default(); 5];
            b[1] = f(off + (va - mva), *kind);
            Ok(b)
        }
        fn before_own_cacheable_map(&self) -> u32 {
            unreachable!("the host RM maps")
        }
        fn free_gather(&mut self, handle: u32) -> u32 {
            self.seen.borrow_mut().push(Seen { call: Call::GatherFree, va: handle as u64, len: 0, defer: false });
            assert!(
                self.live.borrow().values().all(|(_, m)| *m != handle),
                "gather {handle:#x} freed while still mapped"
            );
            assert!(self.gathered.remove(&handle).is_some());
            sys::NV_OK
        }
    }

    fn sv(defer: bool, pool: bool) -> ShadowVas {
        let mut s = ShadowVas::with_vas(0x77, MapBudget::new(1 << 20));
        s.coalesce = true;
        s.defer_tlb = defer;
        s.pool_on = pool;
        s.bulk_on = false;
        s.gather_on = false;
        s
    }

    #[test]
    fn coverage_finds_a_gap_after_a_mapped_start() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, false);
        let plan = plan_of(
            &[(0x1000, BASE + 0x1000, 0x1000, 6), (0x3000, BASE + 0x3000, 0x1000, 6)],
            &[],
        );
        assert!(s.apply(&host, &plan, &[]).0);
        assert_eq!(s.coverage(0x1000, 0x4000), "gap at 0x2000 after 1 leaf/leaves");
        assert_eq!(s.coverage(0x3000, 0x5000), "gap at 0x4000 after 1 leaf/leaves");
    }

    /// A plan holding `leaves` (VA, FB PA, size, kind) in their 2 MiB units.
    /// The fence as the VA it covers: adjacent pieces merged (a piece may be split at 2 MiB
    /// boundaries, [`ShadowVas::fence_piece`]).
    fn fence_cover(s: &ShadowVas) -> Vec<(u64, u64)> {
        let mut out: Vec<(u64, u64)> = Vec::new();
        for (a, (b, _)) in &s.fence {
            match out.last_mut() {
                Some(l) if l.1 == *a => l.1 = *b,
                _ => out.push((*a, *b)),
            }
        }
        out
    }

    fn plan_of(leaves: &[(u64, u64, u64, u8)], units: &[u64]) -> Plan {
        let mut by: BTreeMap<u64, Vec<ToMap>> = units.iter().map(|u| (*u, Vec::new())).collect();
        for &(va, pa, size, kind) in leaves {
            by.entry(va & !(REGION - 1)).or_default().push(tm(va, pa, size, kind, 1));
        }
        by.values_mut().for_each(|w| w.sort_by_key(|m| m.va));
        Plan {
            root: BASE,
            units: by.into_iter().collect(),
            ..Default::default()
        }
    }

    #[test]
    fn coalescing_keeps_holes_permissions_and_order_apart() {
        let k = 0x06;
        let sys = |va: u64, iova: u64, snoop: bool| ToMap {
            va,
            leaf: Leaf { target: Target::Sys(iova), size: 0x1000, kind: k, cached: false, prot: 0 },
            h_mem: 7,
            off: iova,
            snoop,
            map_kind: Some(k),
            cached: false,
        };
        let items = vec![
            tm(0x1000, BASE + 0x1000, 0x1000, k, 1),
            tm(0x3000, BASE + 0x3000, 0x1000, k, 1), // a VA hole (0x2000 unmapped): new run
            tm(0x4000, BASE + 0x4000, 0x1000, k, 1), // contiguous with the one before
            sys(0x5000, 0x5000, true),                // other backing (sysmem descriptor)
            sys(0x6000, 0x6000, false),               // same descriptor, snoop differs
            sys(0x7000, 0x7000, false),               // contiguous: joins
            sys(0x8000, 0x6000, false),               // PA goes backwards: new run
            sys(0x9000, 0x5000, false),               // descending pages never merge
        ];
        assert_eq!(coalesce(&items), vec![0..1, 1..3, 3..4, 4..6, 6..7, 7..8]);
        // Every run is exactly the leaves it covers: VA and backing advance together.
        for r in coalesce(&items) {
            let s = &items[r];
            for w in s.windows(2) {
                assert_eq!(w[1].va - w[0].va, w[1].off - w[0].off);
                assert_eq!((w[1].h_mem, w[1].snoop, w[1].leaf.kind), (w[0].h_mem, w[0].snoop, w[0].leaf.kind));
            }
        }
    }

    #[test]
    fn every_uncompressed_kind_is_carried_into_the_shadow_mapping() {
        for k in 0x00..=0x06u8 {
            assert_eq!(kind_override(k), Some(k), "kind {k:#x}");
        }
        for k in 0x07..=0x0Fu8 {
            assert_eq!(kind_override(k), None, "kind {k:#x}");
        }
    }

    #[test]
    fn a_compressible_leaf_splits_the_run_and_is_mapped_uncompressed() {
        let mut fb = FakeFb::new(END + (64 << 20));
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64, kind: u64| ((a >> 12) << 8) | 1 | (kind << 56);
        let (root, pd2, pd1, pd0, pt) = (BASE, BASE + 0x1000, BASE + 0x2000, BASE + 0x3000, BASE + 0x4000);
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0 + 8, vid(pt));
        let x = BASE + 0x10_0000;
        for i in 0..6u64 {
            let kind = if i == 3 { 0x0A } else { 0x06 };
            fb.write_u64(pt + 8 * (i + 1), pte(x + i * 0x1000, kind));
        }
        let mem = GuestMemory::new();
        let plan = ShadowFront::new(root).plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        assert_eq!((plan.want, plan.refused_now, plan.downgraded), (6, 0, 1));
        let kinds: Vec<_> = plan.units[0].1.iter().map(|m| m.map_kind).collect();
        assert_eq!(kinds[3], Some(0x02), "the twin of kind 0x0A");
        assert!(kinds.iter().all(|k| !compslice::compressible(k.unwrap())));
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(true, true);
        let (changed, lines) = s.apply(&host, &plan, &[]);
        assert!(changed);
        let h = host.lock().unwrap();
        let maps = h.calls(Call::Map);
        assert_eq!(
            maps.iter().map(|m| (m.va, m.len)).collect::<Vec<_>>(),
            vec![(0x1000, 0x3000), (0x4000, 0x1000), (0x5000, 0x2000)]
        );
        assert!(lines.iter().any(|l| l.contains("DOWNGRADED leaf va 0x4000") && l.contains("D16")));
    }

    /// The report of a fault names the last changes of the faulting page's unit.
    #[test]
    fn a_front_remembers_what_its_units_were_planned_with() {
        let mut fb = FakeFb::new(END + (64 << 20));
        let (root, pt, _) = dual_tree(&mut fb);
        let mem = GuestMemory::new();
        let mut front = ShadowFront::new(root);
        fb.write_u64(pt + 8, gpte(BASE + 0x10_0000, 0x06, false, 0));
        front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        assert!(front.unit_history(0x1234).starts_with("unit planned with 1 leaves "));
        assert!(front.unit_history(REGION * 5).starts_with("unit not among the last "));
        fb.write_u64(pt + 8, 0);
        front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        let h = front.unit_history(0x1000);
        assert!(h.starts_with("unit planned with 0 leaves ") && h.contains("before that 1 leaves "), "{h}");
    }

    /// A page the guest maps read-only or without atomics stays so on tables of ours; the RM's
    /// own tables are asked for nothing.
    #[test]
    fn a_page_keeps_what_the_guest_forbids_on_it() {
        let mut fb = FakeFb::new(END + (64 << 20));
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64| ((a >> 12) << 8) | 1 | (0x06 << 56);
        let (root, pd2, pd1, pd0, pt) = (BASE, BASE + 0x1000, BASE + 0x2000, BASE + 0x3000, BASE + 0x4000);
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0 + 8, vid(pt));
        let x = BASE + 0x10_0000;
        fb.write_u64(pt + 8, pte(x));
        fb.write_u64(pt + 16, pte(x + 0x1000) | 1 << 6);
        fb.write_u64(pt + 24, pte(x + 0x2000) | 1 << 7);
        let mem = GuestMemory::new();
        for (layout, want) in [(Layout::own_tables(), [0, 1, 2]), (Layout::uvm(), [0, 1, 2]), (Layout::fenced(), [0; 3])] {
            let mut front = ShadowFront::new(root);
            front.layout = layout;
            let plan = front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
            let got: Vec<u8> = plan.units.iter().flat_map(|(_, w)| w).map(|m| m.leaf.prot).collect();
            assert_eq!(got, want, "{layout:?}");
        }
    }

    /// Diagnostic: the plan notes the leaf census when a class of bytes appears or doubles,
    /// not while it stands, and the teardown line has the last census and the peak.
    #[test]
    fn the_plan_notes_the_leaf_census_when_it_moves() {
        let mut fb = FakeFb::new(END + (64 << 20));
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64| ((a >> 12) << 8) | 1 | (0x06 << 56);
        let (root, pd2, pd1, pd0, pt) = (BASE, BASE + 0x1000, BASE + 0x2000, BASE + 0x3000, BASE + 0x4000);
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0 + 8, vid(pt));
        let x = BASE + 0x10_0000;
        // Three video leaves, one of them volatile and read-only, and a cached guest-RAM leaf.
        fb.write_u64(pt + 8, pte(x));
        fb.write_u64(pt + 40, pte(x + 0x3000));
        fb.write_u64(pt + 16, pte(x + 0x1000) | 0x48);
        fb.write_u64(pt + 24, pte(0x5000) | 0b100);
        let mem = GuestMemory::new();
        let mut front = ShadowFront::new(root);
        let plan = front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        let note = plan.notes.iter().find(|l| l.contains("census:")).expect("noted");
        assert!(note.contains("vid 4K c/rw 2 c/ro 0 v/rw 0 v/ro 1; sys-coh 4K c/rw 1 c/ro 0 v/rw 0 v/ro 0"), "{note}");
        assert!(note.contains("sys cached 0x1000 volatile 0x0; sys cached in 1 unit(s) of VA [0x0, 0x200000)"), "{note}");
        assert!(note.contains("guest cache maintenance:") && note.ends_with("[diagnostic]"), "{note}");
        // One more cached video leaf: no class doubled, nothing noted.
        fb.write_u64(pt + 32, pte(x + 0x2000));
        let plan = front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        assert!(!plan.notes.iter().any(|l| l.contains("census")), "{:?}", plan.notes);
        let line = front.census_line(Some(&fb));
        assert!(line.contains("census at teardown: leaves [vid 4K c/rw 3 c/ro 0 v/rw 0 v/ro 1;"), "{line}");
        assert!(line.contains("at its peak: leaves [vid 4K c/rw 3"), "{line}");
    }

    /// P17: a root whose tree holds many malformed entries (a lower-level table walked as
    /// the root) maps none of its leaves; once the entries are gone, its leaves are mapped.
    #[test]
    fn a_root_with_many_malformed_entries_maps_nothing_until_they_are_gone() {
        let mut fb = FakeFb::new(END + (64 << 20));
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64| ((a >> 12) << 8) | 1 | (0x06 << 56);
        let (root, pd2, pd1, pd0, pt) = (BASE, BASE + 0x1000, BASE + 0x2000, BASE + 0x3000, BASE + 0x4000);
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0 + 8, vid(pt));
        let x = BASE + 0x10_0000;
        for i in 0..3u64 {
            fb.write_u64(pt + 8 * (i + 1), pte(x + i * 0x1000));
        }
        // PD1 entries holding PTE-like words (bit 0 set): one short of the verdict.
        for i in 1..WRONG_ROOT_MALFORMED as u64 {
            fb.write_u64(pd1 + 8 * i, pte(x));
        }
        let mem = GuestMemory::new();
        let mut front = ShadowFront::new(root);
        let plan = front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        assert_eq!(plan.want, 3);
        assert!(plan.notes.iter().any(|l| l.contains("15 malformed") && !l.contains("looks wrong")));
        // One more: the root counts as wrong, every leaf is refused.
        fb.write_u64(pd1 + 8 * WRONG_ROOT_MALFORMED as u64, pte(x));
        let plan = front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        assert_eq!(plan.want, 0);
        assert_eq!(plan.refused_now, 3);
        assert!(plan.notes.iter().any(|l| l.contains("16 malformed") && l.contains("looks wrong")));
        // The guest clears them: the leaves are wanted again.
        for i in 1..=WRONG_ROOT_MALFORMED as u64 {
            fb.write_u64(pd1 + 8 * i, 0);
        }
        let plan = front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        assert_eq!(plan.want, 3);
        assert_eq!(plan.refused_now, 0);
        assert!(plan.notes.iter().any(|l| l.contains("no malformed table entries left")));
    }

    /// A running tree keeps its leaves when the guest links a table page full of old words.
    #[test]
    fn a_running_tree_keeps_its_leaves_beside_a_table_page_of_old_words() {
        let mut fb = FakeFb::new(END + (64 << 20));
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64, kind: u64| ((a >> 12) << 8) | 1 | (kind << 56);
        let (root, pd2, pd1, pd0, pt) = (BASE, BASE + 0x1000, BASE + 0x2000, BASE + 0x3000, BASE + 0x4000);
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0 + 8, vid(pt));
        for i in 0..200u64 {
            fb.write_u64(pt + 8 * i, pte(BASE + 0x10_0000 + i * 0x1000, 0x06));
        }
        let mem = GuestMemory::new();
        let mut front = ShadowFront::new(root);
        assert_eq!(front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap().want, 200);
        let old = BASE + 0x5000;
        for i in 0..100u64 {
            fb.write_u64(old + 8 * i, pte(BASE + 0x20_0000, 0xff));
        }
        fb.write_u64(pd0 + 16 + 8, vid(old));
        let plan = front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        assert_eq!((plan.refused_now, front.live_units.len()), (0, 1), "{:?}", plan.notes);
        assert!(plan.notes.iter().any(|l| l.contains("100 malformed") && !l.contains("looks wrong")), "{:?}", plan.notes);
    }

    #[test]
    fn deferred_calls_owe_one_invalidate_paid_at_the_end_of_the_plan() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(true, true);
        // Three runs in two regions: 2 region objects, 3 maps, 1 invalidate, in that order.
        let p = plan_of(
            &[
                (0x1000, BASE + 0x1000, 0x1000, 6),
                (0x2000, BASE + 0x2000, 0x1000, 6),
                (0x8000, BASE + 0x9000, 0x1000, 6),
                (REGION + 0x1000, BASE + 0x20_0000, 0x1000, 6),
            ],
            &[],
        );
        let (_, lines) = s.apply(&host, &p, &[]);
        let h = host.lock().unwrap();
        assert!(h.calls(Call::Map).iter().all(|m| m.defer));
        assert_eq!(h.calls(Call::Map).len(), 3);
        assert_eq!(*h.kinds().last().unwrap(), Call::Invalidate);
        assert_eq!(h.calls(Call::Invalidate).len(), 1);
        assert_eq!(s.calls.count(Call::ObjectAlloc), 2);
        assert!(lines[0].contains("RM calls 6: map 3") && lines[0].contains("[TLB deferred]"));
        // A plan with nothing to change owes nothing.
        drop(h);
        s.apply(&host, &p, &[]);
        assert_eq!(host.lock().unwrap().calls(Call::Invalidate).len(), 1);
    }

    #[test]
    fn no_object_is_freed_before_the_owed_invalidate() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(true, false);
        let full = plan_of(&[(0x1000, BASE + 0x1000, 0x1000, 6), (0x3000, BASE + 0x5000, 0x1000, 6)], &[]);
        s.apply(&host, &full, &[]);
        host.lock().unwrap().seen.borrow_mut().clear();
        // The guest empties the region: two deferred unmaps, the invalidate, then the free.
        s.apply(&host, &plan_of(&[], &[0]), &[]);
        let h = host.lock().unwrap();
        assert_eq!(h.kinds(), vec![Call::Unmap, Call::Unmap, Call::Invalidate, Call::ObjectFree]);
        assert!(h.calls(Call::Unmap).iter().all(|u| u.defer));
        assert_eq!(s.mapped_leaves(), 0);
        assert_eq!(s.budget.live(), 0);
    }

    /// The BAR1 pool's re-diff (bar1pool.rs: a page moved behind a successful barrier)
    /// re-plans every unit of the root, but the host sees calls only in the region of the
    /// moved page. A region whose leaves did not change keeps its object, its mapping and
    /// so its PDE, and a re-diff in which nothing changed makes no call at all
    /// (llm/design/vfio/bar1-pool.md §9).
    #[test]
    fn a_pool_rediff_touches_only_the_region_of_the_moved_page() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, true);
        // A region of its own each (a block of both: see the tests of the blocks).
        s.blocks_on = false;
        let (a, b) = (0x20_0000u64, 0x40_0000u64);
        let (pa, pb) = (BASE + 0x20_0000, BASE + 0x40_0000);
        s.apply(&host, &plan_of(&[(a, pa, REGION, 6), (b, pb, REGION, 6)], &[]), &[]);
        let hb = s.regions[&b].handle.unwrap();
        host.lock().unwrap().seen.borrow_mut().clear();
        // A re-diff with nothing moved: no call.
        s.apply(&host, &plan_of(&[(a, pa, REGION, 6), (b, pb, REGION, 6)], &[a, b]), &[]);
        assert!(host.lock().unwrap().seen.borrow().is_empty());
        // Page 3 of region A moved to its pool page: A's 2 MiB leaf becomes 4 KiB leaves
        // (bar1pool.rs `split_leaf`), region B is unchanged.
        let p = BASE + 0x100_0000;
        let mut leaves: Vec<(u64, u64, u64, u8)> = (0..512u64)
            .map(|i| (a + i * 0x1000, if i == 3 { p } else { pa + i * 0x1000 }, 0x1000, 6))
            .collect();
        leaves.push((b, pb, REGION, 6));
        s.apply(&host, &plan_of(&leaves, &[a, b]), &[]);
        let h = host.lock().unwrap();
        assert!(!h.seen.borrow().is_empty());
        for c in h.seen.borrow().iter() {
            match c.call {
                Call::ObjectFree => assert_ne!(c.va, hb as u64, "region B's object freed"),
                Call::Invalidate | Call::GatherFree | Call::Gather => {}
                _ => assert!(c.va >= a && c.va < a + REGION, "a call outside region A: {c:?}"),
            }
        }
        assert_eq!(h.live.borrow().get(&(hb, b)).map(|m| m.0), Some(REGION));
    }

    #[test]
    fn an_emptied_region_is_pooled_and_taken_back_without_new_objects() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(true, true);
        let a = plan_of(&[(0x1000, BASE + 0x1000, 0x1000, 6)], &[]);
        s.apply(&host, &a, &[]);
        s.apply(&host, &plan_of(&[], &[0]), &[]);
        {
            let h = host.lock().unwrap();
            assert!(h.calls(Call::ObjectFree).is_empty(), "pooled, not freed");
            assert!(h.live.borrow().is_empty(), "a pooled object holds no mapping");
        }
        assert_eq!((s.calls.pooled, s.pool.len()), (1, 1));
        // The guest maps the region again, elsewhere in it: no new object.
        s.apply(&host, &plan_of(&[(0x9000, BASE + 0x40_0000, 0x1000, 6)], &[]), &[]);
        assert_eq!(s.calls.count(Call::ObjectAlloc), 1);
        assert_eq!((s.calls.reused, s.pool.len()), (1, 0));
        // Emptied again and then needed with 2 MiB pages: the pooled small-page object is
        // freed (after the owed invalidate) and a huge-page one allocated.
        s.apply(&host, &plan_of(&[], &[0]), &[]);
        host.lock().unwrap().seen.borrow_mut().clear();
        s.apply(&host, &plan_of(&[(0, BASE + 0x60_0000, REGION, 6)], &[]), &[]);
        let h = host.lock().unwrap();
        assert_eq!(h.kinds(), vec![Call::ObjectFree, Call::ObjectAlloc, Call::Map, Call::Invalidate]);
    }

    /// F2b (runs P20-P23): a fenced VAS holds the guest RM's kernel range with host
    /// placeholders from its creation. A guest leaf there carves its region out of the fence
    /// (placeholder freed, the rest put back around it, then the region object), and an
    /// emptied region goes back into the fence; a leaf outside the fence never touches it.
    #[test]
    fn a_fenced_region_is_carved_out_for_the_guest_and_put_back_when_empty() {
        const F0: u64 = 0x1_2000_0000;
        const F1: u64 = F0 + 4 * REGION;
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, false);
        s.fence_up(&mut *host.lock().unwrap(), F0, F1).unwrap();
        assert_eq!(s.fence.len(), 1);
        host.lock().unwrap().seen.borrow_mut().clear();
        // A guest page in the fence's second region.
        let va = F0 + REGION + 0x3000;
        s.apply(&host, &plan_of(&[(va, BASE + 0x1000, 0x1000, 6)], &[]), &[]);
        {
            let h = host.lock().unwrap();
            let seen: Vec<(Call, u64, u64)> = h
                .seen
                .borrow()
                .iter()
                .map(|x| (x.call, x.va, x.len))
                .collect();
            assert_eq!(seen[0].0, Call::ObjectFree, "{seen:x?}");
            assert_eq!(
                &seen[1..4],
                &[
                    (Call::ObjectAlloc, F0, REGION),
                    (Call::ObjectAlloc, F0 + 2 * REGION, 2 * REGION),
                    (Call::ObjectAlloc, F0 + REGION, REGION),
                ],
                "the fence around the region, then the region object"
            );
        }
        assert_eq!(
            s.fence.keys().copied().collect::<Vec<_>>(),
            vec![F0, F0 + 2 * REGION]
        );
        assert_eq!(s.fence_stats, (1, 0, 0));
        // The guest unmaps it: the region object goes and its VA returns to the fence.
        host.lock().unwrap().seen.borrow_mut().clear();
        s.apply(&host, &plan_of(&[], &[F0 + REGION]), &[]);
        assert_eq!(
            s.fence.keys().copied().collect::<Vec<_>>(),
            vec![F0, F0 + REGION, F0 + 2 * REGION]
        );
        assert_eq!(s.fence_stats, (1, 1, 0));
        // Outside the fence: no fence call.
        host.lock().unwrap().seen.borrow_mut().clear();
        s.apply(
            &host,
            &plan_of(&[(0x1000, BASE + 0x2000, 0x1000, 6)], &[]),
            &[],
        );
        let h = host.lock().unwrap();
        assert_eq!(h.calls(Call::ObjectFree).len(), 0);
        assert_eq!(h.calls(Call::ObjectAlloc).len(), 1);
        drop(h);
        assert_eq!(s.fence.len(), 3);
    }

    /// Run P24: the host maps the guest's promoted PATCH at the guest's VA itself, so a set-B
    /// range inside the fence is carved out exactly, and a guest page next to it gets its own
    /// exact object; the rest of the 2 MiB region stays fenced. A released set-B range goes
    /// back into the fence.
    #[test]
    fn set_b_and_a_leaf_object_are_carved_out_exactly() {
        const F0: u64 = 0x1_2000_0000;
        const F1: u64 = F0 + 4 * REGION;
        let (b0, b1) = (F0 + REGION + 0x4000, F0 + REGION + 0x9000);
        let leaf = F0 + REGION + 0xc000;
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, false);
        s.fence_up(&mut *host.lock().unwrap(), F0, F1).unwrap();
        let mut p = plan_of(&[(leaf, BASE + 0x1000, 0x1000, 6)], &[]);
        p.exclude = vec![(b0, b1)];
        s.apply(&host, &p, &[]);
        assert_eq!(
            fence_cover(&s),
            vec![(F0, b0), (b1, leaf), (leaf + 0x1000, F1)],
            "set B and the leaf carved out, nothing else"
        );
        assert!(s.coverage(leaf, leaf + 0x1000).starts_with("covered"));
        // The guest's promote goes: set B is fenced again, the leaf stays.
        s.apply(
            &host,
            &plan_of(&[(leaf, BASE + 0x1000, 0x1000, 6)], &[]),
            &[],
        );
        assert_eq!(fence_cover(&s), vec![(F0, leaf), (leaf + 0x1000, F1)]);
        // The leaf goes too: its range is fenced again.
        s.apply(&host, &plan_of(&[], &[F0 + REGION]), &[]);
        assert_eq!(fence_cover(&s), vec![(F0, F1)]);
    }

    /// Windows' D3D device VAS (C82): a region inside the fence that touches set B gets a
    /// per-leaf object for each of its leaves. The fence is carved once for all of them, one
    /// free of the piece and one placeholder per gap, not one free and two placeholders per
    /// leaf; the result is the same fence as before, exact around set B and every leaf.
    #[test]
    fn the_fence_is_carved_once_for_all_per_leaf_objects_of_a_region() {
        const F0: u64 = 0x1_2000_0000;
        const F1: u64 = F0 + 4 * REGION;
        let (b0, b1) = (F0 + REGION + 0x4000, F0 + REGION + 0x9000);
        // 40 scattered leaves (physically not contiguous: one map each) after set B.
        let leaves: Vec<(u64, u64, u64, u8)> = (0..40u64)
            .map(|i| (F0 + REGION + 0x10_000 + i * 0x2000, BASE + 0x100_0000 - i * 0x3000, 0x1000, 6))
            .collect();
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, false);
        s.fence_up(&mut *host.lock().unwrap(), F0, F1).unwrap();
        host.lock().unwrap().seen.borrow_mut().clear();
        let mut p = plan_of(&leaves, &[]);
        p.exclude = vec![(b0, b1)];
        s.apply(&host, &p, &[]);
        let h = host.lock().unwrap();
        let frees = h.calls(Call::ObjectFree).len();
        let allocs = h.calls(Call::ObjectAlloc).len();
        drop(h);
        // The set-B carve and one batched carve: 2 frees; 40 leaf objects, the pieces
        // around set B (2) and 41 gaps.
        assert_eq!(frees, 2, "one free per fence piece, not per leaf");
        assert_eq!(allocs, 40 + 2 + 41);
        assert_eq!(s.fence_batch_regions, 1);
        assert_eq!(s.fence_batched, 1);
        let fence = fence_cover(&s);
        assert_eq!(fence[0], (F0, b0));
        assert_eq!(fence[1], (b1, F0 + REGION + 0x10_000));
        for i in 0..39u64 {
            let va = F0 + REGION + 0x10_000 + i * 0x2000;
            assert!(fence.contains(&(va + 0x1000, va + 0x2000)), "gap after leaf {i}");
            assert!(s.coverage(va, va + 0x1000).starts_with("covered"));
        }
        assert_eq!(*fence.last().unwrap(), (F0 + REGION + 0x10_000 + 39 * 0x2000 + 0x1000, F1));
    }

    /// A leaf of a batched carve whose map the host refuses leaves no hole: its span goes
    /// back into the fence, and the fence is whole again around set B.
    #[test]
    fn a_refused_leaf_of_a_batched_carve_goes_back_into_the_fence() {
        const F0: u64 = 0x1_2000_0000;
        const F1: u64 = F0 + 4 * REGION;
        let (b0, b1) = (F0 + REGION + 0x4000, F0 + REGION + 0x9000);
        let leaves: Vec<(u64, u64, u64, u8)> = (0..3u64)
            .map(|i| (F0 + REGION + 0x10_000 + i * 0x2000, BASE + 0x10_0000 - i * 0x3000, 0x1000, 6))
            .collect();
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, false);
        s.fence_up(&mut *host.lock().unwrap(), F0, F1).unwrap();
        host.lock().unwrap().map_status = Some(0x1f);
        let mut p = plan_of(&leaves, &[]);
        p.exclude = vec![(b0, b1)];
        s.apply(&host, &p, &[]);
        assert_eq!(s.fence_batch_regions, 1);
        assert_eq!(fence_cover(&s), vec![(F0, b0), (b1, F1)], "no hole left");
        assert!(s.fence_stats.1 >= 3, "{:?}", s.fence_stats);
    }

    /// The teardown frees the fence with everything else and puts nothing back.
    #[test]
    fn the_teardown_frees_the_fence() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, false);
        s.fence_up(
            &mut *host.lock().unwrap(),
            0x1_2000_0000,
            0x1_2000_0000 + 2 * REGION,
        )
        .unwrap();
        s.apply(
            &host,
            &plan_of(&[(0x1_2000_1000, BASE + 0x1000, 0x1000, 6)], &[]),
            &[],
        );
        let placeholders: Vec<u32> = s.fence.values().map(|(_, hd)| *hd).collect();
        while !s.teardown_step(&host) {}
        let h = host.lock().unwrap();
        for hd in placeholders {
            assert!(h.freed.contains(&hd), "placeholder {hd:#x} freed");
        }
        assert!(s.fence.is_empty());
        assert_eq!(s.fence_stats.1, 0, "nothing put back during the teardown");
    }

    /// A refused placeholder leaves a hole, reported, not an error of the sync.
    #[test]
    fn a_refused_fence_piece_is_a_reported_hole() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, false);
        s.fence_up(
            &mut *host.lock().unwrap(),
            0x1_2000_0000,
            0x1_2000_0000 + 3 * REGION,
        )
        .unwrap();
        host.lock().unwrap().alloc_status = Some(0x1a);
        let (_, notes) = s.apply(
            &host,
            &plan_of(&[(0x1_2020_0000, BASE + 0x1000, 0x1000, 6)], &[]),
            &[],
        );
        assert_eq!(s.fence_stats.2, 2, "both remainders refused");
        assert!(
            notes.iter().any(|l| l.contains("a hole in the fence")),
            "{notes:?}"
        );
    }

    /// Fail closed: a region in which an unmap failed may still hold a mapping on the host,
    /// so it is freed (the RM takes the mapping with the object), never pooled.
    #[test]
    fn a_region_with_a_failed_unmap_is_freed_not_pooled() {
        let host = Mutex::new(FakeHost {
            fail_unmap: vec![0x3000],
            ..Default::default()
        });
        let mut s = sv(true, true);
        s.apply(&host, &plan_of(&[(0x1000, BASE + 0x1000, 0x1000, 6), (0x3000, BASE + 0x5000, 0x1000, 6)], &[]), &[]);
        s.apply(&host, &plan_of(&[], &[0]), &[]);
        let h = host.lock().unwrap();
        assert_eq!(s.pool.len(), 0);
        assert_eq!(h.freed.len(), 1);
        assert!(h.live.borrow().is_empty());
        assert_eq!(s.stats.unmap_failed, 1);
    }

    /// A pooled object in a range that becomes set B is freed before anything else.
    #[test]
    fn a_pooled_region_under_a_new_exclusion_is_freed() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(true, true);
        s.apply(&host, &plan_of(&[(0x1000, BASE + 0x1000, 0x1000, 6)], &[]), &[]);
        s.apply(&host, &plan_of(&[], &[0]), &[]);
        assert_eq!(s.pool.len(), 1);
        let mut p = plan_of(&[], &[]);
        p.exclude = vec![(0x10_0000, 0x20_0000)];
        s.apply(&host, &p, &[]);
        assert_eq!(s.pool.len(), 0);
        assert_eq!(host.lock().unwrap().freed.len(), 1);
    }

    #[test]
    fn a_refused_invalidate_turns_the_deferral_off() {
        let host = Mutex::new(FakeHost {
            fail_invalidate: true,
            ..Default::default()
        });
        let mut s = sv(true, true);
        let (_, lines) = s.apply(&host, &plan_of(&[(0x1000, BASE + 0x1000, 0x1000, 6)], &[]), &[]);
        assert!(!s.defers_tlb());
        assert_eq!(s.stats.invalidate_failed, 1);
        assert!(lines.iter().any(|l| l.starts_with("ERROR shadow: DMA_INVALIDATE_TLB")));
        host.lock().unwrap().seen.borrow_mut().clear();
        s.apply(&host, &plan_of(&[(0x1000, BASE + 0x1000, 0x1000, 6), (0x3000, BASE + 0x3000, 0x1000, 6)], &[]), &[]);
        let h = host.lock().unwrap();
        assert_eq!(h.kinds(), vec![Call::Map]);
        assert!(!h.calls(Call::Map)[0].defer);
    }

    /// With both switches off the calls are the earlier sequence: no deferral, no
    /// invalidate, every emptied region freed.
    #[test]
    fn switches_off_make_the_earlier_calls() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, false);
        s.apply(&host, &plan_of(&[(0x1000, BASE + 0x1000, 0x1000, 6), (0x3000, BASE + 0x5000, 0x1000, 6)], &[]), &[]);
        s.apply(&host, &plan_of(&[], &[0]), &[]);
        let h = host.lock().unwrap();
        assert_eq!(
            h.kinds(),
            vec![Call::ObjectAlloc, Call::Map, Call::Map, Call::Unmap, Call::Unmap, Call::ObjectFree]
        );
        assert!(h.seen.borrow().iter().all(|c| !c.defer));
    }

    #[test]
    fn the_teardown_defers_per_step_and_frees_the_pool() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(true, true);
        // 70 separate runs in one region (every other page), plus one pooled region.
        let leaves: Vec<(u64, u64, u64, u8)> =
            (0..70u64).map(|i| (0x1000 + 2 * i * 0x1000, BASE + 0x1000 + 2 * i * 0x1000, 0x1000, 6)).collect();
        s.apply(&host, &plan_of(&leaves, &[]), &[]);
        s.apply(&host, &plan_of(&[(REGION + 0x1000, BASE + 0x40_0000, 0x1000, 6)], &[]), &[]);
        s.apply(&host, &plan_of(&[], &[REGION]), &[]);
        assert_eq!((s.live_maps(), s.pool.len()), (70, 1));
        host.lock().unwrap().seen.borrow_mut().clear();
        let line = s.free(&host);
        let h = host.lock().unwrap();
        let k = h.kinds();
        // Step 1: 64 deferred unmaps and an invalidate; step 2: 6 and an invalidate; then
        // the two objects and the VAS.
        assert_eq!(k.iter().filter(|c| **c == Call::Unmap).count(), 70);
        assert_eq!(k[64], Call::Invalidate);
        assert_eq!(k[71], Call::Invalidate);
        assert_eq!(&k[72..], &[Call::ObjectFree, Call::ObjectFree, Call::ObjectFree]);
        assert!(h.live.borrow().is_empty());
        assert!(line.contains("deferred to one per step"));
    }

    /// An emptied region with many runs is freed whole: one RM_FREE, no unmap, and the
    /// fake RM (like the real one) takes the mappings with the object. Few runs still go run
    /// by run (and then to the free list).
    #[test]
    fn an_emptied_region_with_many_runs_is_freed_whole() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, true);
        s.bulk_on = true;
        let many: Vec<(u64, u64, u64, u8)> =
            (0..10u64).map(|i| (0x1000 + 2 * i * 0x1000, BASE + 0x1000 + 2 * i * 0x1000, 0x1000, 6)).collect();
        s.apply(&host, &plan_of(&many, &[]), &[]);
        s.apply(&host, &plan_of(&[(REGION + 0x1000, BASE + 0x40_0000, 0x1000, 6)], &[]), &[]);
        assert_eq!((s.live_maps(), s.budget.live()), (11, 11));
        host.lock().unwrap().seen.borrow_mut().clear();
        let (_, lines) = s.apply(&host, &plan_of(&[], &[0, REGION]), &[]);
        let h = host.lock().unwrap();
        // Region 0 (10 runs): one free. Region 1 (1 run): an unmap, then the free list.
        assert_eq!(h.kinds(), vec![Call::ObjectFree, Call::Unmap]);
        assert!(h.live.borrow().is_empty());
        assert_eq!((s.live_maps(), s.mapped_leaves(), s.budget.live()), (0, 0, 0));
        assert_eq!((s.stats.bulk_frees, s.stats.bulk_runs, s.pool.len()), (1, 10, 1));
        assert!(lines[0].contains("-> 11 unmapped"));
        // The region is mapped again later: a fresh object, nothing stale in it.
        drop(h);
        s.apply(&host, &plan_of(&[(0x5000, BASE + 0x50_0000, 0x1000, 6)], &[]), &[]);
        assert_eq!(host.lock().unwrap().calls(Call::ObjectAlloc).len(), 1);
        assert_eq!(s.lookup(0x5000).map(|(_, l)| l.target), Some(Target::Fb(BASE + 0x50_0000)));
        assert_eq!(s.lookup(0x1000), None);
    }

    /// With deferral on, a whole-region free pays the owed invalidate first.
    #[test]
    fn a_whole_region_free_pays_the_owed_invalidate_first() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(true, false);
        s.bulk_on = true;
        let many: Vec<(u64, u64, u64, u8)> =
            (0..6u64).map(|i| (0x1000 + 2 * i * 0x1000, BASE + 0x1000 + 2 * i * 0x1000, 0x1000, 6)).collect();
        s.apply(&host, &plan_of(&many, &[]), &[]);
        host.lock().unwrap().seen.borrow_mut().clear();
        // One plan: a deferred map in region 1 (listed first), then region 0 emptied: the
        // invalidate comes before the free, and nothing is owed after it.
        let mut p = plan_of(&[(REGION + 0x1000, BASE + 0x40_0000, 0x1000, 6)], &[0]);
        p.units.sort_by_key(|(u, _)| std::cmp::Reverse(*u));
        s.apply(&host, &p, &[]);
        let h = host.lock().unwrap();
        assert_eq!(
            h.kinds(),
            vec![Call::ObjectAlloc, Call::Map, Call::Invalidate, Call::ObjectFree]
        );
    }

    #[test]
    fn the_teardown_frees_whole_regions_about_a_batch_per_step() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, false);
        s.bulk_on = true;
        // Region 0: 40 runs, region 1: 40 runs, region 2: 1 run.
        let mut leaves = Vec::new();
        for r in 0..2u64 {
            for i in 0..40u64 {
                let va = r * REGION + 0x1000 + 2 * i * 0x1000;
                leaves.push((va, BASE + va, 0x1000, 6));
            }
        }
        leaves.push((2 * REGION + 0x1000, BASE + 2 * REGION + 0x1000, 0x1000, 6));
        s.apply(&host, &plan_of(&leaves, &[]), &[]);
        assert_eq!(s.live_maps(), 81);
        host.lock().unwrap().seen.borrow_mut().clear();
        // Step 1: region 0 (40; region 1 would pass 64). Step 2: region 1 and region 2.
        assert!(!s.teardown_step(&host));
        assert_eq!(s.live_maps(), 41);
        assert!(!s.teardown_step(&host));
        assert_eq!(s.live_maps(), 0);
        let budget = s.budget.clone();
        let line = s.free(&host);
        let h = host.lock().unwrap();
        assert!(h.calls(Call::Unmap).is_empty());
        assert_eq!(h.calls(Call::ObjectFree).len(), 4); // three regions and the VAS
        assert!(h.live.borrow().is_empty());
        assert_eq!(budget.live(), 0);
        assert!(line.contains("81 RM mapping(s) unmapped (81 with their region object"), "{line}");
    }

    // ---- Gather descriptors for scattered sysmem stretches. ----

    const SYS: u64 = 0x7fff_0000_0000;

    // ---- ZCULL save buffers (zcull.rs): bound while mirrored, taken back before an unmap. ----

    use crate::zcull::{Op as ZOp, Request as ZRequest, State as ZState, MODE_NO_CTXSW, MODE_SEPARATE_BUFFER};

    const Z_TSG: u32 = 0x8000_0010;
    const Z_CH: u32 = 0x8000_0020;
    /// The Windows guest's buffer VA (C151) and the TU106's save size.
    const Z_VA: u64 = 0xbf000;
    const Z_SIZE: u64 = 0x78600;

    fn zreq(va: u64) -> ZRequest {
        ZRequest { tsg: Z_TSG, channel: Z_CH, va, size: Z_SIZE, align: 0x1000, chid: 44 }
    }

    /// `pages` 4 KiB leaves from `va`, contiguous in the reservation.
    fn zleaves(va: u64, pages: u64) -> Vec<(u64, u64, u64, u8)> {
        (0..pages).map(|i| (va + i * 0x1000, BASE + va + i * 0x1000, 0x1000, 6)).collect()
    }

    /// The whole save extent must be mirrored before the host context is bound: a lease
    /// that came first (a bind before the map, lazy plans) waits and the plan that completes
    /// its range binds it, after the plan's maps.
    #[test]
    fn a_zcull_lease_is_bound_by_the_plan_that_maps_its_whole_range() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, false);
        let n = s.zcull_request(&host, ZOp::Want(zreq(Z_VA)));
        assert!(n[0].contains("not bound yet: the shadow does not mirror 0xbf000"), "{n:?}");
        // A mapped prefix (64 KiB of 0x79 pages) is not enough.
        let (_, lines) = s.apply(&host, &plan_of(&zleaves(Z_VA, 0x10), &[]), &[]);
        assert_eq!(s.covered(Z_VA, Z_VA + Z_SIZE), Err(0xcf000));
        assert!(host.lock().unwrap().zcull.borrow().is_empty());
        assert!(!lines.iter().any(|l| l.contains("zcull")), "one waiting line per request: {lines:?}");
        let (changed, lines) = s.apply(&host, &plan_of(&zleaves(Z_VA, 0x79), &[]), &[]);
        assert_eq!(s.covered(Z_VA, Z_VA + Z_SIZE), Ok(()));
        let h = host.lock().unwrap();
        // One BIND, with the guest's VA, after every RM call of the plan.
        assert_eq!(h.zcull.borrow().as_slice(), &[(h.seen.borrow().len(), Z_CH, Z_VA, MODE_SEPARATE_BUFFER)]);
        assert_eq!(s.zcull.get(Z_TSG).unwrap().state, ZState::Bound);
        assert!(
            changed
                && lines.iter().any(|l| l.contains(
                    "SEPARATE_BUFFER bound on the guest's buffer (121 leaf/leaves, 0 in guest RAM, first Fb(1000bf000) size 0x1000 kind 0x6)"
                )),
            "{lines:?}"
        );
    }

    /// A lease whose range is mirrored already is bound at the request, and an unmap outside
    /// the range leaves it alone.
    #[test]
    fn a_zcull_lease_on_a_mapped_range_is_bound_at_once_and_survives_other_unmaps() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, false);
        let mut leaves = zleaves(Z_VA, 0x79);
        leaves.push((0x1000, BASE + 0x1000, 0x1000, 6));
        leaves.push((REGION + 0x1000, BASE + 0x40_0000, 0x1000, 6));
        s.apply(&host, &plan_of(&leaves, &[]), &[]);
        let n = s.zcull_request(&host, ZOp::Want(zreq(Z_VA)));
        assert!(n[0].contains("bound"), "{n:?}");
        // The guest unmaps a page below the buffer and one in another region.
        s.apply(&host, &plan_of(&zleaves(Z_VA, 0x79), &[0, REGION]), &[]);
        let h = host.lock().unwrap();
        assert_eq!(h.calls(Call::Unmap).len(), 2);
        assert_eq!(h.zcull.borrow().len(), 1, "still bound");
        assert_eq!(s.zcull.get(Z_TSG).unwrap().state, ZState::Bound);
    }

    /// The guest changes a leaf of the buffer (here: unmaps its last page): the host context
    /// is taken back to NO_CTXSW before the RM unmap, and is not bound again when the page
    /// comes back (its buffer then holds an older image).
    #[test]
    fn a_zcull_binding_is_taken_back_before_the_unmap_of_a_leaf_in_its_range() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, false);
        s.apply(&host, &plan_of(&zleaves(Z_VA, 0x79), &[]), &[]);
        s.zcull_request(&host, ZOp::Want(zreq(Z_VA)));
        let (changed, lines) = s.apply(&host, &plan_of(&zleaves(Z_VA, 0x78), &[]), &[]);
        {
            let h = host.lock().unwrap();
            let z = h.zcull.borrow();
            let seen = h.seen.borrow();
            assert_eq!(z.len(), 2);
            let (at, ch, va, mode) = z[1];
            assert_eq!((ch, va, mode), (Z_CH, 0, MODE_NO_CTXSW));
            // The next host call after the take-back is the unmap of the buffer's last page.
            assert_eq!((seen[at].call, seen[at].va, seen[at].len), (Call::Unmap, 0x137000, 0x1000));
            assert_eq!(seen.iter().filter(|c| c.call == Call::Unmap).count(), 1);
        }
        assert_eq!(s.zcull.get(Z_TSG).unwrap().state, ZState::TakenBack);
        assert!(changed && lines.iter().any(|l| l.contains("taken back to NO_CTXSW before the shadow unmaps [0x137000, 0x138000)")), "{lines:?}");
        // Mapped again: no new BIND for the same request.
        s.apply(&host, &plan_of(&zleaves(Z_VA, 0x79), &[]), &[]);
        assert_eq!(s.covered(Z_VA, Z_VA + Z_SIZE), Ok(()));
        assert_eq!(host.lock().unwrap().zcull.borrow().len(), 2);
    }

    /// A partial unmap outside the buffer that the RM refuses takes the whole run down, the
    /// buffer's leaves with it: the take-back comes before that second unmap.
    #[test]
    fn a_refused_split_takes_the_zcull_binding_back_before_the_whole_run_goes() {
        let host = Mutex::new(FakeHost {
            fail_unmap: vec![0x8f000],
            ..Default::default()
        });
        let mut s = sv(false, false);
        // One run of 0x80 pages from 0x10000; the buffer is its first 0x79 pages.
        s.apply(&host, &plan_of(&zleaves(0x10000, 0x80), &[]), &[]);
        assert_eq!(s.live_maps(), 1);
        s.zcull_request(&host, ZOp::Want(zreq(0x10000)));
        s.apply(&host, &plan_of(&zleaves(0x10000, 0x7f), &[]), &[]);
        let h = host.lock().unwrap();
        let z = h.zcull.borrow();
        let seen = h.seen.borrow();
        let unmaps: Vec<usize> = (0..seen.len()).filter(|i| seen[*i].call == Call::Unmap).collect();
        assert_eq!(unmaps.len(), 2);
        assert_eq!((seen[unmaps[0]].va, seen[unmaps[1]].va, seen[unmaps[1]].len), (0x8f000, 0x10000, 0x80000));
        assert_eq!(z.len(), 2);
        // Not before the refused unmap of the page outside the buffer, but before the run's.
        assert_eq!((z[1].0, z[1].3), (unmaps[1], MODE_NO_CTXSW));
        assert_eq!(s.zcull.get(Z_TSG).unwrap().state, ZState::TakenBack);
    }

    /// The guest empties the buffer's region and the shadow frees the region object with its
    /// mappings in one call: the take-back comes before that free.
    #[test]
    fn a_region_freed_whole_takes_the_zcull_binding_back_first() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, false);
        s.bulk_on = true;
        s.coalesce = false;
        s.apply(&host, &plan_of(&zleaves(Z_VA, 0x79), &[]), &[]);
        assert_eq!(s.live_maps(), 0x79);
        s.zcull_request(&host, ZOp::Want(zreq(Z_VA)));
        s.apply(&host, &plan_of(&[], &[0]), &[]);
        let h = host.lock().unwrap();
        let z = h.zcull.borrow();
        let seen = h.seen.borrow();
        assert_eq!(z.len(), 2);
        assert_eq!((z[1].1, z[1].2, z[1].3), (Z_CH, 0, MODE_NO_CTXSW));
        assert_eq!(seen[z[1].0].call, Call::ObjectFree);
        assert!(seen.iter().all(|c| c.call != Call::Unmap), "one free, no per-run unmap");
        assert!(h.live.borrow().is_empty());
    }

    /// A lease left on a VA space that is torn down (the mirror takes it back before it frees
    /// the TSG's last host channel) is taken back before the teardown's first unmap.
    #[test]
    fn the_teardown_takes_a_left_over_zcull_binding_back_first() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, false);
        s.apply(&host, &plan_of(&zleaves(Z_VA, 0x79), &[]), &[]);
        s.zcull_request(&host, ZOp::Want(zreq(Z_VA)));
        let before = host.lock().unwrap().seen.borrow().len();
        s.free(&host);
        let h = host.lock().unwrap();
        let z = h.zcull.borrow();
        assert_eq!(z.len(), 2, "taken back once, not at every step");
        assert_eq!((z[1].0, z[1].3), (before, MODE_NO_CTXSW));
        assert_eq!(h.seen.borrow()[before].call, Call::Unmap);
    }

    /// The mirror's drop (the guest's unbind, the last host channel's free) and a new buffer
    /// reach the host in order with the plans.
    #[test]
    fn a_zcull_drop_and_a_rebind_go_through_the_shadow() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, false);
        let mut leaves = zleaves(Z_VA, 0x79);
        leaves.extend(zleaves(REGION, 0x79));
        s.apply(&host, &plan_of(&leaves, &[]), &[]);
        s.zcull_request(&host, ZOp::Want(zreq(Z_VA)));
        s.zcull_request(&host, ZOp::Want(zreq(REGION)));
        s.zcull_request(&host, ZOp::Drop { tsg: Z_TSG, why: "at the guest's unbind" });
        let modes: Vec<(u64, u32)> = host.lock().unwrap().zcull.borrow().iter().map(|z| (z.2, z.3)).collect();
        assert_eq!(
            modes,
            vec![(Z_VA, MODE_SEPARATE_BUFFER), (0, MODE_NO_CTXSW), (REGION, MODE_SEPARATE_BUFFER), (0, MODE_NO_CTXSW)]
        );
        assert!(s.zcull.is_empty());
        // Nothing is left to take back when the buffer is unmapped afterwards.
        s.apply(&host, &plan_of(&[], &[0, REGION]), &[]);
        assert_eq!(host.lock().unwrap().zcull.borrow().len(), 4);
    }

    /// A buffer the guest mapped over sparse VA lives in the sparse object. When the object
    /// goes (part of its range is no longer sparse) the buffer's leaves lose their host
    /// mappings with it and come back later in the same sync: the binding is taken back
    /// before that free, and stays taken back.
    #[test]
    fn a_zcull_binding_is_taken_back_before_the_sparse_object_under_it_is_freed() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, true);
        let (lo, hi) = (Z_VA, Z_VA + 0x79000);
        let range = [(0x1_0000, REGION)];
        s.apply(&host, &sparse_plan(&[], &[], &range), &[]);
        // The guest maps its buffer into the range: into the object, no object made.
        let around = [(0x1_0000, lo), (hi, REGION)];
        s.apply(&host, &sparse_plan(&zleaves(lo, 0x79), &[], &around), &[]);
        let obj = s.sparse_container(lo, hi).map(|(_, hd, sparse)| (hd, sparse)).unwrap();
        assert!(obj.1);
        s.zcull_request(&host, ZOp::Want(zreq(lo)));
        assert_eq!(s.zcull.get(Z_TSG).unwrap().state, ZState::Bound);
        // The last page of the range turns invalid in the guest; the buffer's unit has no
        // change of its own.
        let less = [(0x1_0000, lo), (hi, REGION - 0x1000)];
        let (_, lines) = s.apply(&host, &sparse_plan(&[], &[], &less), &[]);
        let h = host.lock().unwrap();
        let (z, seen) = (h.zcull.borrow(), h.seen.borrow());
        assert_eq!(z.len(), 2, "taken back once: {z:?}");
        assert_eq!((z[1].1, z[1].2, z[1].3), (Z_CH, 0, MODE_NO_CTXSW));
        assert_eq!(seen[z[1].0].call, Call::ObjectFree, "the next host call is the object's free");
        assert_eq!(s.covered(lo, hi), Ok(()), "the leaves are mapped again");
        assert_eq!(s.zcull.get(Z_TSG).unwrap().state, ZState::TakenBack);
        assert!(lines.iter().any(|l| l.contains("taken back to NO_CTXSW before the shadow unmaps")), "{lines:?}");
    }

    /// A sparse page arrives beside the buffer (the region object is replaced by run
    /// objects), then inside the VA of the run that holds the buffer (the run object is
    /// replaced): the first takes the binding back before the region object goes. A buffer
    /// with a sparse page in it is never bound: its save would be dropped there.
    #[test]
    fn a_zcull_binding_does_not_survive_a_region_or_run_object_replaced_for_sparse_va() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, true);
        // The buffer and 7 pages behind it, one run.
        s.apply(&host, &plan_of(&zleaves(Z_VA, 0x80), &[]), &[]);
        s.zcull_request(&host, ZOp::Want(zreq(Z_VA)));
        s.apply(&host, &sparse_plan(&[], &[], &[(0x1f_0000, REGION)]), &[]);
        {
            let h = host.lock().unwrap();
            let (z, seen) = (h.zcull.borrow(), h.seen.borrow());
            assert_eq!((z.len(), z[1].3), (2, MODE_NO_CTXSW));
            assert_eq!((seen[z[1].0].call, s.sparse_stats.converted), (Call::ObjectFree, 1));
        }
        // A new guest request for the same buffer (it rebinds): bound on the run object.
        s.zcull_request(&host, ZOp::Drop { tsg: Z_TSG, why: "at the guest's unbind" });
        s.zcull_request(&host, ZOp::Want(zreq(Z_VA)));
        assert_eq!((s.zcull.get(Z_TSG).unwrap().state, s.run_objs.len()), (ZState::Bound, 1));
        // The last page of the run (outside the buffer) turns sparse: the run object goes.
        let gone = Z_VA + 0x7f000;
        let more = [(gone, gone + 0x1000), (0x1f_0000, REGION)];
        s.apply(&host, &sparse_plan(&zleaves(Z_VA, 0x7f), &[], &more), &[]);
        {
            let h = host.lock().unwrap();
            let (z, seen) = (h.zcull.borrow(), h.seen.borrow());
            assert_eq!((z.len(), z[3].3), (4, MODE_NO_CTXSW), "{z:?}");
            assert_eq!(seen[z[3].0].call, Call::ObjectFree, "before the run object's free");
            assert_eq!(s.zcull.get(Z_TSG).unwrap().state, ZState::TakenBack);
            assert_eq!(s.covered(Z_VA, Z_VA + Z_SIZE), Ok(()));
        }
        // A page of the buffer sparse: a new request waits.
        s.zcull_request(&host, ZOp::Drop { tsg: Z_TSG, why: "at the guest's unbind" });
        let hole = Z_VA + 0x40000;
        let leaves: Vec<_> = zleaves(Z_VA, 0x7f).into_iter().filter(|l| l.0 != hole).collect();
        let more = [(hole, hole + 0x1000), more[0], more[1]];
        s.apply(&host, &sparse_plan(&leaves, &[], &more), &[]);
        s.zcull_request(&host, ZOp::Want(zreq(Z_VA)));
        assert_eq!(s.zcull.get(Z_TSG).unwrap().state, ZState::Waiting);
        assert_eq!(host.lock().unwrap().zcull.borrow().len(), 4, "no BIND");
        // The guest maps the page: that plan binds.
        s.apply(&host, &sparse_plan(&zleaves(Z_VA, 0x7f), &[], &more[1..]), &[]);
        assert_eq!(s.zcull.get(Z_TSG).unwrap().state, ZState::Bound);
    }

    /// Sysmem 4 KiB leaves `(va, iova)` of registered descriptor 7 (IOVA base `SYS`).
    fn splan_of(leaves: &[(u64, u64)], units: &[u64]) -> Plan {
        let mut by: BTreeMap<u64, Vec<ToMap>> = units.iter().map(|u| (*u, Vec::new())).collect();
        for &(va, iova) in leaves {
            by.entry(va & !(REGION - 1)).or_default().push(ToMap {
                va,
                leaf: Leaf { target: Target::Sys(iova), size: 0x1000, kind: 6, cached: false, prot: 0 },
                h_mem: 7,
                off: iova - SYS,
                snoop: true,
                map_kind: Some(6),
                cached: false,
            });
        }
        Plan {
            root: BASE,
            units: by.into_iter().collect(),
            ..Default::default()
        }
    }

    /// `n` leaves from `va0` whose pages run backwards (the order a LIFO page pool hands out).
    fn scattered(va0: u64, n: u64) -> Vec<(u64, u64)> {
        (0..n).map(|i| (va0 + i * 0x1000, SYS + 0x10_0000 + (n - 1 - i) * 0x1000)).collect()
    }

    fn gsv() -> ShadowVas {
        let mut s = sv(false, true);
        s.gather_on = true;
        s
    }

    #[test]
    fn a_scattered_sysmem_stretch_is_mapped_through_one_gather() {
        let host = Mutex::new(FakeHost::default());
        let mut s = gsv();
        let leaves = scattered(0x10000, 32);
        let (_, lines) = s.apply(&host, &splan_of(&leaves, &[]), &[]);
        let h = host.lock().unwrap();
        assert_eq!(h.kinds(), vec![Call::Gather, Call::ObjectAlloc, Call::Map]);
        let (g, pages) = h.gathered.iter().next().unwrap();
        // The pages in VA order, each the filter's descriptor and offset.
        assert_eq!(pages.len(), 32);
        assert_eq!(pages[0], (7, 0x10_0000 + 31 * 0x1000));
        assert_eq!(pages[31], (7, 0x10_0000));
        let m = &h.calls(Call::Map)[0];
        assert_eq!((m.va, m.len), (0x10000, 32 * 0x1000));
        assert_eq!(h.live.borrow().values().next().unwrap().1, *g);
        // The leaves keep the guest's addresses as their identity.
        assert_eq!(s.lookup(0x10000).map(|(_, l)| l.target), Some(Target::Sys(SYS + 0x10_0000 + 31 * 0x1000)));
        assert_eq!((s.stats.gathers, s.stats.gathered_leaves, s.live_maps()), (1, 32, 1));
        assert!(lines[0].contains("gather alloc 1"));
    }

    #[test]
    fn contiguous_short_or_mixed_stretches_are_not_gathered() {
        let host = Mutex::new(FakeHost::default());
        let mut s = gsv();
        // 32 ascending pages coalesce by themselves; 10 scattered are below the minimum.
        let mut leaves: Vec<(u64, u64)> = (0..32u64).map(|i| (0x10000 + i * 0x1000, SYS + 0x20_0000 + i * 0x1000)).collect();
        leaves.extend(scattered(0x80000, 10));
        s.apply(&host, &splan_of(&leaves, &[]), &[]);
        let h = host.lock().unwrap();
        assert!(h.calls(Call::Gather).is_empty());
        assert_eq!(h.calls(Call::Map).len(), 1 + 10);
        drop(h);
        // A kind change and a VA hole end a stretch: 16 + 16 scattered leaves around a hole
        // make two gathers, never one across the hole.
        let host = Mutex::new(FakeHost::default());
        let mut s = gsv();
        let mut leaves = scattered(0x10000, 16);
        leaves.extend(scattered(0x21000, 16)); // 0x20000 is a hole
        s.apply(&host, &splan_of(&leaves, &[]), &[]);
        let h = host.lock().unwrap();
        assert_eq!(h.calls(Call::Gather).len(), 2);
        assert_eq!(
            h.calls(Call::Map).iter().map(|m| (m.va, m.len)).collect::<Vec<_>>(),
            vec![(0x10000, 0x10000), (0x21000, 0x10000)]
        );
    }

    #[test]
    fn a_refused_gather_maps_run_by_run_from_the_registered_descriptor() {
        let host = Mutex::new(FakeHost {
            fail_gather: true,
            ..Default::default()
        });
        let mut s = gsv();
        let (_, lines) = s.apply(&host, &splan_of(&scattered(0x10000, 20), &[]), &[]);
        let h = host.lock().unwrap();
        assert_eq!(h.calls(Call::Map).len(), 20);
        assert!(h.live.borrow().values().all(|(_, m)| *m == 7));
        assert_eq!(s.stats.gathers_refused, 1);
        assert!(lines.iter().any(|l| l.contains("gather of 20 leaves") && l.contains("refused")));
    }

    /// [`splan_of`] with GPU cacheable leaves.
    fn hot_plan(leaves: &[(u64, u64)], units: &[u64]) -> Plan {
        let mut p = splan_of(leaves, units);
        for m in p.units.iter_mut().flat_map(|(_, w)| w.iter_mut()) {
            m.leaf.cached = true;
            m.cached = true;
        }
        p
    }

    /// The backing `(handle, offset)` of every live mapped page of the fake host, by VA.
    fn backing(h: &FakeHost) -> BTreeMap<u64, (u32, u64)> {
        let maps = h.maps.borrow();
        let live = h.live.borrow();
        live.iter()
            .flat_map(|((_, va), (len, mem))| {
                let off = maps[va].0;
                (0..len / 0x1000).map(move |i| (va + i * 0x1000, (*mem, off + i * 0x1000)))
            })
            .collect()
    }

    /// A GPU cacheable stretch is gathered too, and the gather is then the one address of its
    /// pages: a second VA space maps such a page from it, and it lives until that map goes.
    #[test]
    fn a_cacheable_page_is_mapped_from_one_address_in_every_va_space() {
        let host = Mutex::new(FakeHost::default());
        let mut s = gsv();
        let mut t = ShadowVas::with_vas(0x78, s.budget.clone());
        t.bulk_on = false;
        let leaves = scattered(0x10000, 32);
        s.apply(&host, &hot_plan(&leaves, &[]), &[]);
        let g = *host.lock().unwrap().gathered.keys().next().unwrap();
        assert_eq!(host.lock().unwrap().calls(Call::Map).len(), 1);
        assert_eq!(host.lock().unwrap().cached.borrow().as_slice(), &[(0x10000, 0x20000)]);
        // Two of the pages and a new one, in the other VA space.
        let shared = [(0x40_0000, leaves[3].1), (0x40_1000, leaves[9].1), (0x40_2000, SYS + 0x70_0000)];
        t.apply(&host, &hot_plan(&shared, &[]), &[]);
        {
            let b = backing(&host.lock().unwrap());
            assert_eq!(b[&0x40_0000], (g, 0x3000));
            assert_eq!(b[&0x40_1000], (g, 0x9000));
            assert_eq!(b[&0x40_2000], (7, 0x70_0000));
        }
        // The first VA space empties: the gather stays for the other one (the fake host
        // refuses a free of a mapped gather), and goes with its last map.
        s.apply(&host, &hot_plan(&[], &[0]), &[]);
        assert!(host.lock().unwrap().calls(Call::GatherFree).is_empty());
        t.apply(&host, &hot_plan(&[], &[0x40_0000]), &[]);
        assert_eq!(host.lock().unwrap().calls(Call::GatherFree).len(), 1);
        // The pages are free for a gather again.
        s.apply(&host, &hot_plan(&leaves, &[]), &[]);
        assert_eq!(host.lock().unwrap().calls(Call::Gather).len(), 2);
    }

    /// A page mapped cacheable from its descriptor stays there: the stretch around it is
    /// gathered in two parts. A page named twice in a stretch is one page of the gather.
    #[test]
    fn a_page_with_an_address_keeps_it_when_the_stretch_around_it_is_gathered() {
        let host = Mutex::new(FakeHost::default());
        let mut s = gsv();
        let mut t = ShadowVas::with_vas(0x78, s.budget.clone());
        let mut leaves = scattered(0x10000, 64);
        t.apply(&host, &hot_plan(&[(0x40_0000, leaves[20].1)], &[]), &[]);
        leaves[50].1 = leaves[45].1;
        s.apply(&host, &hot_plan(&leaves, &[]), &[]);
        let h = host.lock().unwrap();
        let b = backing(&h);
        assert_eq!(b[&leaves[20].0], (7, leaves[20].1 - SYS));
        assert_eq!(b[&leaves[50].0], b[&leaves[45].0]);
        // One address per page over everything mapped.
        let page = |(m, o): (u32, u64)| h.gathered.get(&m).map_or((m, o), |p| p[(o / 0x1000) as usize]);
        let mut home: BTreeMap<(u32, u64), (u32, u64)> = BTreeMap::new();
        for (va, at) in &b {
            assert_eq!(*home.entry(page(*at)).or_insert(*at), *at, "va {va:#x}");
        }
        assert_eq!(h.gathered.values().map(Vec::len).collect::<Vec<_>>(), vec![20, 29]);
    }

    /// The guest moves one page out of a cacheable gather and back: the page then comes from
    /// its descriptor, because a gather's lines are only known to be clean when it is made.
    #[test]
    fn a_page_that_left_a_cacheable_gather_does_not_come_back_to_it() {
        let host = Mutex::new(FakeHost::default());
        let mut s = gsv();
        let leaves = scattered(0x10000, 32);
        s.apply(&host, &hot_plan(&leaves, &[]), &[]);
        let mut moved = leaves.clone();
        moved[5].1 = SYS + 0x40_0000;
        s.apply(&host, &hot_plan(&moved, &[]), &[]);
        s.apply(&host, &hot_plan(&leaves, &[]), &[]);
        let h = host.lock().unwrap();
        assert_eq!(backing(&h)[&leaves[5].0], (7, leaves[5].1 - SYS));
        assert_eq!(h.gathered.len(), 1);
        drop(h);
        assert_eq!(s.live_maps(), 3);
    }

    #[test]
    fn a_gather_lives_until_its_last_mapping_is_gone() {
        for bulk in [false, true] {
            let host = Mutex::new(FakeHost::default());
            let mut s = gsv();
            s.bulk_on = bulk;
            let leaves = scattered(0x10000, 32);
            s.apply(&host, &splan_of(&leaves, &[]), &[]);
            // The guest moves page 5: the gather run is split around it, the gather stays.
            let mut moved = leaves.clone();
            moved[5].1 = SYS + 0x40_0000;
            s.apply(&host, &splan_of(&moved, &[]), &[]);
            {
                let h = host.lock().unwrap();
                assert!(h.calls(Call::GatherFree).is_empty());
                assert_eq!(h.gathered.len(), 1);
            }
            assert_eq!(s.live_maps(), 3);
            assert_eq!(s.lookup(0x15000).map(|(_, l)| l.target), Some(Target::Sys(SYS + 0x40_0000)));
            // The guest empties the region: the gather is freed only after its mappings
            // (the fake RM asserts that), by unmaps or with the region object.
            s.apply(&host, &splan_of(&[], &[0]), &[]);
            let h = host.lock().unwrap();
            assert_eq!(h.calls(Call::GatherFree).len(), 1, "bulk {bulk}");
            assert!(h.gathered.is_empty() && h.live.borrow().is_empty());
            assert_eq!((s.live_maps(), s.budget.live()), (0, 0));
        }
    }

    #[test]
    fn the_teardown_frees_gathers_after_their_mappings() {
        for bulk in [false, true] {
            let host = Mutex::new(FakeHost::default());
            let mut s = gsv();
            s.bulk_on = bulk;
            s.apply(&host, &splan_of(&scattered(0x10000, 32), &[]), &[]);
            s.apply(&host, &splan_of(&scattered(REGION + 0x10000, 32), &[]), &[]);
            s.free(&host);
            let h = host.lock().unwrap();
            assert_eq!(h.calls(Call::GatherFree).len(), 2);
            assert!(h.gathered.is_empty() && h.live.borrow().is_empty());
            assert_eq!(*h.kinds().last().unwrap(), Call::ObjectFree);
        }
    }
    /// Leaves at every other 4 KiB page of region `u` (no two coalesce): `n` of them.
    fn spread(u: u64, n: u64) -> Vec<(u64, u64, u64, u8)> {
        (0..n).map(|i| (u + 0x2000 * i, BASE + u + 0x2000 * i, 0x1000, 6)).collect()
    }

    /// 2026-09-25: no split storm on an exhausted host. A region object refused with
    /// NO_MEMORY (or by the host VRAM floor, which answers the same) makes no per-leaf
    /// object and stops the sync: one RM call in all, every leaf failed.
    #[test]
    fn a_region_refused_for_memory_makes_no_per_leaf_calls_and_stops_the_sync() {
        let host = Mutex::new(FakeHost { alloc_status: Some(0x51), ..Default::default() });
        let mut s = sv(false, false);
        let mut leaves = spread(0, 64);
        leaves.extend(spread(REGION, 64));
        let p = plan_of(&leaves, &[]);
        let (changed, lines) = s.apply(&host, &p, &[]);
        assert!(changed);
        let h = host.lock().unwrap();
        assert_eq!(h.calls(Call::ObjectAlloc).len(), 1, "{:?}", h.kinds());
        assert!(h.calls(Call::Map).is_empty());
        assert_eq!(s.stats.exhausted, 128);
        assert_eq!(s.stats.exhausted_syncs, 1);
        assert!(lines.iter().any(|l| l.contains("host protection")), "{lines:?}");
        // The next sync with the same leaves makes no call either: they are failed until
        // the guest changes them.
        drop(h);
        s.apply(&host, &p, &[]);
        assert_eq!(host.lock().unwrap().calls(Call::ObjectAlloc).len(), 1);
    }

    /// A region refused for another reason (a VA collision with the host's own buffers
    /// answers INSUFFICIENT_RESOURCES) still falls back to per-leaf objects, but gives the
    /// region up after LEAF_OBJECT_FAILURES_PER_REGION refused ones.
    #[test]
    fn per_leaf_objects_stop_after_a_few_refusals_in_a_region() {
        let host = Mutex::new(FakeHost { alloc_status: Some(0x1A), ..Default::default() });
        let mut s = sv(false, false);
        let mut leaves = spread(0, 32);
        leaves.extend(spread(REGION, 32));
        let p = plan_of(&leaves, &[]);
        s.apply(&host, &p, &[]);
        let h = host.lock().unwrap();
        // Per region: the region object and LEAF_OBJECT_FAILURES_PER_REGION leaf objects.
        assert_eq!(
            h.calls(Call::ObjectAlloc).len(),
            2 * (1 + LEAF_OBJECT_FAILURES_PER_REGION),
            "{:?}",
            h.kinds()
        );
        assert_eq!(s.stats.exhausted, 2 * (32 - LEAF_OBJECT_FAILURES_PER_REGION as u64));
        assert_eq!(s.stats.exhausted_syncs, 0);
    }

    /// A coalesced map refused with NO_MEMORY is not retried leaf by leaf (it was one call
    /// per leaf, up to 512 per region), and nothing else is mapped in the sync.
    #[test]
    fn a_coalesced_map_refused_for_memory_is_not_retried_leaf_by_leaf() {
        let host = Mutex::new(FakeHost { map_status: Some(0x51), ..Default::default() });
        let mut s = sv(false, false);
        let mut leaves: Vec<_> = (0..16u64).map(|i| (i * 0x1000, BASE + i * 0x1000, 0x1000, 6)).collect();
        leaves.extend(spread(REGION, 8));
        let p = plan_of(&leaves, &[]);
        s.apply(&host, &p, &[]);
        let h = host.lock().unwrap();
        assert_eq!(h.calls(Call::Map).len(), 1, "{:?}", h.kinds());
        assert_eq!(h.calls(Call::ObjectAlloc).len(), 1);
        assert_eq!(s.stats.map_failed, 16);
        assert_eq!(s.stats.exhausted, 8);
    }

    /// The video layout's filter: guest leaves the host VAS cannot hold (here below its base)
    /// are refused by name and never reach a map call; the default layout maps them.
    #[test]
    fn the_video_layout_refuses_leaves_below_its_base() {
        let mut fb = FakeFb::new(END + (64 << 20));
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64| ((a >> 12) << 8) | 1 | (0x06u64 << 56);
        let (root, pd2, pd1, pd0, pt) = (BASE, BASE + 0x1000, BASE + 0x2000, BASE + 0x3000, BASE + 0x4000);
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0 + 8, vid(pt));
        let x = BASE + 0x10_0000;
        for i in 0..4u64 {
            fb.write_u64(pt + 8 * (i + 1), pte(x + i * 0x1000));
        }
        let mem = GuestMemory::new();
        let mut front = ShadowFront::new(root);
        front.layout = Layout::video();
        let plan = front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        assert_eq!((plan.want, plan.refused_now), (0, 4));
        assert!(plan.notes.iter().any(|l| l.contains("below the video shadow VAS base")));
        let plan = ShadowFront::new(root).plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        assert_eq!((plan.want, plan.refused_now), (4, 0));
    }

    /// A guest leaf onto the device's private pages (an owned-GFXP slot of the VM's slice) is
    /// refused by name, whatever the reservation range allows; the rest map as before.
    #[test]
    fn a_leaf_onto_a_gfxp_slot_is_refused() {
        let mut fb = FakeFb::new(END + (64 << 20));
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64| ((a >> 12) << 8) | 1 | (0x06u64 << 56);
        let (root, pd2, pd1, pd0, pt) = (
            BASE,
            BASE + 0x1000,
            BASE + 0x2000,
            BASE + 0x3000,
            BASE + 0x4000,
        );
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0 + 8, vid(pt));
        let x = BASE + 0x10_0000;
        for i in 0..4u64 {
            fb.write_u64(pt + 8 * (i + 1), pte(x + i * 0x1000));
        }
        fb.set_private(vec![(x + 0x2000, x + 0x4000)]);
        let mem = GuestMemory::new();
        let plan = ShadowFront::new(root)
            .plan(&fb, &mem, BASE, END, 1, &[], &[])
            .unwrap();
        assert_eq!((plan.want, plan.refused_now), (2, 2));
        assert!(plan
            .notes
            .iter()
            .any(|l| l.contains("the device's private pages")));
        // So is a leaf into the carve-out with the BAR roots.
        fb.set_private(Vec::new());
        fb.set_carve_out(Some((x + 0x1000, x + 0x4000)));
        let plan = ShadowFront::new(root)
            .plan(&fb, &mem, BASE, END, 1, &[], &[])
            .unwrap();
        assert_eq!((plan.want, plan.refused_now), (1, 3));
    }

    /// The slot VA window is never mirrored: a guest leaf there is refused by name.
    #[test]
    fn a_leaf_in_the_slot_va_window_is_refused() {
        let w = (
            crate::gfxpslot::SLOT_VA_BASE,
            crate::gfxpslot::SLOT_VA_BASE + (54 << 20),
        );
        let l = Layout::fenced().with_slot_window(Some(w));
        assert!(l
            .unmirrorable(w.0 + 0x10_0000, w.0 + 0x10_1000)
            .unwrap()
            .contains("slot VA window"));
        assert_eq!(l.unmirrorable(0x1_2000_0000, 0x1_2000_1000), None);
        assert_eq!(l.fence, Layout::fenced().fence);
    }

    // ---- D16b: real compression per slice (compslice.rs). ----

    /// The policy of a slice that is the whole test reservation, host = guest addresses.
    fn policy() -> Arc<Policy> {
        Arc::new(Policy::new(&compslice::test_grant(BASE, END - BASE)).unwrap())
    }

    const DESCS: [(u32, u64, u64); 1] = [(7, 0x7fff_0000_0000, 0x4000_0000)];

    /// A guest root whose PD0 entry 0 is a dual PDE: 4 KiB leaves from `pt` and 64 KiB
    /// leaves from `bt`. Returns (root, pt, bt).
    fn dual_tree(fb: &mut FakeFb) -> (u64, u64, u64) {
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let (root, pd2, pd1, pd0, pt, bt) =
            (BASE, BASE + 0x1000, BASE + 0x2000, BASE + 0x3000, BASE + 0x4000, BASE + 0x5000);
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0, ((bt >> 8) << 4) | 0b010);
        fb.write_u64(pd0 + 8, vid(pt));
        (root, pt, bt)
    }

    /// A guest PTE: vidmem or sysmem (coherent) at `a`, `kind`, and a guest COMPTAGLINE in
    /// bits 55:36 (fb-model.md §2), which the device must never use.
    fn gpte(a: u64, kind: u8, sys: bool, ctl: u64) -> u64 {
        ((a >> 12) << 8) | if sys { 0b101 } else { 1 } | ((ctl & 0xF_FFFF) << 36) | ((kind as u64) << 56)
    }

    fn by_va(plan: &Plan) -> BTreeMap<u64, (Option<u8>, u32, u64)> {
        plan.units
            .iter()
            .flat_map(|(_, w)| w.iter().map(|m| (m.va, (m.map_kind, m.h_mem, m.off))))
            .collect()
    }

    /// Invariant (a), the filter: with the policy, compressible kinds map as they are on
    /// slice pages of 64 KiB, are downgraded at 4 KiB and in sysmem, and kinds off the
    /// allowlist are refused; every leaf carries an explicit kind. Without it (the switch
    /// off) the plan is D16's: every compressible kind mapped as its uncompressed twin, 0x0F
    /// mapped without an override.
    #[test]
    fn with_compression_the_allowlist_decides_each_leafs_kind() {
        let mut fb = FakeFb::new(END + (64 << 20));
        let (root, pt, bt) = dual_tree(&mut fb);
        let x = BASE + 0x10_0000;
        fb.write_u64(bt + 8, gpte(BASE + 0x20_0000, 0x0C, false, 0)); // VA 0x10000, 64 KiB
        fb.write_u64(bt + 16, gpte(BASE + 0x21_0000, 0x08, false, 0)); // VA 0x20000
        fb.write_u64(pt + 8, gpte(x, 0x0C, false, 0)); // VA 0x1000, 4 KiB
        // VA 0x2000: SMSKED_MESSAGE with a channel's number for an address, below the slice.
        // The walk drops 0x07 and above 0x0F as malformed (ptcache.rs).
        fb.write_u64(pt + 16, gpte(0x1_0000, 0x0F, false, 0));
        fb.write_u64(pt + 24, gpte(0x7fff_0000_1000, 0x08, true, 0)); // VA 0x3000: sysmem
        fb.write_u64(pt + 32, gpte(x + 0x3000, 0x03, false, 0)); // VA 0x4000: S8Z24
        let mem = GuestMemory::new();
        let mut front = ShadowFront::new(root);
        front.comp = Some(policy());
        let plan = front.plan(&fb, &mem, BASE, END, 1, &[], &DESCS).unwrap();
        let want: BTreeMap<u64, (Option<u8>, u32, u64)> = [
            (0x1000, (Some(0x03), 1, 0x10_0000)),
            (0x2000, (Some(0x0F), 1, 0)),
            (0x3000, (Some(0x06), 7, 0x1000)),
            (0x4000, (Some(0x03), 1, 0x10_3000)),
            (0x10000, (Some(0x0C), 1, 0x20_0000)),
            (0x20000, (Some(0x08), 1, 0x21_0000)),
        ]
        .into_iter()
        .collect();
        assert_eq!(by_va(&plan), want);
        assert_eq!((plan.refused_now, plan.downgraded), (0, 2));
        assert!(plan.notes.iter().any(|l| l.contains("DOWNGRADED leaf va 0x1000") && l.contains("4 KiB")));
        assert!(plan.notes.iter().any(|l| l.contains("DOWNGRADED leaf va 0x3000") && l.contains("guest RAM")));
        // The map calls carry exactly those kinds.
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, false);
        s.comp = front.comp.clone();
        s.apply(&host, &plan, &DESCS);
        let h = host.lock().unwrap();
        let kinds: BTreeMap<u64, Option<u8>> = h.maps.borrow().iter().map(|(va, (_, _, k))| (*va, *k)).collect();
        assert_eq!(kinds[&0x10000], Some(0x0C));
        assert_eq!(kinds[&0x20000], Some(0x08));
        assert_eq!(kinds[&0x1000], Some(0x03));
        // Switch off: D16.
        let plan = ShadowFront::new(root).plan(&fb, &mem, BASE, END, 1, &[], &DESCS).unwrap();
        let off: BTreeMap<u64, (Option<u8>, u32, u64)> = [
            (0x1000, (Some(0x03), 1, 0x10_0000)),
            (0x2000, (Some(0x0F), 1, 0)),
            (0x3000, (Some(0x06), 7, 0x1000)),
            (0x4000, (Some(0x03), 1, 0x10_3000)),
            (0x10000, (Some(0x03), 1, 0x20_0000)),
            (0x20000, (Some(0x06), 1, 0x21_0000)),
        ]
        .into_iter()
        .collect();
        assert_eq!(by_va(&plan), off);
        assert_eq!((plan.refused_now, plan.downgraded), (0, 4));
    }

    /// Invariant (c): the guest's COMPTAGLINE never reaches the host. Two trees that differ
    /// only in it give the same plan, and the map call has no comptag argument (the host
    /// RM writes 1 + SPA[35:16] itself).
    #[test]
    fn a_guest_comptag_line_changes_nothing() {
        let mem = GuestMemory::new();
        let plan_with = |ctl: u64| {
            let mut fb = FakeFb::new(END + (64 << 20));
            let (root, pt, bt) = dual_tree(&mut fb);
            fb.write_u64(bt + 8, gpte(BASE + 0x20_0000, 0x0C, false, ctl));
            fb.write_u64(pt + 8, gpte(BASE + 0x10_0000, 0x0E, false, ctl));
            let mut front = ShadowFront::new(root);
            front.comp = Some(policy());
            by_va(&front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap())
        };
        let clean = plan_with(0);
        assert_eq!(clean.len(), 2);
        for ctl in [1, 0x1_2345, 0xF_FFFF] {
            assert_eq!(plan_with(ctl), clean, "guest COMPTAGLINE {ctl:#x}");
        }
    }

    fn pte_own_line(off: u64, kind: Option<u8>) -> PteBlock {
        let k = kind.unwrap_or(6);
        PteBlock {
            page_size: 0x1_0000,
            comptag_line: if compslice::compressible(k) { compslice::comptag_line(BASE + off) } else { 0 },
            kind: k as u32,
            flags: 1,
        }
    }

    fn pte_next_line(off: u64, kind: Option<u8>) -> PteBlock {
        let mut b = pte_own_line(off, kind);
        b.comptag_line += 1;
        b
    }

    /// Invariant (a), the audit: the host PTEs of compressible runs are sampled (at most
    /// AUDIT_PER_APPLY per plan) and a clean answer changes nothing.
    #[test]
    fn the_audit_samples_compressible_runs_and_accepts_the_pages_own_line() {
        let p = policy();
        let leaves: Vec<(u64, u64, u64, u8)> =
            (0..6u64).map(|i| (0x40_0000 + i * 0x2_0000, BASE + 0x80_0000 + i * 0x2_0000, 0x1_0000, 0x0C)).collect();
        let mut plan = plan_of(&leaves, &[]);
        for (_, w) in plan.units.iter_mut() {
            for m in w.iter_mut() {
                m.map_kind = Some(0x0C);
            }
        }
        let host = Mutex::new(FakeHost { pte: Some(pte_own_line), ..Default::default() });
        let mut s = sv(false, false);
        s.comp = Some(p.clone());
        let (_, lines) = s.apply(&host, &plan, &[]);
        let h = host.lock().unwrap();
        assert_eq!(h.audited.borrow().len(), AUDIT_PER_APPLY);
        assert_eq!(p.audited.load(std::sync::atomic::Ordering::Relaxed), AUDIT_PER_APPLY as u64);
        assert!(!p.disabled());
        assert!(!lines.iter().any(|l| l.contains("ERROR")));
    }

    /// A PTE with another page's comptag line is an ERROR; compressible maps stop, the front
    /// re-plans every unit and the leaf is mapped again with its uncompressed twin.
    #[test]
    fn an_audit_violation_stops_compressible_maps_and_remaps_downgraded() {
        let mut fb = FakeFb::new(END + (64 << 20));
        let (root, _, bt) = dual_tree(&mut fb);
        fb.write_u64(bt + 8, gpte(BASE + 0x20_0000, 0x0C, false, 0));
        let mem = GuestMemory::new();
        let p = policy();
        let mut front = ShadowFront::new(root);
        front.comp = Some(p.clone());
        let plan = front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        let host = Mutex::new(FakeHost { pte: Some(pte_next_line), ..Default::default() });
        let mut s = sv(false, false);
        s.comp = Some(p.clone());
        let (_, lines) = s.apply(&host, &plan, &[]);
        assert!(lines.iter().any(|l| l.contains("ERROR compression: host PTE audit violation")), "{lines:?}");
        assert!(p.disabled());
        assert!(front.needs_sync(&fb, &[]));
        let plan = front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        assert_eq!(by_va(&plan)[&0x10000].0, Some(0x03));
        assert!(plan.notes.iter().any(|l| l.contains("stopped")));
        host.lock().unwrap().seen.borrow_mut().clear();
        s.apply(&host, &plan, &[]);
        let h = host.lock().unwrap();
        assert_eq!(h.kinds(), vec![Call::Unmap, Call::Map]);
        assert_eq!(h.maps.borrow()[&0x10000].2, Some(0x03));
    }

    /// The RTX 2070 host refuses DMA_GET_PTE_INFO as test-only: one WARN, never asked again.
    #[test]
    fn a_refused_audit_warns_once_and_is_not_asked_again() {
        let p = policy();
        let mut plan = plan_of(&[(0x40_0000, BASE + 0x80_0000, 0x1_0000, 0x0C)], &[]);
        plan.units[0].1[0].map_kind = Some(0x0C);
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, false);
        s.comp = Some(p.clone());
        let (_, lines) = s.apply(&host, &plan, &[]);
        assert!(lines.iter().any(|l| l.contains("WARN compression") && l.contains("EnableRmTestOnlyCode")));
        let mut plan2 = plan_of(&[(0x60_0000, BASE + 0xA0_0000, 0x1_0000, 0x0C)], &[]);
        plan2.units[0].1[0].map_kind = Some(0x0C);
        let (_, lines) = s.apply(&host, &plan2, &[]);
        assert!(!lines.iter().any(|l| l.contains("WARN compression")));
        assert_eq!(host.lock().unwrap().audited.borrow().len(), 1);
        assert!(!p.disabled());
    }

    // ---- Sparse ranges (the module docs), against the fake host. ----

    /// [`plan_of`] with the guest's sparse ranges named.
    fn sparse_plan(leaves: &[(u64, u64, u64, u8)], units: &[u64], sparse: &[(u64, u64)]) -> Plan {
        Plan {
            sparse: Some(sparse.to_vec()),
            ..plan_of(leaves, units)
        }
    }

    /// The VA the fake host's live sparse objects cover, merged.
    fn sparse_cover(h: &FakeHost) -> Vec<(u64, u64)> {
        crate::ptcache::merge_ranges(h.sparse_live.values().copied().collect())
    }

    /// The live map at `va`: the virtual object it was made into.
    fn dma_of(h: &FakeHost, va: u64) -> Option<u32> {
        h.live.borrow().keys().find(|(_, v)| *v == va).map(|(d, _)| *d)
    }

    #[test]
    fn sparse_pieces_cover_the_range_exactly_and_stay_inside_their_region() {
        // The D3D12 range of 2026-10-13: 15 PTEs of 64 KiB, then 15 directory entries.
        assert_eq!(
            sparse_pieces(0x4b1_0000, 0x6a0_0000),
            vec![(0x4b1_0000, 0x4c0_0000), (0x4c0_0000, 0x6a0_0000)]
        );
        // 4 KiB ends around a 64 KiB aligned middle.
        assert_eq!(
            sparse_pieces(0x5000, 0x2_3000),
            vec![(0x5000, 0x1_0000), (0x1_0000, 0x2_0000), (0x2_0000, 0x2_3000)]
        );
        // Across a 64 KiB boundary without a whole big page: one 4 KiB piece.
        assert_eq!(sparse_pieces(0xF000, 0x1_1000), vec![(0xF000, 0x1_1000)]);
        // Across a 2 MiB boundary without a whole unit: one piece on each side.
        assert_eq!(
            sparse_pieces(REGION - 0x1_0000, REGION + 0x3000),
            vec![(REGION - 0x1_0000, REGION), (REGION, REGION + 0x3000)]
        );
        assert_eq!(sparse_pieces(REGION, 3 * REGION), vec![(REGION, 3 * REGION)]);
        assert_eq!(sparse_pieces(REGION, REGION + 0x1000), vec![(REGION, REGION + 0x1000)]);
        for (lo, hi) in [(0x3000u64, 5 * REGION + 0x7000), (REGION - 0x1000, 2 * REGION), (0, 0x1000)] {
            let p = sparse_pieces(lo, hi);
            assert_eq!((p[0].0, p[p.len() - 1].1), (lo, hi));
            assert!(p.windows(2).all(|w| w[0].1 == w[1].0), "{p:x?}");
            for (a, b) in p {
                let units = a % REGION == 0 && b % REGION == 0;
                assert!(units || a & !(REGION - 1) == (b - 1) & !(REGION - 1), "[{a:#x}, {b:#x}) crosses a region");
            }
        }
        assert_eq!(subtract(&[(0, 10), (20, 30)], &[(5, 22), (25, 26)]), vec![(0, 5), (22, 25), (26, 30)]);
        assert_eq!(subtract(&[(0, 10)], &[]), vec![(0, 10)]);
        assert!(overlaps(&[(0, 10), (20, 30)], 9, 20) && !overlaps(&[(0, 10), (20, 30)], 10, 20));
        // A refused piece is halved between units, then between big pages.
        assert_eq!(split_sparse(0, 8 * REGION), Some(4 * REGION));
        assert_eq!(split_sparse(REGION, 2 * REGION), Some(REGION + REGION / 2));
        assert_eq!(split_sparse(0x1_0000, 0x2_0000), None);
        assert_eq!(split_sparse(0x1000, 0x9000), None);
    }

    /// A sparse PTE and a sparse directory entry of the guest reach the host as sparse
    /// objects over exactly their VA; the leaf beside the sparse PTE gets a per-leaf object
    /// (no region object shares the region); set B is cut out of a sparse range.
    #[test]
    fn a_sparse_pte_and_a_sparse_directory_entry_are_mirrored_exactly() {
        let mut fb = FakeFb::new(END + (64 << 20));
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64| ((a >> 12) << 8) | 1 | (6u64 << 56);
        let (root, pd2, pd1, pd0, pt, bt) =
            (BASE, BASE + 0x1000, BASE + 0x2000, BASE + 0x3000, BASE + 0x4000, BASE + 0x5000);
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0, ((bt >> 8) << 4) | 0b010);
        fb.write_u64(pd0 + 8, vid(pt));
        fb.write_u64(pt + 8, pte(BASE + 0x10_0000)); // VA 0x1000: a 4 KiB page
        fb.write_u64(bt + 8, 0x8); // VA 0x10000: a sparse 64 KiB PTE
        fb.write_u64(pd1 + 8, 0x8); // PD1[1]: 512 MiB sparse from 0x2000_0000
        let mem = GuestMemory::new();
        let mut front = ShadowFront::new(root);
        let plan = front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        assert_eq!(plan.sparse, Some(vec![(0x1_0000, 0x2_0000), (0x2000_0000, 0x4000_0000)]));
        let census = plan.notes.iter().find(|l| l.contains("sparse table entries")).expect("the census");
        assert!(census.contains("2 sparse table entries (1 directory, 1 of 64 KiB, 0 of 4 KiB), lowest VA 0x10000"), "{census}");
        assert!(census.contains("mirrors them as 2 sparse range(s) of 0x20010000 bytes") && census.ends_with("[diagnostic]"), "{census}");
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, true);
        let (changed, lines) = s.apply(&host, &plan, &[]);
        assert!(changed);
        {
            let h = host.lock().unwrap();
            assert_eq!(h.sparse_asked, vec![(0x1_0000, 0x2_0000), (0x2000_0000, 0x4000_0000)]);
            assert_eq!(sparse_cover(&h), vec![(0x1_0000, 0x2_0000), (0x2000_0000, 0x4000_0000)]);
            // The leaf: its own 4 KiB object, no 2 MiB region object beside the sparse PTE.
            let objs: Vec<(u64, u64)> = h.calls(Call::ObjectAlloc).iter().map(|c| (c.va, c.len)).collect();
            assert_eq!(objs, vec![(0x1000, 0x1000), (0x1_0000, 0x1_0000), (0x2000_0000, 0x2000_0000)]);
            assert_eq!(h.calls(Call::Map).len(), 1);
        }
        let note = lines.iter().find(|l| l.starts_with("shadow: sparse:")).expect("the sparse note");
        assert!(note.contains("2 guest range(s) of 0x20010000 bytes; mirrored by 2 sparse object(s) over 0x20010000 bytes"), "{note}");
        assert!(note.contains(", 0x0 bytes not mirrored") && note.contains("this sync: 2 made, 0 freed, 0 refused"), "{note}");
        // Nothing written: no plan, and a plan of leaves alone names no sparse ranges.
        assert!(front.plan(&fb, &mem, BASE, END, 1, &[], &[]).is_none());
        fb.write_u64(pt + 16, pte(BASE + 0x10_1000));
        let plan = front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        assert!(plan.sparse.is_none());
        s.apply(&host, &plan, &[]);
        // Set B takes 2 MiB out of the directory entry's range: the host builds its own
        // buffers there. The object over it goes, and the range is made again around it.
        let b = [(0x2040_0000, 0x2060_0000)];
        let plan = front.plan(&fb, &mem, BASE, END, 1, &b, &[]).unwrap();
        assert_eq!(
            plan.sparse,
            Some(vec![(0x1_0000, 0x2_0000), (0x2000_0000, 0x2040_0000), (0x2060_0000, 0x4000_0000)])
        );
        s.apply(&host, &plan, &[]);
        let h = host.lock().unwrap();
        assert_eq!(
            sparse_cover(&h),
            vec![(0x1_0000, 0x2_0000), (0x2000_0000, 0x2040_0000), (0x2060_0000, 0x4000_0000)]
        );
        assert_eq!(s.live_maps(), 2);
        assert!(s.summary().contains("; sparse: 3 guest range(s)"), "{}", s.summary());
    }

    /// A page the guest maps over sparse VA is mapped into the sparse object, and the way
    /// back is one unmap: the object stays, so no other VA of it changes. When part of the
    /// range stops being sparse the object goes and the rest is made again.
    #[test]
    fn a_page_over_sparse_va_is_mapped_into_the_sparse_object_and_back() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, true);
        s.apply(&host, &sparse_plan(&[], &[], &[(0x1_0000, 0x4_0000)]), &[]);
        let obj = *host.lock().unwrap().sparse_live.keys().next().expect("one sparse object");
        host.lock().unwrap().seen.borrow_mut().clear();
        // Sparse to mapped: 64 KiB at 0x20000.
        let leaf = (0x2_0000, BASE + 0x40_0000, 0x1_0000, 6);
        let there = [(0x1_0000, 0x2_0000), (0x3_0000, 0x4_0000)];
        let (_, lines) = s.apply(&host, &sparse_plan(&[leaf], &[], &there), &[]);
        {
            let h = host.lock().unwrap();
            assert_eq!(h.kinds(), vec![Call::Map], "no object made or freed");
            assert_eq!(dma_of(&h, 0x2_0000), Some(obj), "mapped into the sparse object");
            assert_eq!(sparse_cover(&h), vec![(0x1_0000, 0x4_0000)]);
            h.seen.borrow_mut().clear();
        }
        assert!(!lines.iter().any(|l| l.starts_with("shadow: sparse:")), "nothing to say: {lines:?}");
        assert_eq!((s.mapped_leaves(), s.sparse_stats.inside), (1, 1));
        // And back: the RM returns the VA to sparse at the unmap.
        s.apply(&host, &sparse_plan(&[], &[0], &[(0x1_0000, 0x4_0000)]), &[]);
        {
            let h = host.lock().unwrap();
            assert_eq!(h.kinds(), vec![Call::Unmap]);
            assert_eq!((h.live.borrow().len(), sparse_cover(&h)), (0, vec![(0x1_0000, 0x4_0000)]));
            h.seen.borrow_mut().clear();
        }
        // Mapped again, then the last 64 KiB of the range turns invalid in the guest: the
        // object would keep it reading zero, so it goes; what is still sparse is made
        // again and the leaf, in a unit the plan leaves alone, is mapped again.
        s.apply(&host, &sparse_plan(&[leaf], &[], &there), &[]);
        host.lock().unwrap().seen.borrow_mut().clear();
        let (_, lines) = s.apply(&host, &sparse_plan(&[], &[], &[(0x1_0000, 0x2_0000)]), &[]);
        let h = host.lock().unwrap();
        assert_eq!(
            h.kinds(),
            vec![Call::ObjectFree, Call::ObjectAlloc, Call::Map, Call::ObjectAlloc],
            "the object, the leaf's own object and map, the sparse piece"
        );
        assert_eq!(sparse_cover(&h), vec![(0x1_0000, 0x2_0000)]);
        assert_ne!(dma_of(&h, 0x2_0000), Some(obj));
        assert_eq!(s.lookup(0x2_0000).map(|(_, l)| l.target), Some(Target::Fb(BASE + 0x40_0000)));
        let note = lines.iter().find(|l| l.starts_with("shadow: sparse:")).expect("the sparse note");
        assert!(note.contains("1 made, 1 freed") && note.contains("1 object(s) cut (1 leaves mapped again)"), "{note}");
        assert_eq!(s.budget.live(), 1);
    }

    /// A sparse range that arrives in a region with a region object: the object is freed
    /// and its leaves are mapped again, the run of two in one object of its own size,
    /// counted with the time. A region that has the sparse range from the start never gets
    /// a region object.
    #[test]
    fn a_sparse_range_beside_leaves_moves_them_out_of_the_region_object() {
        let leaves = [(0x1000, BASE + 0x1000, 0x1000, 6), (0x2000, BASE + 0x2000, 0x1000, 6)];
        let sparse = [(0x10_0000, 0x11_0000)];
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, true);
        s.apply(&host, &plan_of(&leaves, &[]), &[]);
        assert_eq!(host.lock().unwrap().kinds(), vec![Call::ObjectAlloc, Call::Map]);
        host.lock().unwrap().seen.borrow_mut().clear();
        // The plan names the sparse range only: the unit's leaves did not change.
        let (_, lines) = s.apply(&host, &sparse_plan(&[], &[], &sparse), &[]);
        {
            let h = host.lock().unwrap();
            assert_eq!(h.kinds(), vec![Call::ObjectFree, Call::ObjectAlloc, Call::Map, Call::ObjectAlloc]);
            let objs: Vec<(u64, u64)> = h.calls(Call::ObjectAlloc).iter().map(|c| (c.va, c.len)).collect();
            assert_eq!(objs, vec![(0x1000, 0x2000), (0x10_0000, 0x1_0000)]);
            assert_eq!((h.live.borrow().len(), sparse_cover(&h)), (1, sparse.to_vec()));
        }
        assert_eq!((s.mapped_leaves(), s.live_maps(), s.budget.live()), (2, 1, 1));
        assert_eq!((s.sparse_stats.converted, s.sparse_stats.converted_leaves, s.sparse_stats.run_objects), (1, 2, 1));
        let note = lines.iter().find(|l| l.starts_with("shadow: sparse:")).expect("the sparse note");
        assert!(note.contains("1 region or run object(s) replaced (2 leaves unmapped for at most"), "{note}");
        // A new leaf in the region: its own object, no region object.
        host.lock().unwrap().seen.borrow_mut().clear();
        let more = [leaves[0], leaves[1], (0x8000, BASE + 0x8000, 0x1000, 6)];
        s.apply(&host, &plan_of(&more, &[]), &[]);
        assert_eq!(host.lock().unwrap().calls(Call::ObjectAlloc)[0].len, 0x1000);
        // The same end state in one plan: nothing is converted.
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, true);
        s.apply(&host, &sparse_plan(&leaves, &[], &sparse), &[]);
        let h = host.lock().unwrap();
        assert_eq!(h.calls(Call::ObjectAlloc).iter().filter(|c| c.len == REGION).count(), 0);
        assert_eq!((h.calls(Call::ObjectFree).len(), s.sparse_stats.converted), (0, 0));
        assert_eq!(sparse_cover(&h), sparse.to_vec());
    }

    /// A sparse object the host refuses (VA it holds itself) is halved until the refused
    /// part is one big page; that page stays unmapped, the rest is mirrored, and the piece
    /// is not asked for again until the guest's sparse ranges change.
    #[test]
    fn a_refused_sparse_object_is_halved_and_the_refused_piece_left_unmapped() {
        let bad = (4 * REGION, 4 * REGION + 0x1000);
        let host = Mutex::new(FakeHost {
            sparse_refuse: vec![(bad, crate::hostfloor::INSUFFICIENT_RESOURCES)],
            ..Default::default()
        });
        let mut s = sv(false, true);
        let (_, lines) = s.apply(&host, &sparse_plan(&[], &[], &[(0, 8 * REGION)]), &[]);
        let hole = (4 * REGION, 4 * REGION + 0x1_0000);
        {
            let h = host.lock().unwrap();
            assert_eq!(sparse_cover(&h), vec![(0, hole.0), (hole.1, 8 * REGION)]);
            assert_eq!(h.sparse_asked.len(), 17, "9 refused, 8 made");
        }
        assert_eq!((s.sparse_stats.made, s.sparse_stats.refused), (8, 9));
        assert!(lines.iter().any(|l| l.contains("refused 0x1a") && l.contains("a read there faults")), "{lines:?}");
        let note = lines.iter().find(|l| l.starts_with("shadow: sparse: shadow VAS")).expect("the sparse note");
        assert!(note.contains("0x10000 bytes not mirrored (they fault); this sync: 8 made, 0 freed, 9 refused"), "{note}");
        // A later sync without a sparse change does not ask again.
        s.apply(&host, &plan_of(&[(9 * REGION, BASE, 0x1000, 6)], &[]), &[]);
        assert_eq!(host.lock().unwrap().sparse_asked.len(), 17);
        // The guest's ranges change: the piece is tried again.
        s.apply(&host, &sparse_plan(&[], &[], &[(0, 8 * REGION + 0x1000)]), &[]);
        let h = host.lock().unwrap();
        assert_eq!(h.sparse_asked[17..], [hole, (8 * REGION, 8 * REGION + 0x1000)]);
        assert_eq!(sparse_cover(&h), vec![(0, hole.0), (hole.1, 8 * REGION + 0x1000)]);
    }

    /// The halving is bounded per sync, and an exhausted host is not asked for more: what
    /// is missing is tried at the next sync.
    #[test]
    fn sparse_refusals_are_bounded_and_an_exhausted_host_is_asked_again_later() {
        // Every piece refused: 1 + 16 halvings' worth of calls, then the pieces are given up.
        let all = ((0, u64::MAX), crate::hostfloor::INSUFFICIENT_RESOURCES);
        let host = Mutex::new(FakeHost { sparse_refuse: vec![all], ..Default::default() });
        let mut s = sv(false, true);
        s.apply(&host, &sparse_plan(&[], &[], &[(0, 1024 * REGION)]), &[]);
        {
            let h = host.lock().unwrap();
            assert_eq!(h.sparse_asked.len(), 2 * SPARSE_REFUSALS_PER_SYNC + 1);
            assert!(h.sparse_live.is_empty());
        }
        assert!(s.summary().contains("0 sparse object(s) over 0x0 bytes live (0x80000000 bytes not mirrored)"), "{}", s.summary());
        // Out of memory: one call, no halving, and the next sync tries again.
        let oom = ((0, u64::MAX), crate::hostfloor::NO_MEMORY);
        let host = Mutex::new(FakeHost { sparse_refuse: vec![oom], ..Default::default() });
        let mut s = sv(false, true);
        let (_, lines) = s.apply(&host, &sparse_plan(&[], &[], &[(0, 8 * REGION)]), &[]);
        assert_eq!(host.lock().unwrap().sparse_asked.len(), 1);
        assert!(lines.iter().any(|l| l.contains("the host is out of memory")), "{lines:?}");
        host.lock().unwrap().sparse_refuse.clear();
        s.apply(&host, &plan_of(&[], &[]), &[]);
        assert_eq!(sparse_cover(&host.lock().unwrap()), vec![(0, 8 * REGION)]);
    }

    /// A leaf the host does not map into its sparse object must not read zero there: the
    /// object goes, the leaf is tried in an object of its own, and the VA around it is made
    /// sparse again without it.
    #[test]
    fn a_leaf_refused_in_a_sparse_object_ends_the_object() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, true);
        s.apply(&host, &sparse_plan(&[], &[], &[(0x1_0000, 0x4_0000)]), &[]);
        host.lock().unwrap().map_refuse = vec![0x2_0000];
        let leaf = (0x2_0000, BASE + 0x40_0000, 0x1_0000, 6);
        let there = [(0x1_0000, 0x2_0000), (0x3_0000, 0x4_0000)];
        let (_, lines) = s.apply(&host, &sparse_plan(&[leaf], &[], &there), &[]);
        let h = host.lock().unwrap();
        assert_eq!(sparse_cover(&h), there.to_vec(), "no sparse object over the leaf's VA");
        assert!(h.live.borrow().is_empty() && s.lookup(0x2_0000).is_none());
        assert!(lines.iter().any(|l| l.contains("not mapped into the sparse object at 0x10000")), "{lines:?}");
        assert!(lines[0].contains("1 failed"), "{}", lines[0]);
        assert_eq!(s.sparse_stats.cut, 1);
        // The budget refuses the same way.
        drop(h);
        let host = Mutex::new(FakeHost::default());
        let mut s = ShadowVas::with_vas(0x77, MapBudget::new(0));
        s.apply(&host, &sparse_plan(&[], &[], &[(0x1_0000, 0x4_0000)]), &[]);
        let (_, lines) = s.apply(&host, &sparse_plan(&[leaf], &[], &there), &[]);
        assert_eq!(sparse_cover(&host.lock().unwrap()), there.to_vec());
        assert!(lines.iter().any(|l| l.contains("the mapping budget of 0 is reached")), "{lines:?}");
    }

    /// The guest drops its sparse range with the pages mapped over it (a D3D12 process
    /// detaches its low subtree): each object goes with its mappings in one free. The
    /// teardown does the same and leaves nothing on the host.
    #[test]
    fn sparse_objects_go_whole_with_their_leaves_and_with_the_teardown() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, true);
        let range = [(0x1_0000, 4 * REGION)];
        s.apply(&host, &sparse_plan(&[], &[], &range), &[]);
        let leaves = [(0x2_0000, BASE + 0x40_0000, 0x1_0000, 6), (2 * REGION, BASE + 0x80_0000, 0x1_0000, 6)];
        let there = [(0x1_0000, 0x2_0000), (0x3_0000, 2 * REGION), (2 * REGION + 0x1_0000, 4 * REGION)];
        s.apply(&host, &sparse_plan(&leaves, &[], &there), &[]);
        assert_eq!((host.lock().unwrap().sparse_live.len(), s.mapped_leaves()), (2, 2));
        host.lock().unwrap().seen.borrow_mut().clear();
        // Everything gone from the guest's tree.
        let (_, lines) = s.apply(&host, &sparse_plan(&[], &[0, 2 * REGION], &[]), &[]);
        {
            let h = host.lock().unwrap();
            assert_eq!(h.kinds(), vec![Call::ObjectFree, Call::ObjectFree], "no unmap call");
            assert!(h.sparse_live.is_empty() && h.live.borrow().is_empty());
        }
        assert!(lines[0].contains("-> 2 unmapped"), "{}", lines[0]);
        assert_eq!((s.mapped_leaves(), s.live_maps(), s.budget.live()), (0, 0, 0));
        // And back, then the teardown.
        s.apply(&host, &sparse_plan(&leaves, &[], &there), &[]);
        assert_eq!(sparse_cover(&host.lock().unwrap()), there.to_vec());
        let budget = s.budget.clone();
        let line = s.free(&host);
        let h = host.lock().unwrap();
        assert!(h.sparse_live.is_empty() && h.live.borrow().is_empty(), "{line}");
        assert_eq!(budget.live(), 0);
        assert_eq!(*h.kinds().last().unwrap(), Call::ObjectFree);
    }

    /// Leaves mapped into a sparse object from a gather, in a unit the plan leaves alone,
    /// are mapped again from the same gather when the object goes: the gather outlives the
    /// object and is never freed under a mapping (the fake host checks).
    #[test]
    fn a_gather_outlives_the_sparse_object_its_leaves_were_mapped_into() {
        let host = Mutex::new(FakeHost::default());
        let mut s = gsv();
        let (u2, u4) = (2 * REGION, 4 * REGION);
        s.apply(&host, &Plan { sparse: Some(vec![(u2, u4)]), ..Default::default() }, &[]);
        let obj = *host.lock().unwrap().sparse_live.keys().next().unwrap();
        // 32 scattered pages over the start of the range: one gather, one map into the object.
        let rest = (u2 + 0x2_0000, u4);
        let p = Plan { sparse: Some(vec![rest]), ..splan_of(&scattered(u2, 32), &[]) };
        s.apply(&host, &p, &[]);
        {
            let h = host.lock().unwrap();
            assert_eq!((h.gathered.len(), h.live.borrow().len()), (1, 1));
            assert_eq!(dma_of(&h, u2), Some(obj));
        }
        // The last page of the range turns invalid: the object goes, its 32 leaves are
        // mapped again from the gather (one run object: the unit holds sparse VA).
        let p = Plan { sparse: Some(vec![(rest.0, u4 - 0x1000)]), ..Default::default() };
        s.apply(&host, &p, &[]);
        let h = host.lock().unwrap();
        assert_eq!((h.gathered.len(), h.calls(Call::GatherFree).len()), (1, 0));
        assert_eq!((h.live.borrow().len(), s.mapped_leaves()), (1, 32));
        let g = *h.gathered.keys().next().unwrap();
        assert!(h.live.borrow().values().all(|(_, m)| *m == g));
        assert_eq!(sparse_cover(&h), vec![(rest.0, u4 - 0x1000)]);
        assert_eq!(s.sparse_stats.cut_leaves, 32);
        drop(h);
        // The guest unmaps them: the gather is freed with its last mapping.
        s.apply(&host, &Plan { sparse: Some(vec![(u2, u4 - 0x1000)]), ..splan_of(&[], &[u2]) }, &[]);
        let h = host.lock().unwrap();
        assert!(h.gathered.is_empty() && h.live.borrow().is_empty());
        assert_eq!(sparse_cover(&h), vec![(u2, u4 - 0x1000)]);
    }

    /// [`splan_of`] with the leaves the guest lets the card cache (`LVFIO_SYSMEM_GPU_CACHE`).
    fn cplan_of(leaves: &[(u64, u64, bool)], units: &[u64], sparse: Option<Vec<(u64, u64)>>) -> Plan {
        let all: Vec<(u64, u64)> = leaves.iter().map(|(va, iova, _)| (*va, *iova)).collect();
        let mut p = splan_of(&all, units);
        for m in p.units.iter_mut().flat_map(|(_, w)| w.iter_mut()) {
            m.leaf.cached = leaves.iter().any(|(va, _, c)| *va == m.va && *c);
            m.cached = m.leaf.cached;
        }
        Plan { sparse, ..p }
    }

    /// A cacheable guest-RAM leaf over sparse VA is mapped cacheable into the sparse object;
    /// the volatile bit alone maps it again in the same object; and when the object goes, a
    /// leaf in a unit the plan leaves alone comes back with its own attribute and backing.
    #[test]
    fn a_cacheable_leaf_over_sparse_va_keeps_its_attribute() {
        let host = Mutex::new(FakeHost::default());
        let mut s = gsv();
        let (a, b) = (0x2_0000, 0x2_1000);
        s.apply(&host, &sparse_plan(&[], &[], &[(0x1_0000, REGION)]), &[]);
        let obj = *host.lock().unwrap().sparse_live.keys().next().unwrap();
        let around = vec![(0x1_0000, a), (b + 0x1000, REGION)];
        // Adjacent in VA and in the backing, one cacheable, one volatile: two maps.
        let both = [(a, SYS + 0x5000, true), (b, SYS + 0x6000, false)];
        s.apply(&host, &cplan_of(&both, &[], Some(around.clone())), &[]);
        {
            let h = host.lock().unwrap();
            assert_eq!((dma_of(&h, a), dma_of(&h, b)), (Some(obj), Some(obj)));
            assert_eq!(*h.cached.borrow(), vec![(a, 0x1000)]);
        }
        // The guest swaps the volatile bits: nothing else changes.
        let swapped = [(a, SYS + 0x5000, false), (b, SYS + 0x6000, true)];
        s.apply(&host, &cplan_of(&swapped, &[], None), &[]);
        {
            let h = host.lock().unwrap();
            assert_eq!((h.calls(Call::Unmap).len(), h.sparse_live.contains_key(&obj)), (2, true));
            assert_eq!(*h.cached.borrow(), vec![(a, 0x1000), (b, 0x1000)]);
        }
        // The end of the range turns invalid: the object goes, the leaves come back.
        let less = vec![(0x1_0000, a), (b + 0x1000, REGION - 0x1000)];
        s.apply(&host, &Plan { sparse: Some(less), ..Default::default() }, &[]);
        let h = host.lock().unwrap();
        assert_eq!(h.cached.borrow().as_slice(), &[(a, 0x1000), (b, 0x1000), (b, 0x1000)]);
        assert_eq!(h.maps.borrow().get(&b).map(|m| m.0), Some(0x6000), "the same page");
        assert_eq!(s.lookup(b).map(|(_, l)| l.cached), Some(true));
        assert_eq!(s.lookup(a).map(|(_, l)| l.cached), Some(false));
        assert_eq!(s.stats.cached_maps, 3);
    }

    /// A region that moves its leaves out of the region object for a sparse range: scattered
    /// volatile ones keep their gather, the cacheable ones lose theirs with their last map and
    /// are gathered anew, so that the L2 is invalidated before they have an address again.
    #[test]
    fn a_converted_region_gathers_its_cacheable_leaves_anew() {
        let host = Mutex::new(FakeHost::default());
        let mut s = gsv();
        // 32 scattered cacheable pages from 0x10000, 32 scattered volatile ones behind them.
        let hot = scattered(0x1_0000, 32).into_iter().map(|(va, iova)| (va, iova, true));
        let cold = scattered(0x3_0000, 32).into_iter().map(|(va, iova)| (va, iova + 0x100_0000, false));
        let leaves: Vec<(u64, u64, bool)> = hot.chain(cold).collect();
        s.apply(&host, &cplan_of(&leaves, &[], None), &[]);
        let gather_of = |h: &FakeHost, va: u64| backing(h)[&va].0;
        let (hot0, cold0) = {
            let h = host.lock().unwrap();
            assert_eq!(h.gathered.len(), 2, "one per cache setting");
            assert_eq!(*h.cached.borrow(), vec![(0x1_0000, 0x2_0000)]);
            (gather_of(&h, 0x1_0000), gather_of(&h, 0x3_0000))
        };
        s.apply(&host, &Plan { sparse: Some(vec![(0x1f_0000, REGION)]), ..Default::default() }, &[]);
        let h = host.lock().unwrap();
        assert_eq!(s.sparse_stats.converted, 1);
        assert_eq!(gather_of(&h, 0x3_0000), cold0, "the volatile gather outlives the conversion");
        assert!(gather_of(&h, 0x1_0000) != hot0 && !h.gathered.contains_key(&hot0));
        assert_eq!(h.gathered.len(), 2);
        assert_eq!(*h.cached.borrow(), vec![(0x1_0000, 0x2_0000); 2]);
        assert_eq!(s.mapped_leaves(), 64);
    }

    /// The guest changes only the volatile bit of one page of a bound ZCULL buffer in guest
    /// RAM: that page is unmapped and mapped again, so the binding is taken back before it.
    #[test]
    fn a_changed_volatile_bit_in_a_zcull_buffer_takes_the_binding_back_first() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, true);
        let buffer = |hot: u64| -> Vec<(u64, u64, bool)> {
            (0..0x79).map(|i| (Z_VA + i * 0x1000, SYS + i * 0x1000, i < hot)).collect()
        };
        s.apply(&host, &cplan_of(&buffer(0x79), &[], None), &[]);
        assert_eq!(*host.lock().unwrap().cached.borrow(), vec![(Z_VA, 0x79000)]);
        s.zcull_request(&host, ZOp::Want(zreq(Z_VA)));
        assert_eq!(s.zcull.get(Z_TSG).unwrap().state, ZState::Bound);
        s.apply(&host, &cplan_of(&buffer(0x78), &[], None), &[]);
        let h = host.lock().unwrap();
        let (z, seen) = (h.zcull.borrow(), h.seen.borrow());
        assert_eq!((z.len(), z[1].3), (2, MODE_NO_CTXSW));
        assert_eq!((seen[z[1].0].call, seen[z[1].0].va), (Call::Unmap, Z_VA + 0x78000));
        assert_eq!(s.zcull.get(Z_TSG).unwrap().state, ZState::TakenBack);
    }

    /// A host that keeps page tables: every 4 KiB page mapped, by VA, and the bound ZCULL
    /// buffer. It refuses what the RM must never see: a map outside its object or over a
    /// live one, a guest page cacheable under two addresses at once or under one that may
    /// hold an old L2 line of it, and any unmap under a bound buffer.
    #[derive(Default)]
    struct PageHost {
        next: std::cell::Cell<u32>,
        /// Handle -> `[lo, hi)`, sparse.
        objects: BTreeMap<u32, (u64, u64, bool)>,
        gathers: BTreeMap<u32, Vec<u64>>,
        /// VA -> object, memory handle, offset in descriptor 7, cacheable, the map's number.
        #[allow(clippy::type_complexity)]
        pages: RefCell<BTreeMap<u64, (u32, u32, u64, bool, u32)>>,
        /// The L2: guest page -> the addresses (handle, offset) it may be cached under, and
        /// whether the page had another one since (a write there would not reach the line).
        #[allow(clippy::type_complexity)]
        lines: RefCell<BTreeMap<u64, BTreeMap<(u32, u64), bool>>>,
        /// The gathers made for cacheable maps.
        hot: BTreeSet<u32>,
        bound: std::cell::Cell<Option<(u64, u64)>>,
        refuse_splits: bool,
        /// A map in pages of another size than the object was made for is refused.
        one_size: bool,
        sizes: BTreeMap<u32, u32>,
    }

    impl PageHost {
        fn handle(&self) -> u32 {
            self.next.set(self.next.get() + 1);
            0x100 + self.next.get()
        }
        fn object(&mut self, lo: u64, hi: u64, sparse: bool) -> Result<u32, u32> {
            assert!(self.objects.values().all(|(a, b, _)| hi <= *a || lo >= *b), "[{lo:#x}, {hi:#x}) over a live object");
            let h = self.handle();
            self.objects.insert(h, (lo, hi, sparse));
            Ok(h)
        }
        fn cache(&self, phys: u64, at: (u32, u64)) {
            let mut lines = self.lines.borrow_mut();
            let lines = lines.entry(phys).or_default();
            assert_ne!(lines.get(&at), Some(&true), "page {phys:#x} cacheable at {at:x?} again with an old line");
            lines.values_mut().for_each(|stale| *stale = true);
            lines.insert(at, false);
        }
        fn invalidate_l2(&self) {
            // What is mapped may be cached again at once.
            self.lines.borrow_mut().retain(|phys, at| {
                at.retain(|_, stale| !*stale);
                self.pages.borrow().values().any(|m| m.2 == *phys && m.3)
            });
        }
        fn unbound(&self, lo: u64, hi: u64) {
            assert!(self.bound.get().is_none_or(|(a, b)| hi <= a || lo >= b), "[{lo:#x}, {hi:#x}) goes under a bound ZCULL buffer");
        }
    }

    impl crate::zcull::Host for PageHost {
        fn zcull_bind(&self, _channel: u32, va: u64, mode: u32) -> u32 {
            let buffer = (mode == MODE_SEPARATE_BUFFER).then_some((va, va + Z_SIZE));
            if let Some((lo, hi)) = buffer {
                assert!((lo..hi).step_by(0x1000).all(|p| self.pages.borrow().contains_key(&p)), "bound over a gap");
            }
            self.bound.set(buffer);
            sys::NV_OK
        }
        fn zcull_mode(&self, _channel: u32) -> (u32, u32) {
            (sys::NV_OK, if self.bound.get().is_some() { MODE_SEPARATE_BUFFER } else { MODE_NO_CTXSW })
        }
    }

    impl owntables::Host for PageHost {}

    impl ShadowHost for PageHost {
        fn alloc_virtual_fixed(&mut self, _vas: u32, va: u64, size: u64, p: Option<u64>, _f: bool) -> Result<u32, u32> {
            let h = self.object(va, va + size, false)?;
            if let Some(p) = p {
                self.sizes.insert(h, page_size_flag(p));
            }
            Ok(h)
        }
        fn alloc_sparse_fixed(&mut self, _vas: u32, va: u64, size: u64) -> Result<u32, u32> {
            self.object(va, va + size, true)
        }
        #[allow(clippy::too_many_arguments)]
        fn map_dma_fixed(&self, h_dma: u32, h_mem: u32, off: u64, len: u64, va: u64, ps: u32, _s: bool, _k: Option<u8>, _d: bool, cache: bool) -> u32 {
            let (lo, hi, _) = self.objects[&h_dma];
            if self.one_size && self.sizes.get(&h_dma).is_some_and(|p| *p != ps) {
                return 0x1f;
            }
            assert!(va >= lo && va + len <= hi, "map [{va:#x}, {:#x}) outside its object", va + len);
            let map = self.handle();
            for at in (0..len).step_by(0x1000) {
                let phys = match self.gathers.get(&h_mem) {
                    Some(g) => g[((off + at) >> 12) as usize],
                    None => off + at,
                };
                if cache {
                    assert!(h_mem == 7 || self.hot.contains(&h_mem), "cacheable through a gather made for volatile maps");
                    let other = self.pages.borrow().values().any(|m| m.2 == phys && m.3) && self.lines.borrow()[&phys].get(&(h_mem, off + at)) != Some(&false);
                    assert!(!other, "page {phys:#x} cacheable under two addresses");
                    self.cache(phys, (h_mem, off + at));
                }
                assert!(self.pages.borrow_mut().insert(va + at, (h_dma, h_mem, phys, cache, map)).is_none(), "mapped twice");
            }
            sys::NV_OK
        }
        fn unmap_dma(&self, h_dma: u32, _m: u32, va: u64, len: u64, _d: bool) -> u32 {
            self.unbound(va, va + len);
            let mut pages = self.pages.borrow_mut();
            let map = pages[&va].4;
            let more = |p: u64| pages.get(&p).is_some_and(|m| m.4 == map);
            if self.refuse_splits && (more(va.wrapping_sub(0x1000)) || more(va + len)) {
                return 0x1f;
            }
            for p in (va..va + len).step_by(0x1000) {
                assert_eq!(pages.remove(&p).map(|m| m.0), Some(h_dma), "unmap of {p:#x}");
            }
            sys::NV_OK
        }
        fn free_object(&mut self, handle: u32) -> Result<(), u32> {
            let Some((lo, hi, _)) = self.objects.remove(&handle) else {
                assert!((0x77..0x7a).contains(&handle), "{handle:#x} is no live object, nor a VA space");
                return Ok(());
            };
            let mut pages = self.pages.borrow_mut();
            if pages.range(lo..hi).next().is_some() {
                self.unbound(lo, hi);
            }
            pages.retain(|_, m| m.0 != handle);
            Ok(())
        }
        fn invalidate_vas(&self, _vas: u32) -> u32 {
            sys::NV_OK
        }
        fn gather(&mut self, pages: &[(u32, u64)], cached: bool) -> Result<u32, String> {
            let g = self.handle();
            if cached {
                self.invalidate_l2();
                self.hot.insert(g);
            }
            self.gathers.insert(g, pages.iter().map(|(_, off)| *off).collect());
            Ok(g)
        }
        fn pte_info(&self, _vas: u32, _va: u64) -> Result<[PteBlock; 5], u32> {
            Err(compslice::NV_ERR_TEST_ONLY_CODE_NOT_ENABLED)
        }
        fn before_own_cacheable_map(&self) -> u32 {
            unreachable!("the host RM maps")
        }
        fn free_gather(&mut self, handle: u32) -> u32 {
            assert!(self.pages.borrow().values().all(|m| m.1 != handle), "gather freed while mapped");
            assert!(self.gathers.remove(&handle).is_some());
            sys::NV_OK
        }
    }

    /// Sparse VA, cacheable leaves, gathers and a ZCULL lease under random guest changes:
    /// after every sync the host maps each page as the guest has it (page and cache
    /// attribute), holds no sparse VA under a page the guest left invalid, and never lost a
    /// mapping under a bound buffer ([`PageHost`]); also when the RM refuses to split a map.
    #[test]
    fn random_changes_keep_sparse_cacheable_and_zcull_consistent() {
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum G {
            Sparse,
            Leaf(u64, bool),
        }
        let (mut binds, mut taken) = (0, 0);
        for seed in 1..=6u64 {
            let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut rnd = |n: u64| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 20) % n
            };
            let host = Mutex::new(PageHost { refuse_splits: seed % 3 == 0, ..Default::default() });
            let mut s = gsv();
            (s.bulk_on, s.defer_tlb) = (seed % 2 == 0, seed % 5 == 0);
            let mut guest: BTreeMap<u64, G> = BTreeMap::new();
            let mut sent: Vec<(u64, u64)> = Vec::new();
            for step in 0..60 {
                let before = guest.clone();
                for _ in 0..=rnd(3) {
                    // Half of the changes near the ZCULL buffer in the first of 3 regions.
                    let page = if rnd(2) == 0 { rnd(0x150) } else { rnd(3 * 512) };
                    let n = [1, 16, 64, 0x200][rnd(4) as usize].min(3 * 512 - page);
                    let (what, base, hot) = (rnd(6), rnd(1 << 16) << 12, rnd(2) == 0);
                    for i in 0..n {
                        let va = (page + i) * 0x1000;
                        match what {
                            0 => drop(guest.remove(&va)),
                            1 => drop(guest.insert(va, G::Sparse)),
                            // Only the volatile bit of what is mapped.
                            2 => if let Some(G::Leaf(_, c)) = guest.get_mut(&va) { *c = hot },
                            3 => drop(guest.insert(va, G::Leaf(base + (n - i) * 0x1000, hot && i % 7 != 0))),
                            _ => drop(guest.insert(va, G::Leaf(base + i * 0x1000, hot))),
                        }
                    }
                }
                let leaf = |g: Option<&G>| g.filter(|g| **g != G::Sparse).copied();
                let units: BTreeSet<u64> = (0..3 * 512u64)
                    .map(|p| p << 12)
                    .filter(|va| leaf(before.get(va)) != leaf(guest.get(va)))
                    .map(|va| va & !(REGION - 1))
                    .collect();
                let sparse = crate::ptcache::merge_ranges(
                    guest.iter().filter(|(_, g)| **g == G::Sparse).map(|(va, _)| (*va, va + 0x1000)).collect(),
                );
                let leaves: Vec<(u64, u64)> = guest
                    .iter()
                    .filter(|(va, _)| units.contains(&(**va & !(REGION - 1))))
                    .filter_map(|(va, g)| if let G::Leaf(off, _) = g { Some((*va, SYS + off)) } else { None })
                    .collect();
                let mut plan = splan_of(&leaves, &units.into_iter().collect::<Vec<_>>());
                for m in plan.units.iter_mut().flat_map(|(_, w)| w.iter_mut()) {
                    m.leaf.cached = matches!(guest[&m.va], G::Leaf(_, true));
                    m.cached = m.leaf.cached;
                }
                plan.sparse = (sparse != sent).then(|| sparse.clone());
                sent = sparse;
                s.apply(&host, &plan, &[]);
                if rnd(4) == 0 {
                    s.zcull_request(&host, ZOp::Drop { tsg: Z_TSG, why: "at the guest's unbind" });
                    s.zcull_request(&host, ZOp::Want(zreq(Z_VA)));
                }
                if s.sparse_todo {
                    s.apply(&host, &Plan::default(), &[]);
                }
                let h = host.lock().unwrap();
                let pages = h.pages.borrow();
                let held = |va: u64| h.objects.values().any(|(lo, hi, sparse)| *sparse && va >= *lo && va < *hi);
                for va in (0..3 * 512u64).map(|p| p << 12) {
                    let at = format!("seed {seed} step {step} va {va:#x}");
                    let maps = pages.get(&va).map(|m| G::Leaf(m.2, m.3));
                    match guest.get(&va) {
                        Some(G::Sparse) => assert!(maps.is_none() && held(va), "{at}: sparse, {maps:?}"),
                        Some(g) => assert_eq!(maps, Some(*g), "{at}"),
                        None => assert!(maps.is_none() && !held(va), "{at}: invalid, {maps:?}"),
                    }
                }
                let covered = s.covered(Z_VA, Z_VA + Z_SIZE).is_ok();
                match s.zcull.get(Z_TSG).map(|l| l.state) {
                    Some(ZState::Bound) => assert!(covered && h.bound.get().is_some()),
                    state => {
                        assert!(h.bound.get().is_none(), "seed {seed} step {step}: {state:?}");
                        assert!(state != Some(ZState::Waiting) || !covered, "seed {seed} step {step}: waits for nothing");
                    }
                }
            }
            binds += s.zcull.stats.bound.load(Ordering::Relaxed);
            taken += s.zcull.stats.taken_back_unmap.load(Ordering::Relaxed);
            while !s.teardown_step(&host) {}
            let h = host.lock().unwrap();
            assert!(h.objects.is_empty() && h.gathers.is_empty() && h.pages.borrow().is_empty() && h.bound.get().is_none());
        }
        assert!(binds > 0 && taken > 0, "{binds} binds, {taken} taken back before an unmap");
    }

    /// A host whose GPU walks page tables of ours; the RM must see no map, no object and no
    /// unmap of the shadow's.
    #[derive(Default)]
    struct TableHost {
        card: owntables::tests::Card,
        freed: Vec<u32>,
        returned: usize,
        /// L2 evicts before cacheable maps, and what they return.
        evicts: std::cell::Cell<u32>,
        evict_status: u32,
    }

    impl crate::zcull::Host for TableHost {
        fn zcull_bind(&self, _channel: u32, _va: u64, _mode: u32) -> u32 {
            sys::NV_OK
        }
        fn zcull_mode(&self, _channel: u32) -> (u32, u32) {
            (sys::NV_OK, MODE_NO_CTXSW)
        }
    }

    /// Where the card finds guest RAM (descriptor 7) and the reservation (any other handle).
    const RAM_PA: u64 = 0x7FE0_0000_0000;
    const SLICE_PA: u64 = 0x1_0000_0000;

    impl owntables::Host for TableHost {
        fn table_chunk(&mut self, len: u64) -> Result<owntables::Chunk, u32> {
            self.card.table_chunk(len)
        }
        fn return_chunks(&mut self, chunks: Vec<owntables::Chunk>) {
            assert_eq!(self.freed, [0x77], "the VA space goes before its tables");
            self.returned += chunks.len();
        }
        fn invalidate_root(&self, root: u64) -> Result<(), String> {
            self.card.invalidate_root(root)
        }
        fn backing(&self, h_mem: u32, off: u64, _len: u64, snoop: bool) -> Option<owntables::Backing> {
            use owntables::{Aperture, Backing};
            assert_eq!(snoop, h_mem == 7);
            Some(match snoop {
                true => Backing { aperture: Aperture::SysCoherent, pa: RAM_PA + off },
                false => Backing { aperture: Aperture::Video, pa: SLICE_PA + off },
            })
        }
    }

    impl ShadowHost for TableHost {
        fn alloc_virtual_fixed(&mut self, _: u32, _: u64, _: u64, _: Option<u64>, _: bool) -> Result<u32, u32> {
            unreachable!()
        }
        fn alloc_sparse_fixed(&mut self, _: u32, _: u64, _: u64) -> Result<u32, u32> {
            unreachable!()
        }
        fn map_dma_fixed(&self, _: u32, _: u32, _: u64, _: u64, _: u64, _: u32, _: bool, _: Option<u8>, _: bool, _: bool) -> u32 {
            unreachable!()
        }
        fn unmap_dma(&self, _: u32, _: u32, _: u64, _: u64, _: bool) -> u32 {
            unreachable!()
        }
        fn free_object(&mut self, handle: u32) -> Result<(), u32> {
            self.freed.push(handle);
            Ok(())
        }
        fn invalidate_vas(&self, _: u32) -> u32 {
            unreachable!()
        }
        fn gather(&mut self, _: &[(u32, u64)], _: bool) -> Result<u32, String> {
            unreachable!()
        }
        fn free_gather(&mut self, _: u32) -> u32 {
            unreachable!()
        }
        fn before_own_cacheable_map(&self) -> u32 {
            self.evicts.set(self.evicts.get() + 1);
            self.evict_status
        }
        fn pte_info(&self, _: u32, _: u64) -> Result<[PteBlock; 5], u32> {
            unreachable!()
        }
    }

    fn own_shadow(h: &mut TableHost) -> (ShadowVas, u64) {
        let t = owntables::tests::tables(&mut h.card);
        let root = t.root();
        (ShadowVas::with_own_tables(0x77, MapBudget::new(1 << 20), t), root)
    }

    /// The host RM evicts the L2 when it maps guest RAM cacheable. Our own tables do it too:
    /// once for a sync that has such a page, never for others, and a page is mapped uncached
    /// when the card refuses.
    #[test]
    fn own_page_tables_evict_the_l2_before_cacheable_maps() {
        const VA: u64 = 0x5FC0_0000;
        let plan = |pages: &[(u64, bool)]| {
            let want = pages.iter().map(|&(i, cached)| ToMap {
                va: VA + (i << 12),
                leaf: Leaf { target: Target::Sys(RAM_PA + (i << 16)), size: 0x1000, kind: 6, cached, prot: 0 },
                h_mem: 7,
                off: i << 16,
                snoop: true,
                map_kind: Some(6),
                cached,
            });
            let mut p = Plan::default();
            p.units.push((VA, want.collect()));
            p
        };
        for refuses in [false, true] {
            let mut h = TableHost { evict_status: if refuses { sys::NV_ERR_GENERIC as u32 } else { sys::NV_OK }, ..Default::default() };
            let (mut s, root) = own_shadow(&mut h);
            let host = Mutex::new(h);
            let evicts = || host.lock().unwrap().evicts.get();
            let volatile = |i: u64| match host.lock().unwrap().card.vram.walk(root, VA + (i << 12)) {
                owntables::tests::Hit::Page(pte, 0x1000) => pte & (1 << 3) != 0,
                _ => panic!("page {i} is not mapped"),
            };
            s.apply(&host, &plan(&[(0, false)]), &[]);
            assert_eq!(evicts(), 0);
            s.apply(&host, &plan(&[(0, false), (1, true), (3, true)]), &[]);
            assert_eq!(evicts(), if refuses { 2 } else { 1 });
            assert_eq!([0, 1, 3].map(volatile), [true, refuses, refuses]);
            s.apply(&host, &plan(&[(0, false), (1, true), (3, true), (5, true)]), &[]);
            assert_eq!(evicts(), if refuses { 3 } else { 2 });
        }
    }

    /// Random guest changes on page tables of ours: after every sync the GPU's walk finds each
    /// page as the guest has it, whatever its size, and one invalidate paid for all of it.
    #[test]
    fn own_page_tables_follow_random_guest_changes() {
        use owntables::tests::Hit;
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum G {
            None,
            Sparse,
            /// Physical address (host), page size, volatile.
            Page(u64, u64, bool),
        }
        const UNITS: u64 = 5;
        for seed in 1..=8u64 {
            // The units lie on both sides of a 512 MiB boundary, for some seeds under the RM's PD1.
            let base = if seed % 4 < 2 { 0x5FC0_0000u64 } else { 0xC2_1FC0_0000 };
            let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut rnd = |n: u64| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 20) % n
            };
            let mut h = TableHost::default();
            let (mut s, root) = own_shadow(&mut h);
            s.blocks_on = seed % 2 == 0;
            let host = Mutex::new(h);
            // Per 4 KiB page; a unit is all 2 MiB pages, or 64 KiB groups of one page size.
            let mut guest = vec![G::None; (UNITS * 512) as usize];
            let mut sent: Vec<(u64, u64)> = Vec::new();
            for step in 0..80 {
                let before = guest.clone();
                for _ in 0..=rnd(3) {
                    let (what, u) = (rnd(6), rnd(UNITS));
                    if what == 0 {
                        // Whole units in 2 MiB pages, or emptied.
                        for v in u..(u + 1 + rnd(3)).min(UNITS) {
                            let pa = SLICE_PA + ((rnd(8) + v) << 21);
                            for i in 0..512 {
                                guest[(v * 512 + i) as usize] =
                                    if step % 3 == 0 { G::None } else { G::Page(pa + (i << 12), REGION, false) };
                            }
                        }
                        continue;
                    }
                    let huge = matches!(guest[(u * 512) as usize], G::Page(_, REGION, _));
                    if huge {
                        guest[(u * 512) as usize..((u + 1) * 512) as usize].fill(G::None);
                    }
                    let g = rnd(32);
                    for g in g..(g + 1 + rnd(4)).min(32) {
                        let at = (u * 512 + g * 16) as usize;
                        let pa = rnd(1 << 10) << 16;
                        match what {
                            1 => guest[at..at + 16].fill(G::Sparse),
                            2 => guest[at..at + 16].fill(G::None),
                            3 => (0..16).for_each(|i| guest[at + i] = G::Page(SLICE_PA + pa + ((i as u64) << 12), 0x1_0000, false)),
                            _ => {
                                // Scattered guest RAM, some of it cacheable.
                                if matches!(guest[at], G::Page(_, 0x1_0000, _)) {
                                    guest[at..at + 16].fill(G::None);
                                }
                                for i in 0..16 {
                                    if rnd(3) > 0 {
                                        guest[at + i] = G::Page(RAM_PA + (rnd(1 << 16) << 12), 0x1000, rnd(2) == 0);
                                    }
                                }
                            }
                        }
                    }
                }
                let va = |i: usize| base + ((i as u64) << 12);
                let leaf = |g: G| if g == G::Sparse { G::None } else { g };
                let units: BTreeSet<u64> = (0..guest.len())
                    .filter(|i| leaf(before[*i]) != leaf(guest[*i]))
                    .map(|i| va(i) & !(REGION - 1))
                    .collect();
                let mut plan = Plan::default();
                for u in units {
                    let first = ((u - base) >> 12) as usize;
                    let mut want = Vec::new();
                    #[allow(clippy::needless_range_loop)]
                    for i in first..first + 512 {
                        let G::Page(pa, size, volatile) = guest[i] else { continue };
                        if va(i) % size != 0 {
                            continue;
                        }
                        let ram = pa >= RAM_PA;
                        let cached = ram && !volatile;
                        want.push(ToMap {
                            va: va(i),
                            leaf: Leaf { target: if ram { Target::Sys(pa) } else { Target::Fb(pa) }, size, kind: 6, cached, prot: 0 },
                            h_mem: if ram { 7 } else { 9 },
                            off: pa - if ram { RAM_PA } else { SLICE_PA },
                            snoop: ram,
                            map_kind: Some(6),
                            cached,
                        });
                    }
                    plan.units.push((u, want));
                }
                let sparse = crate::ptcache::merge_ranges(
                    (0..guest.len()).filter(|i| guest[*i] == G::Sparse).map(|i| (va(i), va(i) + 0x1000)).collect(),
                );
                plan.sparse = (sparse != sent).then(|| sparse.clone());
                sent = sparse;
                let paid = host.lock().unwrap().card.invalidates.get();
                let (_, notes) = s.apply(&host, &plan, &[]);
                assert!(host.lock().unwrap().card.invalidates.get() <= paid + 1);
                if s.sparse_todo {
                    s.apply(&host, &Plan::default(), &[]);
                }
                let h = host.lock().unwrap();
                for (i, g) in guest.iter().enumerate() {
                    let got = match h.card.vram.walk(root, va(i)) {
                        Hit::Fault => G::None,
                        Hit::Sparse => G::Sparse,
                        Hit::Page(e, size) => {
                            let ram = e >> 1 & 3 == 2;
                            let mask = if ram { (1 << 46) - 1 } else { (1 << 25) - 1 };
                            G::Page(((e >> 8 & mask) << 12) + (va(i) & (size - 1)), size, ram && e & 8 != 0)
                        }
                        Hit::Rm => unreachable!(),
                    };
                    assert_eq!(got, *g, "seed {seed} step {step} va {:#x}, mirrored as {:x?}\n{notes:#?}", va(i), s.lookup(va(i)));
                }
            }
            assert!(s.summary().contains("own tables: "));
            while !s.teardown_step(&host) {}
            let h = host.lock().unwrap();
            assert_eq!((h.freed.as_slice(), h.returned), ([0x77].as_slice(), h.card.chunks));
            assert!(s.summary().contains(" 0 valid PTE(s) replaced"), "{}", s.summary());
        }
    }

    /// A failed invalidate on page tables of ours is tried again, and given up in time.
    #[test]
    fn own_page_tables_try_a_failed_invalidate_again() {
        let mut h = TableHost::default();
        let (mut s, _) = own_shadow(&mut h);
        h.card.broken = true;
        let host = Mutex::new(h);
        s.apply(&host, &plan_of(&filled(0x40_0000_0000, 1, BASE, REGION), &[]), &[]);
        assert!(s.tlb_owed);
        let failed = s.stats.invalidate_failed;
        s.settle_again(&host, Duration::from_millis(5));
        assert!(s.tlb_owed && s.stats.invalidate_failed > failed);
        host.lock().unwrap().card.broken = false;
        s.settle_again(&host, Duration::from_secs(60));
        assert!(!s.tlb_owed);
        let done = host.lock().unwrap().card.invalidates.get();
        s.settle_again(&host, Duration::from_secs(60));
        assert_eq!(host.lock().unwrap().card.invalidates.get(), done, "nothing is owed");
    }

    #[test]
    fn the_layout_on_own_page_tables_keeps_the_rm_apart() {
        let l = Layout::own_tables();
        assert!(l.has_host_area() && Layout::video().has_host_area());
        assert!(!Layout::default().has_host_area() && !Layout::fenced().has_host_area());
        assert!(l.unmirrorable(0xC0_0000_0000, 0xC0_0000_1000).is_some());
        assert!(l.unmirrorable(0xC1_FFFF_F000, 0xC2_0000_0000).is_some());
        // The guest's server-RM range and 32-bit VAs are the guest's again.
        for va in [0x1000, GUEST_RM_VA_BASE, SERVER_RM_VA_START, 0xDF_FDFE_0000, 0x100_0000_0000, 0x7F00_0000_0000] {
            assert_eq!(l.unmirrorable(va, va + 0x1000), None, "{va:#x}");
        }
        assert!(l.in_host_area(owntables::RM_VA) && l.fence.is_none());
        assert!(l.sparse_blocked(&[]).contains(&owntables::RM_RANGE));
    }

    /// `n` units from `u` on, each filled with video memory from `pa` on in pages of `size`.
    fn filled(u: u64, n: u64, pa: u64, size: u64) -> Vec<(u64, u64, u64, u8)> {
        (0..n * REGION / size).map(|i| (u + i * size, pa + i * size, size, 6)).collect()
    }

    /// A 64 MiB allocation is one virtual object and one map, its free one call; with the
    /// switch off 32 objects, 32 maps and 32 unmaps, as before.
    #[test]
    fn consecutive_regions_share_one_object_and_one_map() {
        let (u, n) = (0x40_0000_0000u64, 32u64);
        let units: Vec<u64> = (0..n).map(|i| u + i * REGION).collect();
        for size in [REGION, 0x1_0000, 0x1000] {
            for on in [true, false] {
                let host = Mutex::new(FakeHost::default());
                let mut s = sv(false, true);
                s.blocks_on = on;
                s.apply(&host, &plan_of(&filled(u, n, BASE, size), &[]), &[]);
                let want = if on { 1 } else { n };
                assert_eq!((s.calls.count(Call::ObjectAlloc), s.calls.count(Call::Map)), (want, want), "{size:#x} {on}");
                assert!(s.covered(u, u + n * REGION).is_ok());
                // The same plan again changes nothing.
                assert!(!s.apply(&host, &plan_of(&filled(u, n, BASE, size), &[]), &[]).0);
                s.apply(&host, &plan_of(&[], &units), &[]);
                let (unmaps, frees) = (s.calls.count(Call::Unmap), s.calls.count(Call::ObjectFree));
                assert_eq!((unmaps, frees), if on { (0, 1) } else { (n, 0) }, "{size:#x} {on}");
                assert_eq!((s.mapped_leaves(), s.live_maps(), s.run_objs.len()), (0, 0, 0));
                assert_eq!(s.stats.blocks_emptied, u64::from(on));
            }
        }
    }

    /// Backing in pieces: one object, a map per piece. Units of other page sizes, with a gap,
    /// with guest RAM in them or under set B are no part of a block, a single one is none.
    #[test]
    fn a_block_needs_whole_units_of_one_kind_beside_each_other() {
        let u = 0x40_0000_0000u64;
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, true);
        let mut l = filled(u, 3, BASE, REGION);
        l.extend(filled(u + 3 * REGION, 5, BASE + (64 << 20), REGION));
        s.apply(&host, &plan_of(&l, &[]), &[]);
        assert_eq!((s.calls.count(Call::ObjectAlloc), s.calls.count(Call::Map)), (1, 2));
        assert_eq!((s.stats.blocks, s.stats.block_units), (1, 8));

        let blocks = |l: &[(u64, u64, u64, u8)], exclude: &[(u64, u64)], sys: Option<usize>| {
            let mut s = sv(false, true);
            let mut p = plan_of(l, &[]);
            p.exclude = exclude.to_vec();
            if let Some(i) = sys {
                p.units[i].1[0].leaf.target = Target::Sys(0x20_0000);
                p.units[i].1[0].snoop = true;
            }
            s.apply(&Mutex::new(FakeHost::default()), &p, &[]);
            assert_eq!(s.mapped_leaves(), l.len());
            (s.stats.blocks, s.stats.block_units)
        };
        assert_eq!(blocks(&filled(u, 1, BASE, REGION), &[], None), (0, 0));
        let mut mixed = filled(u, 2, BASE, REGION);
        mixed.extend(filled(u + 2 * REGION, 2, BASE + 2 * REGION, 0x1_0000));
        assert_eq!(blocks(&mixed, &[], None), (2, 4));
        let mut gap = filled(u, 4, BASE, 0x1_0000);
        gap.remove(40);
        assert_eq!(blocks(&gap, &[], None), (1, 2));
        assert_eq!(blocks(&filled(u, 5, BASE, REGION), &[], Some(2)), (2, 4));
        // Set B beside the leaves of a unit: they are the plan's, the unit gets no object.
        let mut b = filled(u, 4, BASE, 0x1_0000);
        b.remove(0);
        assert_eq!(blocks(&b, &[(u, u + 0x1000)], None), (1, 3));
        let long = BLOCK_UNITS_MAX as u64;
        assert_eq!(blocks(&filled(u, 2 * long + 1, BASE, REGION), &[], None), (2, 2 * long));
    }

    /// Part of a block goes: one unmap, and the rest is never unmapped. New leaves in the hole
    /// go into the block's object, in pages of any size the host takes there.
    #[test]
    fn a_hole_in_a_block_is_filled_without_touching_the_rest() {
        let u = 0x40_0000_0000u64;
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, true);
        s.apply(&host, &plan_of(&filled(u, 8, BASE, REGION), &[]), &[]);
        s.apply(&host, &plan_of(&[], &[u + 2 * REGION, u + 3 * REGION, u + 4 * REGION]), &[]);
        assert_eq!(host.lock().unwrap().calls(Call::Unmap), vec![Seen { call: Call::Unmap, va: u + 2 * REGION, len: 3 * REGION, defer: false }]);
        assert_eq!(s.live_maps(), 2);
        s.apply(&host, &plan_of(&filled(u + 3 * REGION, 1, BASE + (64 << 20), 0x1_0000), &[]), &[]);
        s.apply(&host, &plan_of(&filled(u + 4 * REGION, 1, BASE + (80 << 20), REGION), &[]), &[]);
        assert_eq!((s.calls.count(Call::ObjectAlloc), s.calls.count(Call::Unmap), s.calls.count(Call::ObjectFree)), (1, 1, 0));
        assert_eq!(s.run_objs[&u].runs, 4);
        assert_eq!(s.covered(u + 2 * REGION, u + 3 * REGION), Err(u + 2 * REGION));
        assert!(s.covered(u + 3 * REGION, u + 8 * REGION).is_ok());
        while !s.teardown_step(&host) {}
        let h = host.lock().unwrap();
        assert!(h.objects.is_empty() && h.live.borrow().is_empty());
    }

    /// A leaf the block's object does not take, and a set-B range that reaches into a block,
    /// take the block apart: its other leaves are mapped again in the same sync.
    #[test]
    fn a_block_in_the_way_is_taken_apart() {
        let u = 0x40_0000_0000u64;
        let hole = u + 2 * REGION;
        for set_b in [false, true] {
            let host = Mutex::new(PageHost { one_size: true, ..Default::default() });
            let mut s = sv(false, true);
            s.apply(&host, &plan_of(&filled(u, 5, BASE, REGION), &[]), &[]);
            let mut p = plan_of(&filled(hole, 1, BASE + (64 << 20), 0x1000), &[]);
            if set_b {
                p.units[0].1.remove(7);
                p.exclude = vec![(hole + 0x7000, hole + 0x8000)];
            }
            s.apply(&host, &p, &[]);
            assert_eq!((s.stats.blocks_broken, s.run_objs.len()), (1, 0));
            assert_eq!(s.mapped_leaves(), 4 + 512 - usize::from(set_b));
            let h = host.lock().unwrap();
            assert_eq!(h.pages.borrow().len(), 5 * 512 - usize::from(set_b));
            if set_b {
                assert!(h.objects.values().all(|(lo, hi, _)| *hi <= hole + 0x7000 || *lo >= hole + 0x8000));
            }
        }
    }

    /// Filled, emptied and replaced units, holes in small pages, sparse VA and set-B ranges at
    /// random: after every sync the host maps each page as the guest has it, whether it takes
    /// any page size in a block or only one, and whether it splits a map or not.
    #[test]
    fn random_changes_keep_blocks_consistent() {
        const N: u64 = 12;
        let (mut blocks, mut broken, mut emptied) = (0, 0, 0);
        for seed in 1..=16u64 {
            let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut rnd = |n: u64| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 20) % n
            };
            let one_size = seed % 2 == 0;
            let host = Mutex::new(PageHost { refuse_splits: seed % 3 == 0, one_size, ..Default::default() });
            let mut s = sv(seed % 5 == 0, seed % 4 != 0);
            s.bulk_on = seed % 3 != 1;
            // Leaves by VA: (offset, size). Sparse units. Set-B ranges.
            let mut guest: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
            let (mut sparse, mut sent): (BTreeSet<u64>, Vec<(u64, u64)>) = Default::default();
            let mut set_b: Vec<(u64, u64)> = Vec::new();
            for step in 0..80 {
                let before = guest.clone();
                let mut units: BTreeSet<u64> = BTreeSet::new();
                for _ in 0..=rnd(2) {
                    let first = rnd(N);
                    let n = (1 + rnd(8)).min(N - first);
                    let pa = rnd(1 << 10) * REGION;
                    let size = [REGION, REGION, 0x1_0000, 0x1000][rnd(4) as usize];
                    let what = rnd(8);
                    for i in 0..n {
                        let u = (first + i) * REGION;
                        guest.retain(|va, _| va & !(REGION - 1) != u);
                        sparse.remove(&u);
                        match what {
                            0..=1 => {}
                            2 if !one_size => drop(sparse.insert(u)),
                            _ => {
                                // Half of the time the backing breaks in the middle.
                                let at = pa + i * REGION + if what > 5 && i > n / 2 { 64 << 20 } else { 0 };
                                for k in (0..REGION / size).filter(|k| what != 4 || k % 9 != 5) {
                                    guest.insert(u + k * size, (at + k * size, size));
                                }
                            }
                        }
                    }
                }
                if rnd(6) == 0 {
                    // The leaves under the old and the new range change hands.
                    units.extend(set_b.iter().map(|(a, _)| a & !(REGION - 1)));
                    let a = rnd(N * 32) * 0x1_0000;
                    set_b = if rnd(2) == 0 { vec![(a, a + 0x1_0000)] } else { Vec::new() };
                    units.extend(set_b.iter().map(|(a, _)| a & !(REGION - 1)));
                }
                let free = |va: u64, size: u64| !set_b.iter().any(|(a, b)| va < *b && va + size > *a);
                units.extend((0..N).map(|i| i * REGION).filter(|u| {
                    let of = |g: &BTreeMap<u64, (u64, u64)>| g.range(*u..*u + REGION).map(|(v, l)| (*v, *l)).collect::<Vec<_>>();
                    of(&before) != of(&guest)
                }));
                let leaves: Vec<(u64, u64, u64, u8)> = guest
                    .iter()
                    .filter(|(va, (_, size))| units.contains(&(**va & !(REGION - 1))) && free(**va, *size))
                    .map(|(va, (off, size))| (*va, BASE + off, *size, 6))
                    .collect();
                let mut plan = plan_of(&leaves, &units.into_iter().collect::<Vec<_>>());
                plan.exclude = set_b.clone();
                let now = subtract(
                    &crate::ptcache::merge_ranges(sparse.iter().map(|u| (*u, u + REGION)).collect()),
                    &set_b,
                );
                plan.sparse = (now != sent).then(|| now.clone());
                sent = now;
                s.apply(&host, &plan, &[]);
                if s.sparse_todo {
                    s.apply(&host, &Plan { exclude: set_b.clone(), ..Default::default() }, &[]);
                }
                let h = host.lock().unwrap();
                let pages = h.pages.borrow();
                let mut want: BTreeMap<u64, u64> = BTreeMap::new();
                for (va, (off, size)) in guest.iter().filter(|(va, (_, size))| free(**va, *size)) {
                    want.extend((0..*size).step_by(0x1000).map(|k| (va + k, off + k)));
                }
                let have: BTreeMap<u64, u64> = pages.iter().map(|(va, m)| (*va, m.2)).collect();
                if let Some(va) = (0..N * 512).map(|p| p << 12).find(|va| want.get(va) != have.get(va)) {
                    panic!("seed {seed} step {step} va {va:#x}: guest {:x?}, host {:x?}", want.get(&va), have.get(&va));
                }
                assert_eq!(s.budget.live(), s.live_maps(), "seed {seed} step {step}");
            }
            blocks += s.stats.blocks;
            broken += s.stats.blocks_broken;
            emptied += s.stats.blocks_emptied;
            while !s.teardown_step(&host) {}
            let h = host.lock().unwrap();
            assert!(h.objects.is_empty() && h.pages.borrow().is_empty());
        }
        assert!(blocks > 100 && broken > 10 && emptied > 10, "{blocks} blocks, {broken} taken apart, {emptied} emptied");
    }

    /// Three VA spaces over the same 1024 guest pages, all cacheable, in 4 KiB leaves and
    /// 64 KiB ones: no page is ever cacheable under two addresses or under one with an old
    /// line ([`PageHost`]), each VA holds the guest's page, a 4 KiB leaf is always cacheable,
    /// and in the end nothing has a home.
    #[test]
    fn random_changes_in_several_va_spaces_keep_one_address_per_page() {
        let (mut gathers, mut shared) = (0, 0);
        for seed in 1..=8u64 {
            let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut rnd = |n: u64| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 20) % n
            };
            let host = Mutex::new(PageHost { refuse_splits: seed % 3 == 0, ..Default::default() });
            let budget = MapBudget::new(1 << 20);
            // The host here has one VA range for all of them: each has its own two regions.
            let mut spaces: Vec<ShadowVas> = (0..3u32).map(|i| ShadowVas::with_vas(0x77 + i, budget.clone())).collect();
            spaces.iter_mut().for_each(|s| s.bulk_on = seed % 2 == 0);
            // VA of a leaf -> its page and size.
            let mut guest: Vec<BTreeMap<u64, (u64, u64)>> = vec![BTreeMap::new(); 3];
            for step in 0..80 {
                let i = rnd(3) as usize;
                let lo = i as u64 * 2 * REGION;
                for _ in 0..=rnd(2) {
                    let n = [1, 16, 64, 256][rnd(4) as usize];
                    let first = rnd(2 * 512 - n) & !15;
                    let (what, base) = (rnd(5), rnd(1024 - n) & !15);
                    let vas = lo + first * 0x1000..lo + (first + n) * 0x1000;
                    // A leaf that begins before the change and reaches into it goes too.
                    let gone: Vec<u64> = guest[i].range(vas.start & !0xffff..vas.end).map(|(v, _)| *v).collect();
                    gone.iter().for_each(|v| _ = guest[i].remove(v));
                    for k in 0..n {
                        let va = vas.start + k * 0x1000;
                        match what {
                            0 => {}
                            1 if n >= 16 => if k % 16 == 0 { guest[i].insert(va, ((base + k) << 12, 0x1_0000)); },
                            // Scattered, now and then the same page twice; else ascending.
                            2 | 3 => drop(guest[i].insert(va, ((base + (n - 1 - k) / if k % 9 == 8 { 2 } else { 1 }) << 12, 0x1000))),
                            _ => drop(guest[i].insert(va, ((base + k) << 12, 0x1000))),
                        }
                    }
                }
                let all: Vec<(u64, u64)> = guest[i].iter().map(|(va, (off, _))| (*va, SYS + off)).collect();
                let mut plan = hot_plan(&all, &[lo, lo + REGION]);
                for m in plan.units.iter_mut().flat_map(|(_, w)| w.iter_mut()) {
                    m.leaf.size = guest[i][&m.va].1;
                }
                spaces[i].apply(&host, &plan, &[]);
                let h = host.lock().unwrap();
                let pages = h.pages.borrow();
                let want: BTreeMap<u64, (u64, u64)> = guest
                    .iter()
                    .flatten()
                    .flat_map(|(va, (off, size))| (0..size / 0x1000).map(move |k| (va + k * 0x1000, (off + k * 0x1000, *size))))
                    .collect();
                assert_eq!(pages.keys().collect::<Vec<_>>(), want.keys().collect::<Vec<_>>(), "seed {seed} step {step}");
                for (va, m) in pages.iter() {
                    assert_eq!(m.2, want[va].0, "seed {seed} step {step} va {va:#x}");
                    assert!(m.3 || want[va].1 > 0x1000, "seed {seed} step {step} va {va:#x}: uncached");
                    shared += u64::from(m.1 != 7 && spaces.iter().filter(|s| s.runs.values().any(|r| r.h_mem == m.1)).count() > 1);
                }
            }
            gathers += spaces.iter().map(|s| s.stats.gathers).sum::<u64>();
            for mut s in spaces {
                while !s.teardown_step(&host) {}
            }
            let h = host.lock().unwrap();
            assert!(h.gathers.is_empty() && h.pages.borrow().is_empty(), "seed {seed}");
            assert!(budget.homes_line().starts_with("cacheable guest pages: 0 mapped now") && budget.live() == 0);
        }
        assert!(gathers > 50 && shared > 0, "{gathers} gathers, {shared} pages in one shared between spaces");
    }

    /// A root that looks wrong mirrors no sparse range, as it maps no leaf; and a layout
    /// that cannot mirror a VA leaves it out of the sparse ranges too.
    #[test]
    fn sparse_ranges_follow_the_root_verdict_and_the_layout() {
        let mut fb = FakeFb::new(END + (64 << 20));
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let (root, pd2) = (BASE, BASE + 0x1000);
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, 0x8); // 256 GiB sparse from VA 0
        let mem = GuestMemory::new();
        let mut front = ShadowFront::new(root);
        front.layout = Layout::video();
        let l = front.layout;
        let plan = front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        assert_eq!(
            plan.sparse,
            Some(vec![(l.host_area.1, l.host_server.0), (l.host_server.1, 1 << 38)]),
            "not below the base, in the host area or in the host's server-RM range"
        );
        assert!(plan.notes.iter().any(|n| n.contains("lie in set B or outside the layout and are not mirrored")), "{:?}", plan.notes);
        // Malformed entries past the limit: the root is taken for a wrong one.
        for i in 1..=WRONG_ROOT_MALFORMED as u64 {
            fb.write_u64(pd2 + 8 * i, vid(BASE + 0x9000) | 1);
        }
        let plan = front.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        assert_eq!(plan.sparse, Some(Vec::new()));
        let mut plain = ShadowFront::new(root);
        let plan = plain.plan(&fb, &mem, BASE, END, 1, &[], &[]).unwrap();
        assert!(plan.sparse.is_none(), "nothing to tell a fresh shadow");
    }

    /// A region object the shadow keeps without a leaf (the free list) does not stay in the
    /// way of a sparse range, and a region the guest empties while a sparse range arrives
    /// in it is not kept: the fake host refuses two objects over the same VA.
    #[test]
    fn a_pooled_or_emptied_region_object_gives_way_to_a_sparse_object() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, true);
        let leaf = [(0x1000, BASE + 0x1000, 0x1000, 6)];
        s.apply(&host, &plan_of(&leaf, &[]), &[]);
        s.apply(&host, &plan_of(&[], &[0]), &[]);
        assert_eq!(s.pool.len(), 1, "the emptied region object is pooled");
        // A sparse directory entry's worth over regions 0 and 1.
        s.apply(&host, &sparse_plan(&[], &[], &[(0, 2 * REGION)]), &[]);
        assert!(s.pool.is_empty());
        assert_eq!(sparse_cover(&host.lock().unwrap()), vec![(0, 2 * REGION)]);
        // Region 2: a leaf, then in one plan the leaf gone and the region sparse.
        let leaf = [(2 * REGION + 0x1000, BASE + 0x1000, 0x1000, 6)];
        s.apply(&host, &plan_of(&leaf, &[]), &[]);
        s.apply(&host, &sparse_plan(&[], &[2 * REGION], &[(0, 3 * REGION)]), &[]);
        let h = host.lock().unwrap();
        assert!(s.pool.is_empty() && h.live.borrow().is_empty());
        assert_eq!(sparse_cover(&h), vec![(0, 3 * REGION)]);
        assert_eq!(h.objects.len(), 2);
    }

    /// A sparse range inside the fence takes its VA from the fence and gives it back: the
    /// placeholder is carved before the sparse object is made (the fake host refuses two
    /// objects over the same VA), a leaf beside it gets its own carve, and when the range
    /// and the leaf are gone the fence covers its whole span again.
    #[test]
    fn a_sparse_range_in_the_fence_is_carved_out_and_put_back() {
        const F0: u64 = 0x1_2000_0000;
        const F1: u64 = F0 + 4 * REGION;
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, true);
        s.fence_up(&mut *host.lock().unwrap(), F0, F1).unwrap();
        let sparse = [(F0 + REGION + 0x1_0000, F0 + 3 * REGION)];
        let leaf = [(F0 + REGION + 0x2000, BASE + 0x1000, 0x1000, 6)];
        s.apply(&host, &sparse_plan(&leaf, &[], &sparse), &[]);
        {
            let h = host.lock().unwrap();
            assert_eq!(sparse_cover(&h), sparse.to_vec());
            assert_eq!(h.live.borrow().len(), 1);
        }
        let around = [(F0, F0 + REGION + 0x2000), (F0 + REGION + 0x3000, F0 + REGION + 0x1_0000), (F0 + 3 * REGION, F1)];
        assert_eq!(fence_cover(&s), around.to_vec());
        // The page mapped over sparse VA and back does not touch the fence.
        let over = (F0 + 2 * REGION, BASE + 0x40_0000, 0x1_0000, 6);
        let less = [(sparse[0].0, F0 + 2 * REGION), (F0 + 2 * REGION + 0x1_0000, sparse[0].1)];
        s.apply(&host, &sparse_plan(&[leaf[0], over], &[], &less), &[]);
        s.apply(&host, &sparse_plan(&leaf, &[F0 + 2 * REGION], &sparse), &[]);
        assert_eq!(fence_cover(&s), around.to_vec());
        // Everything gone: the fence is whole again.
        s.apply(&host, &sparse_plan(&[], &[F0 + REGION], &[]), &[]);
        let h = host.lock().unwrap();
        assert!(h.sparse_live.is_empty() && h.live.borrow().is_empty());
        assert_eq!(fence_cover(&s), vec![(F0, F1)]);
    }

    /// A region that held sparse VA never gets a region object again: a sparse entry that
    /// comes and goes (a Windows process writes one 64 KiB PTE three times in half a second)
    /// replaces the region object once. The region's runs live in objects of their own
    /// size; a run object goes with its last piece, and one whose VA turns sparse is
    /// replaced around it.
    #[test]
    fn a_region_that_held_sparse_va_keeps_its_runs_in_run_objects() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, true);
        let run = |n: u64| -> Vec<(u64, u64, u64, u8)> {
            (0..n).map(|i| (0x1_0000 + i * 0x1000, BASE + 0x1_0000 + i * 0x1000, 0x1000, 6)).collect()
        };
        let sparse = [(0x19_0000, 0x1a_0000)];
        s.apply(&host, &plan_of(&run(4), &[]), &[]);
        // The sparse PTE arrives, goes and comes back while the region fills.
        s.apply(&host, &sparse_plan(&[], &[], &sparse), &[]);
        s.apply(&host, &sparse_plan(&[], &[], &[]), &[]);
        host.lock().unwrap().seen.borrow_mut().clear();
        s.apply(&host, &plan_of(&run(64), &[]), &[]);
        {
            // The 60 new leaves: one run object beside the first, no region object.
            let h = host.lock().unwrap();
            assert_eq!(h.kinds(), vec![Call::ObjectAlloc, Call::Map]);
            assert_eq!(h.calls(Call::ObjectAlloc)[0].len, 60 * 0x1000);
        }
        s.apply(&host, &sparse_plan(&[], &[], &sparse), &[]);
        assert_eq!((s.sparse_stats.converted, s.sparse_stats.converted_leaves), (1, 4), "replaced once");
        assert_eq!((s.mapped_leaves(), s.live_maps(), s.run_objs.len()), (64, 2, 2));
        // The guest unmaps the middle of the second run: a split, the object stays.
        let mut less = run(64);
        less.drain(20..30);
        host.lock().unwrap().seen.borrow_mut().clear();
        s.apply(&host, &plan_of(&less, &[]), &[]);
        assert_eq!(host.lock().unwrap().kinds(), vec![Call::Unmap]);
        assert_eq!((s.live_maps(), s.run_objs.len(), s.run_objs[&0x1_4000].runs), (3, 2, 2));
        // A page mapped back into the hole goes into the run object that holds the VA.
        less.push(run(64)[25]);
        host.lock().unwrap().seen.borrow_mut().clear();
        s.apply(&host, &plan_of(&less, &[]), &[]);
        assert_eq!(host.lock().unwrap().kinds(), vec![Call::Map]);
        assert_eq!(s.run_objs[&0x1_4000].runs, 3);
        // Five pages of the hole turn sparse, [0x24000, 0x29000). The run object holds that
        // VA, so it is replaced: its 50 leaves are mapped again as two runs of their own
        // around the hole, then the sparse object is made.
        less.retain(|l| l.0 != run(64)[25].0);
        let hole = [(0x2_4000, 0x2_9000), sparse[0]];
        host.lock().unwrap().seen.borrow_mut().clear();
        let (_, lines) = s.apply(&host, &sparse_plan(&less, &[], &hole), &[]);
        {
            let h = host.lock().unwrap();
            assert_eq!(sparse_cover(&h), hole.to_vec());
            assert_eq!(h.live.borrow().len(), 3, "the first run, and the two pieces around the hole");
        }
        assert_eq!((s.mapped_leaves(), s.live_maps()), (54, 3));
        let note = lines.iter().find(|l| l.starts_with("shadow: sparse:")).expect("the sparse note");
        assert!(note.contains("1 region or run object(s) replaced (50 leaves unmapped"), "{note}");
        // Everything unmapped: every run object goes with its last piece.
        s.apply(&host, &sparse_plan(&[], &[0], &[]), &[]);
        let h = host.lock().unwrap();
        assert!(s.run_objs.is_empty() && h.objects.is_empty() && h.live.borrow().is_empty());
        assert_eq!(s.budget.live(), 0);
        assert!(s.sparse_units.contains(&0));
    }
}
