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
//! With real compression per slice (`CARAXES_COMPRESSION=slice`, decision D16b,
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
//! **Mapping package (docs/caraxes/mapping.md, 2026-09-24).**
//! - *Incremental.* The walk is the cached walk of ptcache.rs: only the table pages the
//!   guest wrote are read again, and only the 2 MiB units whose leaves changed are
//!   diffed. `CARAXES_SHADOW_ALWAYS_RESYNC=1` walks and diffs everything at every
//!   request (the reference).
//! - *Coalesced.* New leaves that are contiguous in VA and in the backing (same region
//!   object, memory handle, page size and kind, adjacent offsets) are mapped with one
//!   `RM_MAP_MEMORY_DMA`. A later change of part of such a run unmaps only that part (the
//!   RM splits the mapping, `virtmemUnmapFrom_IMPL`), so the rest of the run, which a
//!   running kernel may use, never goes away.
//! - *Budget.* The device counts its live RM mappings over all its shadow VA spaces; a
//!   run past the budget (`--map-budget`, `CARAXES_MAP_BUDGET`) is refused with an error
//!   line and never mapped (the guest's access then faults on its own channel).
//! - *Incremental teardown.* A shadow VA space is freed by unmapping its runs in bounded
//!   batches with a pause between them, then freeing its objects the same way, so the
//!   host RM never holds its GPU lock over a teardown of thousands of mappings (parallel.md
//!   §2.4: half a million mappings in one free held it for minutes).
//!
//! **Fewer host RM calls (docs/caraxes/memory-model.md §7, 2026-09-25).**
//! - *Gather descriptors.* A VA-contiguous stretch of 4 KiB sysmem leaves whose guest pages
//!   are scattered (the guest driver's page pool hands them out one by one, mapping.md §2)
//!   is mapped from one gather descriptor (hostmem.rs `gather`): the stretch's pages, each
//!   the filter's answer, back to back in one OS descriptor, so one `RM_MAP_MEMORY_DMA`
//!   maps the whole stretch. The descriptor is freed when its last mapping is gone.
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
//! - *Counted.* Every RM call of the shadow is counted by kind with its time ([`RmCalls`]),
//!   per sync line and in the summary.
//!
//! **ZCULL save buffers (zcull.rs, docs/research/zcull-bind-2026-10-13.md, 2026-10-13).** A
//! host GR context may save its ZCULL tables into a guest buffer of this VA space at every
//! context switch. The leases ([`ShadowVas::zcull`]) bind a context only while every byte of
//! the buffer is a mirrored leaf ([`ShadowVas::covered`]), and every path that takes a host
//! mapping away (a leaf's unmap, the whole run of a refused split, a region freed whole, the
//! teardown) takes the binding back first ([`ShadowVas::zcull_before_unmap`]): a save into an
//! unmapped VA would be a GR MMU fault of that context on the host.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nvrm_abi::sys;

use crate::compslice::{self, KindUse, Policy, PteBlock};
use crate::fb::{FakeFb, Target};
use crate::guestmem::GuestMemory;
use crate::hostmem::HostMemory;

/// The granularity of the region virtual objects: one PD0 entry (2 MiB).
pub const REGION: u64 = 2 << 20;
/// Refusal lines emitted per sync (the counters are always complete).
const LOG_PER_SYNC: usize = 24;
/// Leaves the cached walk holds per root at most (about 40 bytes each).
const MAX_LEAVES: usize = 4 << 20;
/// Malformed table entries (ptcache.rs) from which a root counts as a wrong one and none of
/// its leaves is mapped. A driver's tree has none; P17's PD1 installed as the root had hundreds.
const WRONG_ROOT_MALFORMED: usize = 16;
/// Teardown: RM calls per batch, and the pause after each batch.
pub const TEARDOWN_BATCH: usize = 64;
pub const TEARDOWN_PAUSE: Duration = Duration::from_millis(2);

/// The default per-device budget of live RM mappings (`--map-budget`): sized so that a
/// teardown at the budget, in batches, stays in the seconds and never holds the host GPU
/// lock for more than one batch (docs/caraxes/mapping.md §2).
pub const DEFAULT_MAP_BUDGET: usize = 32768;

/// Empty region objects a shadow VAS keeps for reuse at most (each is a 2 MiB VA reservation
/// with no mapping and no backing, freed with the VAS).
pub const REGION_POOL_MAX: usize = 64;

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
/// `CARAXES_SHADOW_FENCE=1`: default-layout shadow VA spaces fence the guest RM's kernel range
/// ([`Layout::fenced`]); off by default (Linux's layout is unchanged).
pub const FENCE_ENV: &str = "CARAXES_SHADOW_FENCE";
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
            fence: None,
            slot_window: None,
        }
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
}

/// The host RM calls the shadow makes, behind a trait so the plan logic runs against a fake
/// host in the unit tests. [`HostMemory`] implements it with the RM escapes. The ZCULL
/// binding of a host GR context into this VA space is among them (zcull.rs): the shadow
/// takes it back before it unmaps its range.
pub trait ShadowHost: crate::zcull::Host {
    /// `NV50_MEMORY_VIRTUAL` fixed at `va` (hostmem.rs `alloc_virtual_fixed`).
    fn alloc_virtual_fixed(
        &mut self,
        vas: u32,
        va: u64,
        size: u64,
        page_bytes: Option<u64>,
        force_align: bool,
    ) -> Result<u32, u32>;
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
    ) -> u32;
    /// `RM_UNMAP_MEMORY_DMA` (NVOS47); `defer` skips the RM's TLB invalidate.
    fn unmap_dma(&self, h_dma: u32, h_mem: u32, va: u64, length: u64, defer: bool) -> u32;
    /// `RM_FREE`.
    fn free_object(&mut self, handle: u32) -> Result<(), u32>;
    /// `NV0080_CTRL_CMD_DMA_INVALIDATE_TLB` of the VA space.
    fn invalidate_vas(&self, vas: u32) -> u32;
    /// A gather descriptor over the pages `(registered descriptor, offset)`, in this order
    /// (hostmem.rs `gather`).
    fn gather(&mut self, pages: &[(u32, u64)]) -> Result<u32, String>;
    /// Free a gather descriptor.
    fn free_gather(&mut self, handle: u32) -> u32;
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
    ) -> u32 {
        HostMemory::map_dma_fixed(self, h_dma, h_mem, offset, length, va, page_size, snoop, kind, defer)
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
    fn gather(&mut self, pages: &[(u32, u64)]) -> Result<u32, String> {
        HostMemory::gather(self, pages)
    }
    fn free_gather(&mut self, handle: u32) -> u32 {
        HostMemory::free_gather(self, handle)
    }
    fn pte_info(&self, vas: u32, va: u64) -> Result<[PteBlock; 5], u32> {
        HostMemory::pte_info(self, vas, va)
    }
}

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

    fn since(&self, before: &RmCalls) -> RmCalls {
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
/// (sysmem), and its kind must not be compressible. With a compression policy (`comp`,
/// D16b) the kind must be on the Turing allowlist instead (0x00-0x06, 0x08-0x0E); which
/// kind the leaf is then mapped with is [`map_kind`]'s answer.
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
        None if compslice::compressible(kind) => {
            return Resolved::Refused("compressible kind (D16)");
        }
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
    /// The guest PTE's kind, carried into the shadow mapping as a kind override
    /// (`kind_override`) for every uncompressed kind: the engines check a surface's kind
    /// against its layout (Xid 13 "3D-Z KIND Violation" for a Z surface, display-e.md;
    /// "2D KIND Violation" for a pitch surface, SotTR 2026-09-28).
    pub kind: u8,
}

/// The kind a shadow mapping overrides to: the guest's, for every uncompressed Turing kind
/// (0x00 PITCH, 0x01-0x05 depth/stencil, 0x06 GENERIC_16BX2). Without it a leaf keeps the
/// backing object's kind: a pitch surface in the reservation became block-linear generic
/// and the 2D engine faulted (Xid 13 "2D KIND Violation" on FERMI_TWOD_A, SotTR's first
/// frames, 2026-09-28). The host RM accepts any kind the chip supports as an override,
/// vidmem or sysmem (virtual_mem.c:1319-1328). Compressible kinds never get here (D16);
/// with compression per slice (D16b) [`map_kind`] decides instead.
pub fn kind_override(kind: u8) -> Option<u8> {
    (0x00..=0x06).contains(&kind).then_some(kind)
}

/// The kind override a leaf that passed [`resolve_leaf`] is mapped with, and why a
/// compressible kind was downgraded. Without a compression policy it is
/// [`kind_override`], as before D16b. With one it is [`Policy::kind_use`]: every mapping
/// then carries an explicit kind, so none takes the compressed reservation's own kind
/// 0x09. `vid_off` is the leaf's reservation offset when it resolved to vidmem.
fn map_kind(
    kind: u8,
    size: u64,
    vid_off: Option<u64>,
    comp: Option<&Policy>,
) -> Result<(Option<u8>, Option<&'static str>), &'static str> {
    match comp.map(|p| p.kind_use(kind, size, vid_off)) {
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
}

#[derive(Clone, Copy, Debug)]
struct MappedLeaf {
    leaf: Leaf,
    /// The VA of the run holding it.
    run: u64,
    /// The kind override it was mapped with ([`map_kind`]).
    map_kind: Option<u8>,
}

/// A leaf to map: VA, leaf, backing handle, offset in it, snoop (sysmem), and the kind
/// override the filter chose ([`map_kind`]; part of the diff, so a policy change maps the
/// leaf again).
#[derive(Clone, Copy, Debug)]
struct ToMap {
    va: u64,
    leaf: Leaf,
    h_mem: u32,
    off: u64,
    snoop: bool,
    map_kind: Option<u8>,
}

/// Group sorted leaves into runs one RM call can map: contiguous VA, same page size and
/// kind, same backing handle and snoop, adjacent offsets, and inside one region (a run
/// never crosses its 2 MiB virtual object). Returns index ranges into `items`.
fn coalesce(items: &[ToMap]) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < items.len() {
        let mut j = i + 1;
        while j < items.len() {
            let (p, n) = (&items[j - 1], &items[j]);
            let ok = n.va == p.va + p.leaf.size
                && n.leaf.size == p.leaf.size
                && n.leaf.kind == p.leaf.kind
                && n.map_kind == p.map_kind
                && n.h_mem == p.h_mem
                && n.snoop == p.snoop
                && n.off == p.off + p.leaf.size
                && n.va & !(REGION - 1) == items[i].va & !(REGION - 1);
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

/// Counters for the sync lines and the exit summary.
#[derive(Default, Debug, Clone)]
pub struct ShadowStats {
    pub syncs: u64,
    /// Resync requests answered without a walk (no page-table write since the last).
    pub skipped: u64,
    /// Syncs that walked the whole tree (the first sync, always-resync).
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
            "mapped PAs so far: vidmem {}; sysmem chunks {}",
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
            }
        )
    }
}

/// The device-wide budget of live RM mappings, shared by its shadow VA spaces.
#[derive(Clone, Debug)]
pub struct MapBudget {
    pub live: Arc<AtomicUsize>,
    pub limit: usize,
}

impl MapBudget {
    pub fn new(limit: usize) -> Self {
        MapBudget {
            live: Arc::new(AtomicUsize::new(0)),
            limit,
        }
    }

    /// The device's budget: [`DEFAULT_MAP_BUDGET`] live mappings.
    pub fn device() -> Self {
        MapBudget::new(DEFAULT_MAP_BUDGET)
    }

    pub fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    fn add(&self, n: isize) {
        if n >= 0 {
            self.live.fetch_add(n as usize, Ordering::Relaxed);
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
    /// Per unit: every leaf that passed the filter, with its backing.
    units: Vec<(u64, Vec<ToMap>)>,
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
        self.units.is_empty() && self.notes.is_empty()
    }
}

/// The server-thread side of a shadow VA space: the walk, the filter and the refusal log.
pub struct ShadowFront {
    pub root: u64,
    exclude: Vec<(u64, u64)>,
    refused: BTreeMap<u64, Leaf>,
    refused_total: u64,
    /// Units whose last plan wanted a leaf (for a sweep when the exclusions change).
    live_units: BTreeSet<u64>,
    always: bool,
    /// The VA layout of the shadow VAS ([`Layout`]): guest leaves it cannot mirror are refused.
    pub layout: Layout,
    pub skipped: u64,
    /// Malformed entries of the root's tree at the last plan.
    malformed: usize,
    /// The compression policy (D16b, compslice.rs); `None` keeps D16.
    pub comp: Option<Arc<Policy>>,
    /// The policy generation the last plan used: a change re-plans every unit.
    comp_gen: u64,
    /// Compressible leaves mapped downgraded, each noted once.
    downgraded: BTreeMap<u64, Leaf>,
}

impl ShadowFront {
    pub fn new(root: u64) -> Self {
        ShadowFront {
            root,
            exclude: vec![(u64::MAX, u64::MAX)],
            refused: BTreeMap::new(),
            refused_total: 0,
            live_units: BTreeSet::new(),
            always: std::env::var("CARAXES_SHADOW_ALWAYS_RESYNC").as_deref() == Ok("1"),
            layout: Layout::default(),
            skipped: 0,
            malformed: 0,
            comp: None,
            comp_gen: 0,
            downgraded: BTreeMap::new(),
        }
    }

    /// Whether the next sync has work: the guest wrote a table page of this root, or the
    /// exclusions changed, or always-resync is on, or the compression policy changed.
    pub fn needs_sync(&self, fb: &FakeFb, exclude: &[(u64, u64)]) -> bool {
        self.always
            || exclude != self.exclude.as_slice()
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
        let upd = fb.walk_update(Some(sys_mem), root, self.always, MAX_LEAVES);
        let mut units: BTreeSet<u64> = upd.changed.iter().copied().collect();
        // P21 design H: a page this root maps moved into or out of the BAR1 pool.
        let pool_moved = fb.take_pool_rediff(self.root);
        // A wrong root (ptcache.rs, malformed entries): none of its leaves is mapped, and a
        // change of that verdict re-plans every unit.
        let malformed = fb.with_walk(root, |c| c.malformed()).unwrap_or(0);
        let wrong_root = malformed >= WRONG_ROOT_MALFORMED;
        let verdict_changed = wrong_root != (self.malformed >= WRONG_ROOT_MALFORMED);
        let malformed_note = (malformed != self.malformed).then(|| match malformed {
            0 => format!("shadow: root {:#x}: no malformed table entries left [P17]", self.root),
            n => format!(
                "shadow: root {:#x}: {n} malformed table entries, neither followed nor mapped{} [P17]",
                self.root,
                if wrong_root { "; the root looks wrong (a lower-level table?), none of its leaves is mapped" } else { "" }
            ),
        });
        self.malformed = malformed;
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
            truncated: fb.with_walk(root, |c| c.truncated) == Some(true),
            ghosts: upd.removed.clone(),
            ..Default::default()
        };
        plan.notes.extend(malformed_note);
        let mut logged = 0usize;
        for &u in &units {
            // P21 design H: leaves on pool pages point there (fb.rs `remap`).
            let leaves = fb.remap_leaves(
                fb.with_walk(root, |c| c.unit_leaves(u).to_vec())
                    .unwrap_or_default(),
            );
            plan.walked += leaves.len();
            let mut want_u: Vec<ToMap> = Vec::new();
            let old: Vec<u64> = self.refused.range(u..u + REGION).map(|(v, _)| *v).collect();
            let mut refused_u: BTreeMap<u64, Leaf> = BTreeMap::new();
            let old_down: Vec<u64> = self.downgraded.range(u..u + REGION).map(|(v, _)| *v).collect();
            let mut down_u: BTreeMap<u64, Leaf> = BTreeMap::new();
            for (va, t, size, kind) in &leaves {
                if exclude.iter().any(|(lo, hi)| va < hi && va + size > *lo) {
                    plan.excluded += 1;
                    continue;
                }
                let leaf = Leaf {
                    target: *t,
                    size: *size,
                    kind: *kind,
                };
                let resolved = match self.layout.unmirrorable(*va, va + size) {
                    _ if wrong_root => Resolved::Refused("the root holds malformed entries (wrong root?)"),
                    Some(why) => Resolved::Refused(why),
                    // The device's private pages (the owned-GFXP slots among them) are never
                    // a guest leaf's target (fb.rs `FbLayout::private_ranges`).
                    None if matches!(t, Target::Fb(pa) if fb.private_overlaps(*pa, *size)) => {
                        Resolved::Refused("the device's private pages")
                    }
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
                                    "shadow: DOWNGRADED leaf va {va:#x} -> {t:x?} size {size:#x} kind {kind:#x} mapped as {:#x}: {why} [D16b]",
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
    /// ([`Self::fence_carve_many`]), and the regions carved that way.
    pub fence_batched: u64,
    pub fence_batch_regions: u64,
    /// Fence pieces split at 2 MiB boundaries ([`Self::fence_piece`]).
    pub fence_split: u64,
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
    /// The host GR contexts that save ZCULL into a guest buffer of this VAS (zcull.rs).
    pub zcull: crate::zcull::Leases,
    /// Lines of the leases for the next sync's notes.
    zcull_notes: Vec<String>,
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

    /// Hold `[lo, hi)` with one placeholder virtual object (small pages, no mapping).
    pub fn fence_up<H: ShadowHost>(&mut self, h: &mut H, lo: u64, hi: u64) -> Result<(), u32> {
        self.fence_span = Some((lo, hi));
        let hd = h.alloc_virtual_fixed(self.vas, lo, hi - lo, None, false)?;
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
    /// no region or pooled object, no carved set-B range, no fence piece (not during the
    /// teardown).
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

    fn fence_piece<H: ShadowHost>(&mut self, h: &mut H, lo: u64, hi: u64) {
        // A long piece with an end off a 2 MiB boundary is split there: the unaligned ends
        // hold 4 KiB pages, the aligned middle default pages. One 4 KiB-page object over
        // hundreds of MiB (the fence's tail after a carve) cost 0.4-0.7 ms to free and about
        // 0.16 ms to allocate on the host, at every carve (C82).
        let (a, b) = ((lo + REGION - 1) & !(REGION - 1), hi & !(REGION - 1));
        if a < b && (lo != a || hi != b) {
            if lo < a {
                self.fence_piece_one(h, lo, a);
            }
            self.fence_piece_one(h, a, b);
            if b < hi {
                self.fence_piece_one(h, b, hi);
            }
            self.fence_split += 1;
            return;
        }
        self.fence_piece_one(h, lo, hi);
    }

    fn fence_piece_one<H: ShadowHost>(&mut self, h: &mut H, lo: u64, hi: u64) {
        // A piece not on 2 MiB boundaries holds 4 KiB pages at a forced 4 KiB alignment
        // (a default-page object there is refused, hostmem.rs `alloc_virtual_fixed`).
        let (page, force) = if lo % REGION == 0 && hi % REGION == 0 {
            (None, false)
        } else {
            (Some(0x1000), true)
        };
        match h.alloc_virtual_fixed(self.vas, lo, hi - lo, page, force) {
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
            fence_split: 0,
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
            zcull: crate::zcull::Leases::default(),
            zcull_notes: Vec::new(),
        }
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
        let st = h.invalidate_vas(self.vas);
        self.calls.add(Call::Invalidate, t0);
        if st != sys::NV_OK {
            self.stats.invalidate_failed += 1;
            self.defer_tlb = false;
            let line = format!(
                "ERROR shadow: DMA_INVALIDATE_TLB of shadow VAS {:#x} refused {st:#x}; deferred TLB invalidation is off for this VAS from now on (every map and unmap invalidates the VAS itself) [host]",
                self.vas
            );
            eprintln!("vfio-user-nvgpu: {line}");
            self.settle_notes.push(line);
        }
    }

    /// Free a virtual object: the owed invalidate first, then `RM_FREE`.
    fn free_virtual<H: ShadowHost>(&mut self, h: &mut H, handle: u32) {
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
                self.run_gone(r.h_mem);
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
        let hit: Vec<u64> = self
            .pool
            .keys()
            .copied()
            .filter(|rv| exclude.iter().any(|(lo, hi)| *rv < *hi && rv + REGION > *lo))
            .collect();
        for rv in hit {
            if let Some(hd) = self.pool.remove(&rv).and_then(|r| r.handle) {
                self.free_virtual(h, hd);
                self.stats.regions_freed += 1;
                self.fence_back(h, rv);
            }
        }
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
    fn rm_unmap<H: ShadowHost>(&mut self, hm: &H, run: &Run, va: u64, len: u64) -> u32 {
        let t0 = Instant::now();
        let st = hm.unmap_dma(run.h_dma, run.h_mem, va, len, self.defer_tlb);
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
        let st = self.rm_unmap(&*hm, &run, s, e - s);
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
                        ..run
                    },
                );
                n += 1;
                for (_, m) in self.mapped.range_mut(e..run_end) {
                    m.run = e;
                }
            }
            self.budget.add(n);
            if let Some(c) = self.gathers.get_mut(&run.h_mem) {
                *c = c.saturating_add_signed(n);
            }
            let gone: Vec<u64> = self.mapped.range(s..e).map(|(va, _)| *va).collect();
            for va in gone {
                self.mapped.remove(&va);
            }
        } else {
            self.stats.unmap_failed += 1;
            if !whole {
                // The RM refused the split: take the whole run down; the caller maps its
                // other leaves again.
                self.zcull_before_unmap(&*hm, run_va, run_end);
                let st2 = self.rm_unmap(&*hm, &run, run_va, run.size);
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
        }
        self.run_gone(run.h_mem);
        self.free_idle_gathers(hm);
    }

    /// A run of `h_mem` is gone: a gather descriptor no run uses any more becomes idle.
    fn run_gone(&mut self, h_mem: u32) {
        if let Some(c) = self.gathers.get_mut(&h_mem) {
            *c = c.saturating_sub(1);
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
    /// one kind and snoop setting, at least [`GATHER_MIN_LEAVES`] leaves and at least
    /// [`GATHER_MIN_RUNS`] coalesced runs, gets one gather descriptor of its pages in VA
    /// order, and its leaves are rewritten to that backing at offsets 0, 4 KiB, ...: they
    /// then coalesce into one run. The pages are the ones the filter resolved (each leaf's
    /// registered descriptor and offset); a stretch the host refuses keeps its leaves as
    /// they were. Returns the gathers made.
    fn gather_stretches<H: ShadowHost>(&mut self, h: &mut H, todo: &mut [ToMap], notes: &mut Vec<String>) -> Vec<u32> {
        const PAGE: u64 = 0x1000;
        let eligible = |m: &ToMap| m.snoop && m.leaf.size == PAGE && matches!(m.leaf.target, Target::Sys(_));
        let mut made = Vec::new();
        let mut i = 0;
        while i < todo.len() {
            if !eligible(&todo[i]) {
                i += 1;
                continue;
            }
            let mut j = i + 1;
            while j < todo.len()
                && eligible(&todo[j])
                && todo[j].va == todo[j - 1].va + PAGE
                && todo[j].leaf.kind == todo[i].leaf.kind
            {
                j += 1;
            }
            if j - i >= GATHER_MIN_LEAVES && coalesce(&todo[i..j]).len() >= GATHER_MIN_RUNS {
                let pages: Vec<(u32, u64)> = todo[i..j].iter().map(|m| (m.h_mem, m.off)).collect();
                let t0 = Instant::now();
                let r = h.gather(&pages);
                self.calls.add(Call::Gather, t0);
                match r {
                    Ok(g) => {
                        self.gathers.insert(g, 0);
                        self.stats.gathers += 1;
                        self.stats.gathered_leaves += (j - i) as u64;
                        for (k, m) in todo[i..j].iter_mut().enumerate() {
                            m.h_mem = g;
                            m.off = k as u64 * PAGE;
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

    /// Apply a [`Plan`]: per unit, unmap what the guest removed or changed, drop a region
    /// object of the wrong class, and map what is new, coalesced into runs. The host RM lock
    /// is taken per unit, so a long plan never holds it for more than one unit's RM calls.
    /// Returns `(changed, notes)`, the first note the one-line summary of the sync.
    pub fn apply<H: ShadowHost>(
        &mut self,
        hm: &std::sync::Mutex<H>,
        plan: &Plan,
        descs: &[(u32, u64, u64)],
    ) -> (bool, Vec<String>) {
        let t0 = Instant::now();
        let calls0 = self.calls;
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
        for (u, want_v) in &plan.units {
            let u = *u;
            let want: BTreeMap<u64, ToMap> = want_v.iter().map(|m| (m.va, *m)).collect();
            // A failed leaf is retried once the guest changes it.
            let failed_u: Vec<u64> = self.failed.range(u..u + REGION).map(|(v, _)| *v).collect();
            for v in failed_u {
                if want.get(&v).map(|m| m.leaf) != self.failed.get(&v).copied() {
                    self.failed.remove(&v);
                }
            }
            // A leaf whose kind override changed (a D16b policy change) is mapped again.
            let unmap: Vec<u64> = self
                .mapped
                .range(u..u + REGION)
                .filter(|(va, m)| {
                    want.get(va).map(|w| (w.leaf, w.map_kind)) != Some((m.leaf, m.map_kind))
                })
                .map(|(va, _)| *va)
                .collect();
            let need = want.values().next().map(|m| class_of(m.leaf.size));
            let stale = self.regions.get(&u).is_some_and(|reg| Some(reg.class) != need);
            let todo_any = want
                .values()
                .any(|m| !self.mapped.contains_key(&m.va) || unmap.contains(&m.va));
            if unmap.is_empty() && !stale && !todo_any {
                continue;
            }
            let mut h = hm.lock().unwrap();
            // The guest emptied a region with many runs: one RM_FREE of its object instead
            // of one unmap per run (nothing is left to map in it).
            if need.is_none() && self.bulk_on {
                let hd = self.regions.get(&u).and_then(|r| r.handle);
                if let Some(hd) = hd.filter(|_| self.runs.range(u..u + REGION).count() >= BULK_MIN_RUNS) {
                    n_unmap += unmap.len();
                    self.free_region_whole(&mut *h, u, hd);
                    continue;
                }
            }
            let unmap_failed0 = self.stats.unmap_failed;
            n_unmap += unmap.len();
            self.unmap_leaves(&mut *h, &unmap);
            if stale {
                let inside: Vec<u64> = self.mapped.range(u..u + REGION).map(|(v, _)| *v).collect();
                self.unmap_leaves(&mut *h, &inside);
                if let Some(reg) = self.regions.remove(&u) {
                    if let Some(hd) = reg.handle {
                        // The free list takes a region only when the guest emptied it and
                        // the RM unmapped every run in it: a pooled object holds no leaf.
                        let clean = need.is_none()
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
            // Map what is wanted and not mirrored (a refused split may have taken more down).
            let mut todo: Vec<ToMap> = want
                .values()
                .filter(|m| !self.mapped.contains_key(&m.va) && self.failed.get(&m.va) != Some(&m.leaf))
                .copied()
                .collect();
            let made = if self.gather_on && exhausted.is_none() {
                self.gather_stretches(&mut *h, &mut todo, &mut notes)
            } else {
                Vec::new()
            };
            let mut leaf_object_failures = 0usize;
            // Regions whose per-leaf objects had the fence carved for all of them at once.
            let mut carved: BTreeSet<u64> = BTreeSet::new();
            let mut batch_spans: Vec<(u64, u64)> = Vec::new();
            for r in coalesce(&todo) {
                let items = &todo[r];
                let first = items[0];
                let rv = first.va & !(REGION - 1);
                let class = class_of(first.leaf.size);
                if exhausted.is_some() || leaf_object_failures >= LEAF_OBJECT_FAILURES_PER_REGION {
                    for m in items {
                        self.failed.insert(m.va, m.leaf);
                    }
                    n_exhausted += items.len();
                    continue;
                }
                if !self.regions.contains_key(&rv) {
                    let touches_b = exclude.iter().any(|(lo, hi)| rv < *hi && rv + REGION > *lo);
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
                        let ta = Instant::now();
                        let r = h.alloc_virtual_fixed(self.vas, rv, REGION, page, false);
                        self.calls.add(Call::ObjectAlloc, ta);
                        match r {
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
                                "ERROR shadow: the device's mapping budget of {} live RM mappings is reached; set-A leaves from va {:#x} on are refused and never mapped (the guest's access faults on its own channel) [host protection, CARAXES_MAP_BUDGET]",
                                self.budget.limit, piece[0].va
                            );
                            eprintln!("vfio-user-nvgpu: {line}");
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
                            let ta = Instant::now();
                            let r = h.alloc_virtual_fixed(self.vas, p0.va, len, Some(p0.leaf.size), true);
                            self.calls.add(Call::ObjectAlloc, ta);
                            match r {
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
                    let mut st = self.rm_map(&*h, h_dma, &p0, len);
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
                        st = self.rm_map(&*h, h_dma, m, m.leaf.size);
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
                if self.gathers.get(&g) == Some(&0) {
                    self.gathers.remove(&g);
                    self.gathers_idle.push(g);
                }
            }
            self.free_idle_gathers(&mut *h);
        }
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
            || !plan.notes.is_empty()
            || !settle_notes.is_empty();
        let mut out = vec![format!(
            "shadow: sync {} leaves walked{} in {} unit(s), {} table read(s){} ({} set-A, {} set-B excluded, {} refused now) -> {n_unmap} unmapped, {n_leaves} mapped in {n_map} call(s), {n_fail} failed, {n_budget} over budget; mirrored {} leaves in {} RM mapping(s) ({} before), {} region object(s) + {} leaf object(s) + {} pooled; device live maps {}/{}; totals: {} maps ({} leaves), {} unmaps ({} partial, {} failed), {} map-failed, {} over budget, {} refused, {} region(s) refused; walk {} us, apply {us_apply} us{}, sync {us} us; {}{}; {}",
            plan.walked,
            if plan.full { " [full walk]" } else { "" },
            plan.units.len(),
            plan.reads,
            if plan.truncated { " [TRUNCATED at the leaf cap]" } else { "" },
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
        )];
        out.extend(plan.notes.iter().cloned());
        out.extend(settle_notes);
        out.extend(notes);
        (changed, out)
    }

    /// One `RM_MAP_MEMORY_DMA` of `len` bytes from `m`'s backing at `m.va`, deferred when
    /// the switch is on (the VAS then owes an invalidate).
    fn rm_map<H: ShadowHost>(&mut self, h: &H, h_dma: u32, m: &ToMap, len: u64) -> u32 {
        let t0 = Instant::now();
        let st = h.map_dma_fixed(
            h_dma,
            m.h_mem,
            m.off,
            len,
            m.va,
            page_size_flag(m.leaf.size),
            m.snoop,
            m.map_kind,
            self.defer_tlb,
        );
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
        let Some(p) = self.comp.clone() else {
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
                eprintln!("vfio-user-nvgpu: {line}");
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
            },
        );
        self.budget.add(1);
        if let Some(c) = self.gathers.get_mut(&h_mem) {
            *c += 1;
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
            "{} syncs ({} skipped clean, {} full walks, {} with tables in guest sysmem re-read ({} node(s)), {} table reads, {} units diffed; max {} us, total {} ms), {} maps ({} leaves), {} unmaps ({} partial, {} failed), {} map-failed, {} over budget, {} left unmapped on an exhausted host in {} sync(s), {} refused by the filter, {} region objects ({} freed, {} of them whole with {} mappings, {} refused, {} pooled), {} per-leaf objects, {} gather descriptor(s) for {} leaves ({} refused, {} live); {} leaves in {} RM mappings at the end; {}; TLB invalidation {}{}; {}",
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
    }

    /// The fence's work for the summary: pieces freed for regions (of them in batched carves),
    /// ranges put back, placeholders refused, pieces split at 2 MiB, pieces live.
    fn fence_line(&self) -> String {
        format!(
            "; fence: {} piece(s) freed ({} in batched carves of {} region(s)), {} put back, {} refused, {} split at 2 MiB, {} live",
            self.fence_stats.0,
            self.fence_batched,
            self.fence_batch_regions,
            self.fence_stats.1,
            self.fence_stats.2,
            self.fence_split,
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
                if self.rm_unmap(&*h, &run, va, run.size) != sys::NV_OK {
                    self.stats.unmap_failed += 1;
                }
                if run.own_object {
                    self.teardown_objects.push(run.h_dma);
                }
                self.runs.remove(&va);
                self.run_gone(run.h_mem);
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
            let t0 = Instant::now();
            let _ = h.free_object(self.vas);
            self.calls.add(Call::ObjectFree, t0);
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
        // D16: a compressible kind never passes, whatever the address.
        assert!(matches!(
            resolve_leaf(&Target::Fb(BASE), 0x1000, 0x0A, BASE, END, &descs, None),
            Resolved::Refused(_)
        ));
    }

    fn tm(va: u64, pa: u64, size: u64, kind: u8, h: u32) -> ToMap {
        ToMap {
            va,
            leaf: Leaf {
                target: Target::Fb(pa),
                size,
                kind,
            },
            h_mem: h,
            off: pa - BASE,
            snoop: false,
            map_kind: kind_override(kind),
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

    /// The Xid 31 of 2026-09-24 (docs/caraxes/memory-model.md §2, "The alias in the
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

    #[test]
    fn the_budget_counts_up_and_down() {
        let b = MapBudget::new(3);
        b.add(2);
        b.add(1);
        assert_eq!(b.live(), 3);
        b.add(-2);
        assert_eq!(b.live(), 1);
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
        /// The ZCULL BINDs: `(RM calls seen before it, channel, VA, mode)`.
        zcull: RefCell<Vec<(usize, u32, u64, u32)>>,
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
        fn calls(&self, c: Call) -> Vec<Seen> {
            self.seen.borrow().iter().filter(|s| s.call == c).cloned().collect()
        }
        fn kinds(&self) -> Vec<Call> {
            self.seen.borrow().iter().map(|s| s.call).collect()
        }
    }

    impl ShadowHost for FakeHost {
        fn alloc_virtual_fixed(&mut self, _vas: u32, va: u64, size: u64, _p: Option<u64>, _f: bool) -> Result<u32, u32> {
            self.next += 1;
            self.seen.borrow_mut().push(Seen { call: Call::ObjectAlloc, va, len: size, defer: false });
            if let Some(st) = self.alloc_status {
                return Err(st);
            }
            Ok(0x100 + self.next)
        }
        fn map_dma_fixed(&self, h_dma: u32, h_mem: u32, o: u64, len: u64, va: u64, _ps: u32, _s: bool, k: Option<u8>, defer: bool) -> u32 {
            self.seen.borrow_mut().push(Seen { call: Call::Map, va, len, defer });
            if let Some(st) = self.map_status {
                return st;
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
        fn gather(&mut self, pages: &[(u32, u64)]) -> Result<u32, String> {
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
            leaf: Leaf { target: Target::Sys(iova), size: 0x1000, kind: k },
            h_mem: 7,
            off: iova,
            snoop,
            map_kind: Some(k),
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

    /// D16: a compressible leaf inside an otherwise contiguous stretch is refused by the
    /// filter, never reaches a map call, and splits the run around it.
    /// Every uncompressed guest kind reaches the host PTE as an override: pitch (the 2D
    /// KIND Violation of SotTR, 2026-09-28), depth/stencil (display-e.md) and generic.
    /// INVALID and the compressible kinds (refused by D16 before any map) get none.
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
    fn a_compressible_leaf_splits_the_run_and_is_never_mapped() {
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
        assert_eq!(plan.want, 5);
        assert_eq!(plan.refused_now, 1);
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(true, true);
        let (changed, lines) = s.apply(&host, &plan, &[]);
        assert!(changed);
        let h = host.lock().unwrap();
        let maps = h.calls(Call::Map);
        assert_eq!(
            maps.iter().map(|m| (m.va, m.len)).collect::<Vec<_>>(),
            vec![(0x1000, 0x3000), (0x5000, 0x2000)]
        );
        assert!(maps.iter().all(|m| !(m.va..m.va + m.len).contains(&0x4000)));
        assert!(lines.iter().any(|l| l.contains("REFUSED leaf va 0x4000") && l.contains("D16")));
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
    /// (docs/caraxes/bar1-pool.md §9).
    #[test]
    fn a_pool_rediff_touches_only_the_region_of_the_moved_page() {
        let host = Mutex::new(FakeHost::default());
        let mut s = sv(false, true);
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
        // Splits at 2 MiB boundaries add at most two pieces per long piece.
        assert!(allocs <= 40 + 2 + 41 + 4, "{allocs} allocations");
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

    /// Sysmem 4 KiB leaves `(va, iova)` of registered descriptor 7 (IOVA base `SYS`).
    fn splan_of(leaves: &[(u64, u64)], units: &[u64]) -> Plan {
        let mut by: BTreeMap<u64, Vec<ToMap>> = units.iter().map(|u| (*u, Vec::new())).collect();
        for &(va, iova) in leaves {
            by.entry(va & !(REGION - 1)).or_default().push(ToMap {
                va,
                leaf: Leaf { target: Target::Sys(iova), size: 0x1000, kind: 6 },
                h_mem: 7,
                off: iova - SYS,
                snoop: true,
                map_kind: Some(6),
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
    /// off) the plan is D16's: compressible kinds refused, 0x0F mapped without an override.
    #[test]
    fn with_compression_the_allowlist_decides_each_leafs_kind() {
        let mut fb = FakeFb::new(END + (64 << 20));
        let (root, pt, bt) = dual_tree(&mut fb);
        let x = BASE + 0x10_0000;
        fb.write_u64(bt + 8, gpte(BASE + 0x20_0000, 0x0C, false, 0)); // VA 0x10000, 64 KiB
        fb.write_u64(bt + 16, gpte(BASE + 0x21_0000, 0x08, false, 0)); // VA 0x20000
        fb.write_u64(pt + 8, gpte(x, 0x0C, false, 0)); // VA 0x1000, 4 KiB
        // VA 0x2000: SMSKED_MESSAGE, the one kind off the allowlist the walk passes (it
        // drops 0x07 and above 0x0F as malformed, ptcache.rs).
        fb.write_u64(pt + 16, gpte(x + 0x1000, 0x0F, false, 0));
        fb.write_u64(pt + 24, gpte(0x7fff_0000_1000, 0x08, true, 0)); // VA 0x3000: sysmem
        fb.write_u64(pt + 32, gpte(x + 0x3000, 0x03, false, 0)); // VA 0x4000: S8Z24
        let mem = GuestMemory::new();
        let mut front = ShadowFront::new(root);
        front.comp = Some(policy());
        let plan = front.plan(&fb, &mem, BASE, END, 1, &[], &DESCS).unwrap();
        let want: BTreeMap<u64, (Option<u8>, u32, u64)> = [
            (0x1000, (Some(0x03), 1, 0x10_0000)),
            (0x3000, (Some(0x06), 7, 0x1000)),
            (0x4000, (Some(0x03), 1, 0x10_3000)),
            (0x10000, (Some(0x0C), 1, 0x20_0000)),
            (0x20000, (Some(0x08), 1, 0x21_0000)),
        ]
        .into_iter()
        .collect();
        assert_eq!(by_va(&plan), want);
        assert_eq!((plan.refused_now, plan.downgraded), (1, 2));
        assert!(plan.notes.iter().any(|l| l.contains("REFUSED leaf va 0x2000") && l.contains("allowlist")));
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
        // Switch off: D16 as before.
        let plan = ShadowFront::new(root).plan(&fb, &mem, BASE, END, 1, &[], &DESCS).unwrap();
        let off: BTreeMap<u64, (Option<u8>, u32, u64)> =
            [(0x2000, (None, 1, 0x10_1000)), (0x4000, (Some(0x03), 1, 0x10_3000))].into_iter().collect();
        assert_eq!(by_va(&plan), off);
        assert_eq!((plan.refused_now, plan.downgraded), (4, 0));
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
}
