// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The fake framebuffer for milestone 1 (llm/design/vfio/fb-model.md §4): sparse
//! host RAM sized to the advertised FB, reached by the guest through the PRAMIN
//! window (BAR0 0x700000 plus `NV_PBUS_BAR0_WINDOW`) and through BAR3/BAR1 with a
//! walk of the guest's own GMMU page tables, which live in this same memory.
//!
//! [`FbLayout`] says which FB addresses the guest uses. Without a host VRAM
//! reservation the FB is `[0, profile)` as in milestone 1. With one (E5b,
//! `--reserve-vram`, llm/design/vfio/memory-model.md) the guest's FB address space is
//! the host card's, and every address the guest uses lies in the reserved host range:
//! guest FB address X is host VRAM address X. The fake FB stays the backing store
//! until the host channels come (E5b part 2) and counts every access outside the
//! reservation.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use crate::pagemap::{PageMap, PageSet};
use crate::guestmem::GuestMemory;
use crate::latework::{found, looked, Late, Look};

const PAGE: u64 = 4096;
const MIB: u64 = 1 << 20;
/// A walk's live BAR2 table pages as of its tables generation and the BAR2 live generation
/// (`FakeFb::live_tables`): `(tables generation, live generation, pages)`.
type LiveTables = (u64, u64, Vec<u64>);

/// The BAR2 walk's entry among the walks' live table pages (`FakeFb::live_tables`); the
/// walks are keyed by their root's FB address, never this.
const BAR2_WALK_KEY: u64 = u64::MAX;

/// The device-owned top of a reservation: the BAR2 and BAR1 root page directories
/// (`bar2PdeBase`, `bar1PdeBase` of the static info), kept 2 MiB so the usable range
/// stays 2 MiB aligned for big pages.
pub const CARVE_OUT: u64 = 2 * MIB;

/// Which FB addresses the guest is given (llm/design/vfio/memory-model.md §1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FbLayout {
    /// The FB address space: `NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE`, from which the guest
    /// computes its WPR layout top-down; the fake FB spans it.
    pub addr_space: u64,
    /// The profile's FB size: `GspStaticConfigInfo.fb_length`, what `nvidia-smi` reports.
    pub profile: u64,
    /// The guest-visible owned range. It is identical to [`Self::host_reservation`] for
    /// the established layout and starts at zero for the optional zero-based layout.
    pub reservation: Option<(u64, u64)>,
    /// The physical host VRAM reservation backing [`Self::reservation`]. Guest addresses
    /// are translated to offsets in this range; it never moves when the guest range is
    /// rebased.
    pub host_reservation: Option<(u64, u64)>,
    /// P21 design H: bytes of the reservation below the carve-out held back as the BAR1
    /// pool (llm/design/vfio/bar1-pool.md); 0 without it. Taken out of the usable FB.
    pub pool: u64,
    /// Bytes of the reservation below the BAR1 pool held as the owned-GFXP slots
    /// (gfxpslot.rs, llm/research/gr-preemption-2026-09-29.md step 2); 0 without them.
    /// Taken out of the usable FB and reported reserved; device-private.
    pub gfxp: u64,
    /// Real compression per VM slice (`LVFIO_COMPRESSION=slice`, compression.rs): the
    /// guest is told that its usable FB is compressible. Only with a reservation, whose
    /// physical pages carry their own comptag lines ([`Self::with_compression`]).
    pub compressible: bool,
}

impl FbLayout {
    /// Milestone 1 to E5a: FB `[0, profile)`, the fake GSP's WPR at its top.
    pub fn plain(profile: u64) -> Self {
        FbLayout {
            addr_space: profile,
            profile,
            reservation: None,
            host_reservation: None,
            pool: 0,
            gfxp: 0,
            compressible: false,
        }
    }

    /// Guest FB addresses equal to host VRAM addresses: the address space is the host
    /// card's (`addr_space`, its whole FB), the usable FB is the reservation
    /// `[base, end)` minus the device's carve-out at its top, and everything else is
    /// reserved. The guest computes its (fake) WPR below `addr_space`, above `end`.
    pub fn reserved(profile: u64, addr_space: u64, base: u64, end: u64) -> Result<Self, String> {
        if base % (2 * MIB) != 0 || end % (2 * MIB) != 0 || end <= base + CARVE_OUT {
            return Err(format!(
                "reservation {base:#x}..{end:#x} is not a 2 MiB aligned range above the carve-out"
            ));
        }
        if end - base < profile {
            return Err(format!(
                "reservation {base:#x}..{end:#x} is smaller than the profile ({profile:#x})"
            ));
        }
        if end > addr_space {
            return Err(format!(
                "reservation end {end:#x} beyond the FB address space {addr_space:#x}"
            ));
        }
        Ok(FbLayout {
            addr_space,
            profile,
            reservation: Some((base, end)),
            host_reservation: Some((base, end)),
            pool: 0,
            gfxp: 0,
            compressible: false,
        })
    }

    /// Rebase the guest-visible reservation to zero while retaining the physical host
    /// reservation and the card-sized address space used by the fake WPR layout.
    pub fn zero_based(mut self) -> Result<Self, String> {
        let (base, end) = self
            .reservation
            .ok_or("zero-based FB needs a host VRAM reservation")?;
        let len = end
            .checked_sub(base)
            .ok_or("zero-based FB reservation is inverted")?;
        self.reservation = Some((0, len));
        Ok(self)
    }

    /// Offset of the whole guest range `[pa, pa + len)` in its reservation. A plain
    /// layout has no separate descriptor, so its addresses are identity offsets within
    /// `addr_space`.
    pub fn reservation_offset(&self, pa: u64, len: u64) -> Option<u64> {
        let limit = pa.checked_add(len)?;
        match self.reservation {
            Some((base, end)) if pa >= base && limit <= end => pa.checked_sub(base),
            None if limit <= self.addr_space => Some(pa),
            _ => None,
        }
    }

    /// Translate a whole guest FB range to its physical host VRAM start. Reserved
    /// layouts use the same descriptor offset before and after a zero-based rebase;
    /// plain layouts are identity-addressed host RAM.
    pub fn guest_range_to_host(&self, pa: u64, len: u64) -> Option<u64> {
        let off = self.reservation_offset(pa, len)?;
        match self.host_reservation {
            Some((base, end)) => {
                let host = base.checked_add(off)?;
                host.checked_add(len).filter(|limit| *limit <= end)?;
                Some(host)
            }
            None => Some(pa),
        }
    }

    /// The same layout with a BAR1 pool of `len` bytes (a multiple of 2 MiB) carved from
    /// the top of the usable FB, right below the carve-out: the guest's region table then
    /// ends its usable region below the pool and reports the pool as reserved
    /// (llm/design/vfio/bar1-pool.md).
    pub fn with_pool(self, len: u64) -> Result<Self, String> {
        let (lo, hi) = self
            .usable()
            .ok_or("the BAR1 pool needs a VRAM reservation (--reserve-vram)")?;
        if len == 0 || len % (2 * MIB) != 0 || len.saturating_add(2 * MIB) > hi - lo {
            return Err(format!(
                "BAR1 pool of {len:#x} bytes does not fit the usable FB [{lo:#x}, {hi:#x}) in 2 MiB units"
            ));
        }
        Ok(FbLayout {
            pool: self.pool + len,
            ..self
        })
    }

    /// The same layout with `len` bytes (a multiple of 2 MiB) of owned-GFXP slots carved from
    /// the top of the usable FB, right below the BAR1 pool (or the carve-out): the region
    /// table reports them reserved with the rest above the usable end, and they join the
    /// device's private pages ([`Self::private_ranges`]).
    pub fn with_gfxp(self, len: u64) -> Result<Self, String> {
        let (lo, hi) = self
            .usable()
            .ok_or("GFXP slots need a VRAM reservation (--reserve-vram)")?;
        if len == 0 || len % (2 * MIB) != 0 || len.saturating_add(2 * MIB) > hi - lo {
            return Err(format!(
                "GFXP slots of {len:#x} bytes do not fit the usable FB [{lo:#x}, {hi:#x}) in 2 MiB units"
            ));
        }
        Ok(FbLayout {
            gfxp: self.gfxp + len,
            ..self
        })
    }

    /// The owned-GFXP slots `[start, end)`, right below the BAR1 pool, when there are some.
    pub fn gfxp_range(&self) -> Option<(u64, u64)> {
        match self.reservation {
            Some((_, end)) if self.gfxp > 0 => {
                let top = end - CARVE_OUT - self.pool;
                Some((top - self.gfxp, top))
            }
            _ => None,
        }
    }

    /// The device's private pages: no guest BAR, PRAMIN, CE or shadow access may reach them
    /// (`FakeFb::set_private`): the owned-GFXP slots and the top of the carve-out (the device
    /// CE's and the invalidator's tables and rings, devce.rs `PRIVATE_AT`).
    pub fn private_ranges(&self) -> Vec<(u64, u64)> {
        let mut out: Vec<(u64, u64)> = self.gfxp_range().into_iter().collect();
        if let Some((base, end)) = self.reservation {
            out.push((end.saturating_sub(crate::devce::PRIVATE_AT).max(base), end));
        }
        out
    }

    /// The device's carve-out `[start, end)` at the top of the reservation. The guest's kernel
    /// writes parts of it through BAR2 and PRAMIN (the BAR1 root, its tables), so it is not
    /// private to those; no engine has business there (`FakeFb::set_carve_out`).
    pub fn carve_out(&self) -> Option<(u64, u64)> {
        self.reservation.map(|(_, end)| (end - CARVE_OUT, end))
    }

    /// The same layout with its usable FB given to the guest as compressible (`on`) or not.
    /// In 1:1 comptag mode a page's comptag line follows from its physical address
    /// (compression.rs), so only a reservation can be: its lines are this VM's alone. Set
    /// it only when the host holds the reservation as compressible backing (hostmem.rs):
    /// a guest told "compressible" over uncompressed backing picks compressible kinds the
    /// shadow tables then refuse.
    pub fn with_compression(self, on: bool) -> Result<Self, String> {
        if on && self.host_reservation.is_none() {
            return Err("compression per VM slice needs a VRAM reservation (--reserve-vram)".into());
        }
        Ok(FbLayout {
            compressible: on,
            ..self
        })
    }

    /// The BAR1 pool `[start, end)`, right below the carve-out, when there is one.
    pub fn pool_range(&self) -> Option<(u64, u64)> {
        match self.reservation {
            Some((_, end)) if self.pool > 0 => Some((end - CARVE_OUT - self.pool, end - CARVE_OUT)),
            _ => None,
        }
    }

    /// `(bar2PdeBase, bar1PdeBase)` in the carve-out, with a reservation.
    pub fn bar_roots(&self) -> Option<(u64, u64)> {
        self.reservation
            .map(|(_, end)| (end - CARVE_OUT, end - CARVE_OUT + PAGE))
    }

    /// The usable FB `[base, end - CARVE_OUT - pool - gfxp)` the region table gives the
    /// guest's heap, with a reservation.
    pub fn usable(&self) -> Option<(u64, u64)> {
        self.reservation
            .map(|(base, end)| (base, end - CARVE_OUT - self.pool - self.gfxp))
    }

    /// Whether `[pa, pa + len)` lies inside the reservation or plain address space.
    pub fn inside(&self, pa: u64, len: u64) -> bool {
        self.reservation_offset(pa, len).is_some()
    }
}

/// Accesses of the fake FB outside the reservation (E5b check: none may happen).
#[derive(Default)]
pub struct Outside {
    pub reads: Cell<u64>,
    pub writes: Cell<u64>,
    pub first: RefCell<Vec<(char, u64, usize)>>,
}

/// Where a BAR access lands after the page-table walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// Video memory (the fake FB) at this address.
    Fb(u64),
    /// Guest system memory at this physical address.
    Sys(u64),
    /// Sparse mapping: reads give 0, writes are dropped.
    Sparse,
    /// Not mapped (invalid entry at `level`).
    Unmapped { level: u8 },
}

/// The runs `[start, end)` of marked bytes.
pub fn marked_runs(mask: &[bool]) -> impl Iterator<Item = (usize, usize)> + '_ {
    let mut at = 0;
    std::iter::from_fn(move || {
        at += mask[at..].iter().position(|m| *m)?;
        let start = at;
        at += mask[at..].iter().position(|m| !*m).unwrap_or(mask.len() - at);
        Some((start, at))
    })
}

/// Where the bytes of the FB live. E5b part 1: host RAM ([`HostRamStore`]); part 2
/// puts the real reserved VRAM behind the same two calls (windows of the reservation
/// mapped through the host's BAR1, or forwarded writes). Addresses are FB addresses,
/// already checked against the address space.
pub trait FbStore: Send {
    /// Take the store's whole share of the host's BAR1 now.
    fn hold_windows(&self) -> Result<(), String> {
        Ok(())
    }
    /// Fill `buf` from FB address `pa`.
    fn read(&self, pa: u64, buf: &mut [u8]);
    /// The dwords at the FB addresses `pas`, in no order.
    fn read_dwords(&self, pas: &[u64], out: &mut [u32]) {
        for (pa, d) in pas.iter().zip(out) {
            let mut b = [0u8; 4];
            self.read(*pa, &mut b);
            *d = u32::from_le_bytes(b);
        }
    }
    /// Store `data` at FB address `pa`.
    fn write(&mut self, pa: u64, data: &[u8]);
    /// [`Self::write`], in VRAM only after the next [`Self::flush`]; reads through the store see
    /// it at once.
    fn post(&mut self, pa: u64, data: &[u8]) {
        self.write(pa, data)
    }
    /// Store the bytes of `data` that `mask` marks at FB address `pa`; the others stay as they are.
    fn write_masked(&mut self, pa: u64, data: &[u8], mask: &[bool]) {
        for (at, end) in marked_runs(mask) {
            self.write(pa + at as u64, &data[at..end]);
        }
    }
    /// Pages holding data (for the tests and the summary).
    fn pages_touched(&self) -> usize {
        0
    }
    /// The counters of a VRAM-backed store, if this is one.
    fn vram_stats(&self) -> Option<VramStats> {
        None
    }
    /// Drain any write-combining buffers to real VRAM (VRAM store only; no-op otherwise).
    fn flush(&self) {}
    /// Whether [`Self::flush`] has something to wait for.
    fn owes(&self) -> bool {
        false
    }
    /// Put the stores so far before the next ones, without waiting until they have arrived.
    /// `owed`: what [`Self::owes`] said before the stores this is about.
    fn order(&self, _owed: bool) {
        self.flush()
    }
    /// Whether a store of `len` bytes at `pa` finds its window mapped: mapping one takes the
    /// host RM a fraction of a millisecond.
    fn window_ready(&self, _pa: u64, _len: usize) -> bool {
        true
    }
    /// Whether the store outlives a device reset (memory that was allocated once, novaslice.rs;
    /// the windows of [`VramStore`]); the others start anew with the model.
    fn outlives_reset(&self) -> bool {
        false
    }
    /// The device was reset and keeps this store.
    fn after_reset(&mut self) {}
    /// Zero everything a guest has stored, for the next client.
    fn wipe(&mut self) {}
    /// The store's line of the exit summary.
    fn summary(&self) -> Option<String> {
        None
    }
    /// Release mappings which depend on the host RM client before that client is freed.
    /// Keeps accumulated counters available for the exit summary. Idempotent.
    fn shutdown(&mut self) {}
    /// Keep `w` mapped for good and serve its range from it, outside the LRU windows
    /// (the BAR1 pool's own dma-buf mapping, [`FakeFb::pin_store_window`]). False when the
    /// store has no windows (the window is dropped).
    fn pin_window(&mut self, _w: Box<dyn WindowBacking>) -> bool {
        false
    }
    /// Map `len` bytes at FB address `pa` for good as a window that another thread may use
    /// at the same time (the display core's record windows, llm/design/vfio/display-own-clock.md
    /// §2.3), and serve the range from it here too. `None` when the store cannot.
    fn share_window(&mut self, _pa: u64, _len: usize) -> Option<std::sync::Arc<dyn SharedWindow>> {
        None
    }
}

/// A window other threads may use at the same time as the store: its reads and writes are
/// device-memory accesses of at most eight bytes each, like the GPU's own (the display
/// core's record windows).
pub trait SharedWindow: WindowBacking + Sync {}

/// The owner of FB record windows (the display's `RecordPins`, display/core_path.rs): told
/// to stop using the window of the region at `start` before the region's pages leave VRAM
/// as the window sees it (a page entering the BAR2 memfd or the BAR1 pool). It must not
/// return before no user of the window is left (the display takes its windows' write lock).
pub trait RecordRevoke: Send + Sync {
    fn revoke(&self, start: u64);
}

/// A record window granted over FB pages `[first, end)` (page numbers) to `owner`.
#[derive(Clone)]
pub struct RecordGrant {
    pub first: u64,
    pub end: u64,
    pub owner: std::sync::Weak<dyn RecordRevoke>,
}

/// Revoke every grant of `grants` over a page in `[first, end)` and drop it; returns their
/// page ranges.
pub fn revoke_grants(grants: &mut Vec<RecordGrant>, first: u64, end: u64) -> Vec<(u64, u64)> {
    if grants.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    grants.retain(|g| {
        if g.first < end && first < g.end {
            if let Some(o) = g.owner.upgrade() {
                o.revoke(g.first * PAGE);
            }
            out.push((g.first, g.end));
            false
        } else {
            true
        }
    });
    out
}

/// A shared window as one of the store's pinned windows.
struct ArcWindow(std::sync::Arc<dyn SharedWindow>);

impl WindowBacking for ArcWindow {
    fn offset(&self) -> u64 {
        self.0.offset()
    }
    fn len(&self) -> usize {
        self.0.len()
    }
    fn flush(&self) {
        self.0.flush()
    }
    fn read(&self, off: u64, buf: &mut [u8]) {
        self.0.read(off, buf)
    }
    fn write(&self, off: u64, data: &[u8]) {
        self.0.write(off, data)
    }
}

/// Sparse host RAM, zero until written (fb-model.md §4a).
#[derive(Default)]
pub struct HostRamStore {
    pages: HashMap<u64, Box<[u8; PAGE as usize]>>,
}

impl FbStore for HostRamStore {
    fn read(&self, pa: u64, buf: &mut [u8]) {
        let mut done = 0usize;
        while done < buf.len() {
            let o = pa + done as u64;
            let in_page = (o % PAGE) as usize;
            let n = (PAGE as usize - in_page).min(buf.len() - done);
            match self.pages.get(&(o / PAGE)) {
                Some(p) => buf[done..done + n].copy_from_slice(&p[in_page..in_page + n]),
                None => buf[done..done + n].fill(0),
            }
            done += n;
        }
    }

    fn write(&mut self, pa: u64, data: &[u8]) {
        let mut done = 0usize;
        while done < data.len() {
            let o = pa + done as u64;
            let in_page = (o % PAGE) as usize;
            let n = (PAGE as usize - in_page).min(data.len() - done);
            let p = self
                .pages
                .entry(o / PAGE)
                .or_insert_with(|| Box::new([0u8; PAGE as usize]));
            p[in_page..in_page + n].copy_from_slice(&data[done..done + n]);
            done += n;
        }
    }

    fn pages_touched(&self) -> usize {
        self.pages.len()
    }
}

/// A hook that sees every FB write before the store takes it (llm/design/vfio/dma-routes.md
/// §4: the place where a page-table write filter will sit; today a no-op).
pub trait WriteFilter: Send {
    fn before_write(&mut self, _pa: u64, _data: &[u8]) {}
}

/// The default filter: nothing is rewritten.
pub struct NoFilter;

impl WriteFilter for NoFilter {}

/// Something that gives CPU windows onto the reservation ([`VramStore`]): the host
/// memory client in the device, a RAM fake in the tests.
pub trait WindowSource: Send {
    /// Map `len` bytes at reservation offset `offset`; the error is an RM status.
    fn map(&mut self, offset: u64, len: usize) -> Result<Box<dyn WindowBacking>, u32>;
    /// [`WindowSource::map`] for a window other threads use too ([`SharedWindow`]); the
    /// error is an RM status, 0 when the source has no shared windows.
    fn map_shared(
        &mut self,
        _offset: u64,
        _len: usize,
    ) -> Result<std::sync::Arc<dyn SharedWindow>, u32> {
        Err(0)
    }
    /// A window of `len` bytes was unmapped (its host BAR1 is free again).
    fn released(&mut self, _len: usize) {}
    /// Windows the host BAR1 floor refused so far (hostfloor.rs).
    fn bar1_refused(&self) -> u64 {
        0
    }
}

/// One mapped window: byte access at reservation offsets.
pub trait WindowBacking: Send {
    fn offset(&self) -> u64;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn flush(&self) {}
    fn read(&self, off: u64, buf: &mut [u8]);
    /// The dwords at `offs`, in no order.
    fn read_dwords(&self, offs: &[u64], out: &mut [u32]) {
        for (off, d) in offs.iter().zip(out) {
            let mut b = [0u8; 4];
            self.read(*off, &mut b);
            *d = u32::from_le_bytes(b);
        }
    }
    fn write(&self, off: u64, data: &[u8]);
    /// [`Self::write`] that may stay in the CPU's write-combining buffers until a flush.
    fn post(&self, off: u64, data: &[u8]) {
        self.write(off, data)
    }
    /// Store the bytes of `data` that `mask` marks.
    fn write_masked(&self, off: u64, data: &[u8], mask: &[bool]) {
        for (at, end) in marked_runs(mask) {
            self.write(off + at as u64, &data[at..end]);
        }
    }
}

impl WindowBacking for crate::hostmem::Window {
    fn offset(&self) -> u64 {
        self.offset
    }
    fn len(&self) -> usize {
        self.len
    }
    fn read(&self, off: u64, buf: &mut [u8]) {
        crate::hostmem::Window::read(self, off, buf)
    }
    fn read_dwords(&self, offs: &[u64], out: &mut [u32]) {
        crate::hostmem::Window::read_dwords(self, offs, out)
    }
    fn write(&self, off: u64, data: &[u8]) {
        crate::hostmem::Window::write(self, off, data)
    }
    fn post(&self, off: u64, data: &[u8]) {
        crate::hostmem::Window::post(self, off, data)
    }
    fn write_masked(&self, off: u64, data: &[u8], mask: &[bool]) {
        crate::hostmem::Window::write_masked(self, off, data, mask)
    }
    fn flush(&self) {
        crate::hostmem::Window::flush(self)
    }
}

impl SharedWindow for crate::hostmem::Window {}

impl WindowSource for crate::hostmem::ReservationMapper {
    fn map(&mut self, offset: u64, len: usize) -> Result<Box<dyn WindowBacking>, u32> {
        // Never through the `HostMemory` lock: the FB is walked while it is held.
        let w = crate::hostmem::ReservationMapper::map(self, offset, len)?;
        Ok(Box::new(w))
    }
    fn map_shared(
        &mut self,
        offset: u64,
        len: usize,
    ) -> Result<std::sync::Arc<dyn SharedWindow>, u32> {
        let w = crate::hostmem::ReservationMapper::map(self, offset, len)?;
        Ok(std::sync::Arc::new(w))
    }
    fn released(&mut self, len: usize) {
        crate::hostmem::ReservationMapper::released(self, len)
    }
    fn bar1_refused(&self) -> u64 {
        self.bar1_guard().stats().refused()
    }
}

/// Why the device reads or writes VRAM (the exit summary's split of the store's reads and
/// of its BAR1 window maps): a scoped tag the accessing path sets ([`ReadWhy::scope`]);
/// accesses without one count as `other`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadWhy {
    Other = 0,
    /// `FakeFb::read`: the device's data reads (channels, RPCs, the display, watched dwords).
    Data = 1,
    /// `FakeFb::read_table`: page-table reads (walks, the BAR TLB, the pool's area walk).
    Tables = 2,
    /// A page entering the BAR2 mapping, loaded into the memfd.
    Bar2Load = 3,
    /// The BAR2 memfd's drift sample.
    Bar2Drift = 4,
    /// A BAR2 memfd sync writing a page the guest changed back to VRAM.
    Bar2WriteBack = 5,
    /// `FakeFb::write` without another tag: the device's data writes.
    DataWrite = 6,
}

/// Names of [`ReadWhy`] in its order.
pub const READ_WHYS: [&str; 7] = [
    "other",
    "device data",
    "page tables",
    "BAR2 page loads",
    "BAR2 drift samples",
    "BAR2 write-backs",
    "device data writes",
];

thread_local! {
    static READ_WHY: Cell<usize> = const { Cell::new(0) };
}

/// Bytes and reads of the VRAM store by [`ReadWhy`] (all devices of the process).
static READ_BYTES: [std::sync::atomic::AtomicU64; 7] = [const { std::sync::atomic::AtomicU64::new(0) }; 7];
static READ_COUNT: [std::sync::atomic::AtomicU64; 7] = [const { std::sync::atomic::AtomicU64::new(0) }; 7];
/// The store's BAR1 window maps by [`ReadWhy`] of the access that needed them.
static MAP_COUNT: [std::sync::atomic::AtomicU64; 7] = [const { std::sync::atomic::AtomicU64::new(0) }; 7];

/// Restores the previous tag when dropped.
pub struct ReadWhyGuard(usize);

impl Drop for ReadWhyGuard {
    fn drop(&mut self) {
        READ_WHY.with(|w| w.set(self.0));
    }
}

impl ReadWhy {
    /// Tag the VRAM accesses of this thread until the guard is dropped.
    pub fn scope(self) -> ReadWhyGuard {
        ReadWhyGuard(READ_WHY.with(|w| w.replace(self as usize)))
    }

    /// [`Self::scope`] only where no other tag is set.
    pub fn scope_if_untagged(self) -> ReadWhyGuard {
        ReadWhyGuard(READ_WHY.with(|w| {
            let old = w.get();
            if old == ReadWhy::Other as usize {
                w.set(self as usize);
            }
            old
        }))
    }
}

/// The store's BAR1 window maps by [`ReadWhy`]: `(name, maps)`.
pub fn vram_maps_by_why() -> Vec<(&'static str, u64)> {
    use std::sync::atomic::Ordering::Relaxed;
    (0..READ_WHYS.len())
        .map(|i| (READ_WHYS[i], MAP_COUNT[i].load(Relaxed)))
        .collect()
}

/// The store's reads by [`ReadWhy`]: `(name, reads, bytes)`.
pub fn vram_reads_by_why() -> Vec<(&'static str, u64, u64)> {
    use std::sync::atomic::Ordering::Relaxed;
    (0..READ_WHYS.len())
        .map(|i| (READ_WHYS[i], READ_COUNT[i].load(Relaxed), READ_BYTES[i].load(Relaxed)))
        .collect()
}

/// Add `n` bytes at `t` to the pieces of a range: to the last one when `t` is the FB behind it.
fn push_run(out: &mut Vec<(Target, usize)>, t: Target, n: u64) {
    if let (Some((Target::Fb(a), l)), Target::Fb(b)) = (out.last_mut(), t) {
        if *a + *l as u64 == b {
            *l += n as usize;
            return;
        }
    }
    out.push((t, n as usize));
}

/// The page of `page_at` for every 4 KiB page of `[from, to)`, as pieces.
fn push_pages(out: &mut Vec<(Target, usize)>, from: u64, to: u64, page_at: impl Fn(u64) -> Target) {
    let mut a = from;
    while a < to {
        let n = (0x1000 - (a & 0xFFF)).min(to - a);
        push_run(out, offset(page_at(a), a & 0xFFF), n);
        a += n;
    }
}

fn offset(t: Target, off: u64) -> Target {
    match t {
        Target::Fb(pa) => Target::Fb(pa + off),
        Target::Sys(pa) => Target::Sys(pa + off),
        other => other,
    }
}

/// The pages of a set inside `[first, last]`, by the shorter way: through the range (`has`) or
/// through the set of `len` pages (`keys`).
pub fn pages_in(first: u64, last: u64, len: usize, has: impl Fn(u64) -> bool, keys: impl Iterator<Item = u64>) -> Vec<u64> {
    if last.saturating_sub(first) < len as u64 {
        (first..=last).filter(|p| has(*p)).collect()
    } else {
        keys.filter(|p| (first..=last).contains(p)).collect()
    }
}

/// The software executor's translation cache (llm/design/vfio/execution.md §9.7): per root and
/// 2 MiB unit the targets, filled by [`FakeFb::translate_pages`] from walks that read
/// only VRAM tables the device tracks, with the table pages recorded. A write to a recorded
/// page flushes its root (the BAR TLB's three hooks), and so does every MMU invalidate and every
/// `MEM_OP` TLB invalidate that names the root: the card lets an engine use cached translations
/// until the next invalidate of their page directory, and a guest that changes a PTE invalidates
/// before an engine uses it, so writers the device cannot see (the BAR1 pool) are covered too. A
/// walk through a sysmem table, a pooled or a private table page is not cached.
#[derive(Default)]
pub struct ExecTlb {
    roots: PageMap<RootTlb>,
    /// What the units of all roots take ([`EXEC_TLB_MAX`]).
    slots: usize,
    /// Pages found here, units walked, roots flushed.
    pub hits: u64,
    pub misses: u64,
    pub flushes: u64,
}

#[derive(Default)]
struct RootTlb {
    units: PageMap<TlbUnit>,
    /// Per unit the 64 KiB pages walked that are of a compressible kind ([`packed`]).
    packed: PageMap<u32>,
    /// The table pages its walks read.
    pages: PageSet,
}

enum TlbUnit {
    /// One 2 MiB page.
    Whole(Target),
    /// The 4 KiB pages walked so far.
    Pages(Box<[Option<Target>; 512]>),
}

/// The 4 KiB pages (a 2 MiB page counts as one) the executor TLB holds at most before it starts
/// over.
const EXEC_TLB_MAX: usize = 1 << 18;

impl ExecTlb {
    fn flush(&mut self) {
        self.flushes += self.roots.len() as u64;
        self.roots.clear();
        self.slots = 0;
    }

    fn flush_root(&mut self, root: u64) {
        if let Some(r) = self.roots.remove(&root) {
            self.slots -= r.units.values().map(TlbUnit::slots).sum::<usize>();
            self.flushes += 1;
        }
    }

    /// Flush the roots whose table pages `hit` names.
    fn flush_if(&mut self, hit: impl Fn(&PageSet) -> bool) {
        let gone: Vec<u64> = self.roots.iter().filter(|(_, r)| hit(&r.pages)).map(|(k, _)| *k).collect();
        for r in gone {
            self.flush_root(r);
        }
    }

    /// The pieces of `[from, to)`, inside one unit, when every page of it is cached.
    fn lookup(&mut self, root: u64, from: u64, to: u64, out: &mut Vec<(Target, usize)>) -> bool {
        let at = |a: u64| (a >> 12 & 0x1FF) as usize;
        match self.roots.get(&root).and_then(|r| r.units.get(&(from >> 21))) {
            Some(TlbUnit::Whole(t)) => push_whole(out, *t, from, to),
            Some(TlbUnit::Pages(p)) if p[at(from)..=at(to - 1)].iter().all(Option::is_some) => {
                push_pages(out, from, to, |a| p[at(a)].expect("checked"));
            }
            _ => {
                self.misses += 1;
                return false;
            }
        }
        self.hits += ((to - 1) >> 12) - (from >> 12) + 1;
        true
    }

    /// Where `va` is, when its page is cached and maps memory.
    fn page(&mut self, root: u64, va: u64) -> Option<Target> {
        let t = match self.roots.get(&root)?.units.get(&(va >> 21))? {
            TlbUnit::Whole(t) => offset(*t, va & 0x1F_FFFF),
            TlbUnit::Pages(p) => offset(p[(va >> 12 & 0x1FF) as usize]?, va & 0xFFF),
        };
        matches!(t, Target::Fb(_) | Target::Sys(_)).then(|| self.hits += 1)?;
        Some(t)
    }

    /// Whether the page of `va` is of a compressible kind, when it is cached.
    fn packed(&self, root: u64, va: u64) -> Option<bool> {
        let r = self.roots.get(&root)?;
        let cached = match r.units.get(&(va >> 21))? {
            TlbUnit::Whole(_) => true,
            TlbUnit::Pages(p) => p[(va >> 12 & 0x1FF) as usize].is_some(),
        };
        cached.then(|| r.packed.get(&(va >> 21)).is_some_and(|m| m >> (va >> 16 & 0x1F) & 1 == 1))
    }

    /// Keep what a walk through the table pages `tables` found: the whole unit of `from`, or
    /// the target of each 4 KiB page from `from` on. `(walked, packed)`: the unit's 64 KiB pages
    /// it saw, and those of a compressible kind.
    fn insert(&mut self, root: u64, from: u64, found: Result<Target, &[Target]>, (walked, packed): (u32, u32), tables: &[Target]) {
        let need = if found.is_ok() { 1 } else { 512 };
        if self.slots + need > EXEC_TLB_MAX {
            self.flush();
        }
        let r = self.roots.entry(root).or_default();
        r.pages.extend(tables.iter().filter_map(|t| match t {
            Target::Fb(pa) => Some(pa >> 12),
            _ => None,
        }));
        if packed != 0 || r.packed.contains_key(&(from >> 21)) {
            let m = r.packed.entry(from >> 21).or_insert(0);
            *m = *m & !walked | packed;
        }
        let old = match found {
            Ok(t) => r.units.insert(from >> 21, TlbUnit::Whole(t)).map_or(0, |u| u.slots()),
            Err(ts) => {
                let unit = r.units.entry(from >> 21);
                let old = match &unit {
                    std::collections::hash_map::Entry::Occupied(o) => o.get().slots(),
                    _ => 0,
                };
                let unit = unit.or_insert_with(|| TlbUnit::Pages(Box::new([None; 512])));
                if let TlbUnit::Whole(_) = unit {
                    *unit = TlbUnit::Pages(Box::new([None; 512]));
                }
                let TlbUnit::Pages(p) = unit else { unreachable!() };
                for (slot, t) in p[(from >> 12 & 0x1FF) as usize..].iter_mut().zip(ts) {
                    if matches!(t, Target::Fb(_) | Target::Sys(_)) {
                        *slot = Some(*t);
                    }
                }
                old
            }
        };
        self.slots = self.slots + need - old;
    }
}

impl TlbUnit {
    fn slots(&self) -> usize {
        match self {
            TlbUnit::Whole(_) => 1,
            TlbUnit::Pages(_) => 512,
        }
    }
}

/// Whether a Turing PTE maps video memory with a generic compressible kind (0x08, 0x09), the
/// kinds drivers move compressed surfaces with.
fn packed(pte: u64) -> bool {
    pte & 7 == 1 && matches!(pte >> 56, 0x08 | 0x09)
}

/// `[from, to)` of a 2 MiB page at `t`. Guest RAM goes page by page: it need not be one mapping
/// here.
fn push_whole(out: &mut Vec<(Target, usize)>, t: Target, from: u64, to: u64) {
    match t {
        Target::Fb(pa) => push_run(out, Target::Fb(pa + (from & 0x1F_FFFF)), to - from),
        _ => push_pages(out, from, to, |a| offset(t, a & 0x1F_F000)),
    }
}

/// Counters of the VRAM store, for the exit summary.
#[derive(Default, Debug, Clone)]
pub struct VramStats {
    pub maps: u64,
    pub map_failures: u64,
    /// Retries of an access for which the host granted no window at all (a bounded
    /// stall, at most [`STALL_TRIES`] per access).
    pub stalls: u64,
    /// Accesses that failed closed after the bounded stall, or inside the cool-down after
    /// one (reads return all-ones, writes are dropped; no RM call in the cool-down).
    pub failed: u64,
    /// Windows held now.
    pub held: u64,
    /// Window maps the host BAR1 floor refused (no RM call; hostfloor.rs).
    pub bar1_refused: u64,
    pub evictions: u64,
    /// Accesses served by a pinned window (the BAR1 pool's dma-buf mapping), no LRU.
    pub pinned: u64,
    /// The BAR2 memfd's own windows: maps, evictions among them, maps the host refused
    /// (the BAR1 floor), accesses sent to the data windows in the back-off after one, and
    /// accesses served (any caller's).
    pub bar2_maps: u64,
    pub bar2_evictions: u64,
    pub bar2_refused: u64,
    pub bar2_backoff: u64,
    pub bar2_served: u64,
    pub bar2_held: u64,
    pub reads: u64,
    pub writes: u64,
    pub bytes_read: u64,
    pub bytes_written: u64,
}

struct Slot {
    win: Box<dyn WindowBacking>,
    last_use: u64,
}

/// The reserved host VRAM as the FB backing (E5b part 2, option C): every guest FB
/// access inside the reservation goes to the real VRAM through a BAR1 window of the
/// reservation, so the GPFIFO/USERD pages, page tables and context buffers the guest
/// writes are where the physical GPU reads them. Windows (64 MiB by default, smaller
/// when BAR1 has no room) are mapped on demand and kept LRU. Addresses outside the
/// reservation (the fake WPR above it) fall back to host RAM and are counted by
/// [`FakeFb`] as before.
pub struct VramStore {
    src: RefCell<Box<dyn WindowSource>>,
    base: u64,
    end: u64,
    windows: RefCell<Vec<Slot>>,
    /// Windows mapped for good (never evicted, not counted against the budget): the
    /// BAR1 pool's dma-buf mapping (llm/design/vfio/bar1-pool.md §12).
    pinned: Vec<Box<dyn WindowBacking>>,
    /// The first of them that outlive a reset (the BAR1 pool's); the others are the display's.
    kept: usize,
    tick: Cell<u64>,
    max_windows: usize,
    window_len: Cell<usize>,
    /// Stalls per access before it fails closed ([`STALL_TRIES`]; tests lower it).
    stall_limit: Cell<u64>,
    /// No window map is tried before this instant (set when an access failed closed).
    cooldown_until: Cell<Option<std::time::Instant>>,
    /// When the last failure line was written.
    last_line: Cell<Option<std::time::Instant>>,
    outside: RefCell<HostRamStore>,
    stats: RefCell<VramStats>,
    /// A store went through a window since the last flush (launch.rs `flush_needed`).
    dirty: Cell<bool>,
    /// A store may still be in the CPU's write-combining buffers ([`FbStore::post`]).
    posted: Cell<bool>,
    /// The side windows ([`BAR2_WINDOWS`] of [`BAR2_WINDOW`], LRU among themselves): the
    /// BAR2 memfd's write-backs, page loads and drift samples and the walks' page-table
    /// reads map here, so the few scattered pages they touch neither evict the data windows
    /// nor wait for a 32 MiB map (Windows C81: 21698 of 42854 data-window remaps were
    /// page-table reads). Every access looks here first.
    bar2: RefCell<Vec<Slot>>,
    bar2_max: usize,
    /// No BAR2 window is mapped before this instant (the host BAR1 floor refused one): the
    /// BAR2 accesses take the data windows meanwhile, as before these windows.
    bar2_off_until: Cell<Option<std::time::Instant>>,
    bar2_last_line: Cell<Option<std::time::Instant>>,
}

/// The side windows ([`VramStore`]): 4 of 2 MiB, 8 MiB of host BAR1 beside the data
/// windows, admitted by the host BAR1 floor like every window.
pub const BAR2_WINDOWS: usize = 4;
pub const BAR2_WINDOW: usize = 2 << 20;
/// After the floor refused a BAR2 window, the BAR2 accesses use the data windows for this
/// long before a BAR2 window is asked for again.
pub const BAR2_WINDOW_BACKOFF: std::time::Duration = std::time::Duration::from_secs(1);

/// The windows: 8 of 4 MiB. BAR1 is a shared host resource (256 MiB on this card, no
/// resizable BAR): the desktop's own mappings, every device's windows and every BAR1 pool
/// come out of it (P20, llm/design/vfio/parallel.md §2; three devices at 3 x 64 MiB exhausted
/// it), so the budget stays at the 32 MiB of the 2 x 16 MiB used until 2026-12-23.
///
/// The number counts, not the size: the paging channel of the Windows driver writes a few
/// bytes each to its page tables, an instance block and the buffer it clears, in turn. With
/// two windows one write in four mapped one while an encoder starts, 0.6 ms of host RM calls
/// under the device lock: 38,760 maps in a run of Steel Nomad and Time Spy. A recorded
/// desktop session needs 2,175 maps with 2 x 16 MiB, 36 with three such windows, and 6 with
/// 8 x 4 MiB.
pub const VRAM_WINDOW: usize = 4 << 20;
/// Windows held at once by a guest FB of 2 GiB or more.
pub const VRAM_WINDOWS: usize = 8;
/// One window at a time that clears the slice (hostmem.rs `clear_slice`).
pub const CLEAR_WINDOW: usize = 16 << 20;
/// Stalls (1 ms apart, one window map each) of an access for which the host grants no
/// window at all, before the access fails closed.
pub const STALL_TRIES: u64 = 3;
/// After an access failed closed, no window map is tried for this long: a host whose
/// BAR1 is exhausted sees at most one refused map per cool-down from this device, not
/// one per millisecond (2026-09-25: `dmaAllocMapping_GM107: can't alloc VA space` bursts).
pub const WINDOW_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(1);

/// The BAR1 budget of a device with `fb` bytes of VRAM: (window bytes, windows). One window
/// per 256 MiB, at least two: small VMs take a small part of the shared BAR1, so that as many
/// fit as their VRAM allows.
pub fn bar1_budget(fb: u64) -> (usize, usize) {
    (VRAM_WINDOW, ((fb >> 28) as usize).clamp(2, VRAM_WINDOWS))
}

/// The side windows of a device with `fb` bytes of VRAM.
fn side_windows(fb: u64) -> usize {
    BAR2_WINDOWS.min(bar1_budget(fb).1)
}

/// The host BAR1 all windows of such a device take ([`FbStore::hold_windows`]).
pub fn bar1_windows(fb: u64) -> u64 {
    let (len, n) = bar1_budget(fb);
    (len * n + BAR2_WINDOW * side_windows(fb)) as u64
}

impl VramStore {
    pub fn new(src: Box<dyn WindowSource>, base: u64, end: u64) -> Self {
        let (len, n) = bar1_budget(end - base);
        let mut s = Self::with_budget(src, base, end, len, n);
        s.bar2_max = side_windows(end - base);
        s
    }

    /// A store holding at most `max_windows` BAR1 windows of `window_len` bytes.
    pub fn with_budget(
        src: Box<dyn WindowSource>,
        base: u64,
        end: u64,
        window_len: usize,
        max_windows: usize,
    ) -> Self {
        VramStore {
            src: RefCell::new(src),
            base,
            end,
            windows: RefCell::new(Vec::new()),
            pinned: Vec::new(),
            kept: 0,
            tick: Cell::new(0),
            max_windows,
            window_len: Cell::new(window_len),
            stall_limit: Cell::new(STALL_TRIES),
            cooldown_until: Cell::new(None),
            last_line: Cell::new(None),
            outside: RefCell::new(HostRamStore::default()),
            dirty: Cell::new(true),
            posted: Cell::new(false),
            stats: RefCell::new(VramStats::default()),
            bar2: RefCell::new(Vec::new()),
            bar2_max: BAR2_WINDOWS,
            bar2_off_until: Cell::new(None),
            bar2_last_line: Cell::new(None),
        }
    }

    /// Whether this thread's access maps a side window ([`ReadWhy`]): the BAR2 memfd's
    /// write-back, page load or drift sample, or a walk's page-table read.
    fn bar2_access() -> bool {
        let why = READ_WHY.with(|w| w.get());
        why == ReadWhy::Bar2WriteBack as usize
            || why == ReadWhy::Bar2Load as usize
            || why == ReadWhy::Bar2Drift as usize
            || why == ReadWhy::Tables as usize
    }

    /// The BAR2 window holding reservation offset `off`, if one does.
    fn bar2_holding(&self, off: u64) -> Option<usize> {
        let mut ws = self.bar2.borrow_mut();
        let i = ws
            .iter()
            .position(|s| off >= s.win.offset() && off < s.win.offset() + s.win.len() as u64)?;
        let tick = self.tick.get() + 1;
        self.tick.set(tick);
        ws[i].last_use = tick;
        Some(i)
    }

    /// A BAR2 window for `off`, mapped now (the least recently used BAR2 window goes first
    /// at the budget). `None` when the host refused it: the access takes the data windows,
    /// and no BAR2 window is asked for within [`BAR2_WINDOW_BACKOFF`].
    fn bar2_map(&self, off: u64) -> Option<usize> {
        if self.bar2_max == 0 {
            return None;
        }
        let now = std::time::Instant::now();
        if self.bar2_off_until.get().is_some_and(|t| now < t) {
            self.stats.borrow_mut().bar2_backoff += 1;
            return None;
        }
        if self.bar2.borrow().len() >= self.bar2_max {
            let mut ws = self.bar2.borrow_mut();
            let (i, _) = ws.iter().enumerate().min_by_key(|(_, s)| s.last_use)?;
            ws[i].win.flush();
            let len = ws[i].win.len();
            ws.remove(i);
            drop(ws);
            self.stats.borrow_mut().bar2_evictions += 1;
            self.src.borrow_mut().released(len);
        }
        let len = BAR2_WINDOW.min((self.end - self.base) as usize);
        let start = off & !(len as u64 - 1);
        let len = (len as u64).min(self.end - self.base - start) as usize;
        let why = READ_WHY.with(|w| w.get());
        match self.src.borrow_mut().map(start, len) {
            Ok(w) => {
                self.stats.borrow_mut().bar2_maps += 1;
                MAP_COUNT[why].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                // Another window may map the same VRAM with stores still in the CPU's
                // write-combining buffers: drain them before this one is used.
                self.fence();
                let tick = self.tick.get() + 1;
                self.tick.set(tick);
                let mut ws = self.bar2.borrow_mut();
                ws.push(Slot { win: w, last_use: tick });
                Some(ws.len() - 1)
            }
            Err(st) => {
                self.bar2_off_until.set(Some(now + BAR2_WINDOW_BACKOFF));
                let n = {
                    let mut s = self.stats.borrow_mut();
                    s.bar2_refused += 1;
                    s.bar2_refused
                };
                if self
                    .bar2_last_line
                    .get()
                    .is_none_or(|t| now.saturating_duration_since(t) >= std::time::Duration::from_secs(10))
                {
                    self.bar2_last_line.set(Some(now));
                    eprintln!(
                        "vfio-user-nvgpu: fb: the host refused a BAR2 window of {} KiB (status {st:#x}, {n} refusal(s) so far; the host BAR1 floor, hostfloor.rs): the BAR2 memfd's accesses use the data windows for {} ms",
                        len >> 10,
                        BAR2_WINDOW_BACKOFF.as_millis()
                    );
                }
                None
            }
        }
    }

    /// Drain the CPU's write-combining buffers (a store fence): stores through one window
    /// reach VRAM before an access through another mapping of the same memory.
    fn fence(&self) {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: sfence has no operands.
        unsafe {
            std::arch::x86_64::_mm_sfence();
        }
    }

    pub fn stats(&self) -> VramStats {
        let mut s = self.stats.borrow().clone();
        s.held = self.windows.borrow().len() as u64;
        s.bar2_held = self.bar2.borrow().len() as u64;
        s.bar1_refused = self.src.borrow().bar1_refused();
        s
    }

    /// Give back the least recently used window: its write-combining buffers are drained
    /// to VRAM first (an evicted window may hold guest writes the GPU has not read yet,
    /// the coordinator's flush-rule extension, exec-formats.md §3), then it is unmapped and
    /// its host BAR1 credited. False when no window is held.
    fn evict_lru(&self) -> bool {
        let mut ws = self.windows.borrow_mut();
        let Some((i, _)) = ws.iter().enumerate().min_by_key(|(_, s)| s.last_use) else {
            return false;
        };
        ws[i].win.flush();
        let len = ws[i].win.len();
        ws.remove(i);
        drop(ws);
        self.stats.borrow_mut().evictions += 1;
        self.src.borrow_mut().released(len);
        true
    }

    /// Map every window of the budget, so that the host's free BAR1 shows what this device
    /// takes and the next one is refused at its start, not a running one later.
    fn hold_all(&self) -> Result<(), String> {
        let size = self.end - self.base;
        let (len, n) = (self.window_len.get() as u64, self.max_windows as u64);
        let held = (0..n.min(size / len)).all(|i| self.window_for(i * len).is_some())
            && self.window_len.get() as u64 == len
            && (0..self.bar2_max as u64).all(|i| self.bar2_map(i * BAR2_WINDOW as u64).is_some());
        held.then_some(()).ok_or_else(|| {
            format!("the host refused a BAR1 window ({n} of {} MiB and {} of 2 MiB needed)", len >> 20, self.bar2_max)
        })
    }

    pub fn windows_held(&self) -> Vec<(u64, usize)> {
        self.windows
            .borrow()
            .iter()
            .map(|s| (s.win.offset(), s.win.len()))
            .collect()
    }

    /// The window holding reservation offset `off`, mapped if need be (LRU eviction);
    /// its index in `windows`. `None` when the host refused every window size for
    /// [`STALL_TRIES`] stalls, or inside the cool-down after such a refusal: the access
    /// fails closed.
    fn window_for(&self, off: u64) -> Option<usize> {
        let tick = self.tick.get() + 1;
        self.tick.set(tick);
        {
            let mut ws = self.windows.borrow_mut();
            if let Some(i) = ws
                .iter()
                .position(|s| off >= s.win.offset() && off < s.win.offset() + s.win.len() as u64)
            {
                ws[i].last_use = tick;
                return Some(i);
            }
        }
        // Inside the cool-down of an earlier failure: fail at once, no RM call.
        if let Some(until) = self.cooldown_until.get() {
            if std::time::Instant::now() < until {
                self.stats.borrow_mut().failed += 1;
                return None;
            }
            self.cooldown_until.set(None);
        }
        // Not mapped: try the current window size, halving on refusal down to 2 MiB.
        let mut stalled = 0u64;
        loop {
            // At the budget, the least recently used window goes BEFORE the new one is
            // mapped: mapping first held one window more than the budget for the moment of
            // every switch (2026-09-25: 348k switches in a game session, each a 32 MiB
            // BAR1 peak above the device's 128 MiB of pool and windows).
            if self.windows.borrow().len() >= self.max_windows {
                self.evict_lru();
            }
            let wlen = self.window_len.get();
            let start = off & !(wlen as u64 - 1);
            let len = (wlen as u64).min(self.end - self.base - start) as usize;
            let r = self.src.borrow_mut().map(start, len);
            let mut st = self.stats.borrow_mut();
            match r {
                Ok(w) => {
                    st.maps += 1;
                    drop(st);
                    let why = READ_WHY.with(|w| w.get());
                    MAP_COUNT[why].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let mut ws = self.windows.borrow_mut();
                    ws.push(Slot {
                        win: w,
                        last_use: tick,
                    });
                    return Some(ws.len() - 1);
                }
                Err(_) => {
                    st.map_failures += 1;
                    drop(st);
                    // BAR1 is shared with the host desktop and the other devices: give
                    // back our own least recently used window and retry at this size
                    // before asking for a smaller one, so a device never grows its BAR1
                    // share under pressure and never loops on refused maps (P20: two
                    // devices at 3 x 64 MiB drove the host into ~690k refused BAR1 maps).
                    if self.evict_lru() {
                        continue;
                    }
                    if wlen <= 2 << 20 {
                        // No window at all, not even 2 MiB: stall the access a few times
                        // (another device may give its window back), then fail closed and
                        // cool down: the host is not asked again for WINDOW_COOLDOWN, so an
                        // exhausted BAR1 never sees a retry storm from this device
                        // (llm/design/vfio/host-resources.md). A failed read returns
                        // all-ones (the device-gone pattern the guest driver checks for),
                        // a failed write is dropped; both are counted and logged.
                        if stalled < self.stall_limit.get() {
                            stalled += 1;
                            self.stats.borrow_mut().stalls += 1;
                            std::thread::sleep(std::time::Duration::from_millis(1));
                            continue;
                        }
                        let now = std::time::Instant::now();
                        self.cooldown_until.set(Some(now + WINDOW_COOLDOWN));
                        let mut st = self.stats.borrow_mut();
                        st.failed += 1;
                        let (n, refused) = (st.failed, st.map_failures);
                        drop(st);
                        if self
                            .last_line
                            .get()
                            .is_none_or(|t| now.saturating_duration_since(t) >= std::time::Duration::from_secs(10))
                        {
                            self.last_line.set(Some(now));
                            eprintln!(
                                "vfio-user-nvgpu: ERROR: fb: no BAR1 window of the reservation can be mapped (offset {off:#x}, {refused} refused map(s)); the access fails closed (reads all-ones, writes dropped; {n} failed access(es) so far) and no map is tried for {} ms [host protection]",
                                WINDOW_COOLDOWN.as_millis()
                            );
                        }
                        return None;
                    }
                    self.window_len.set(wlen / 2);
                }
            }
        }
    }

    /// Split `[pa, pa + len)` into pieces inside one window each (or outside the
    /// reservation) and apply `f(piece, fb_address, piece_len, done)`.
    fn pieces(&self, pa: u64, len: usize, mut f: impl FnMut(Piece, u64, usize, usize)) {
        let mut done = 0usize;
        while done < len {
            let a = pa + done as u64;
            if a < self.base || a >= self.end {
                let stop = if a < self.base {
                    (self.base - a).min((len - done) as u64) as usize
                } else {
                    len - done
                };
                f(Piece::Outside, a, stop, done);
                done += stop;
                continue;
            }
            let off = a - self.base;
            if let Some((i, w)) = self
                .pinned
                .iter()
                .enumerate()
                .find(|(_, w)| off >= w.offset() && off < w.offset() + w.len() as u64)
            {
                let n = ((w.offset() + w.len() as u64 - off).min((len - done) as u64)) as usize;
                self.stats.borrow_mut().pinned += 1;
                f(Piece::Pinned(i), a, n, done);
                done += n;
                continue;
            }
            // The BAR2 memfd's windows first, for every caller: a page is served by the
            // window that holds it; a BAR2 access that no window holds maps a BAR2 window.
            let bar2 = self.bar2_holding(off).or_else(|| {
                let data_holds = self.windows.borrow().iter().any(|s| {
                    off >= s.win.offset() && off < s.win.offset() + s.win.len() as u64
                });
                (!data_holds && Self::bar2_access())
                    .then(|| self.bar2_map(off))
                    .flatten()
            });
            if let Some(i) = bar2 {
                let end = {
                    let ws = self.bar2.borrow();
                    ws[i].win.offset() + ws[i].win.len() as u64
                };
                let mut n = (end - off).min((len - done) as u64).min(self.end - a);
                if let Some(next) = self
                    .pinned
                    .iter()
                    .filter(|w| w.offset() > off)
                    .map(|w| w.offset() - off)
                    .min()
                {
                    n = n.min(next);
                }
                self.stats.borrow_mut().bar2_served += 1;
                f(Piece::Bar2(i), a, n as usize, done);
                done += n as usize;
                continue;
            }
            // `window_for` may halve `window_len` before it returns a mapping. Size the
            // piece from that mapping, rather than from the size with which the lookup
            // began. Cached mappings can likewise be larger than the current adaptive
            // size, so their own end remains the authoritative boundary.
            let (piece, available) = match self.window_for(off) {
                Some(i) => {
                    let ws = self.windows.borrow();
                    let w = &ws[i].win;
                    let end = w
                        .offset()
                        .checked_add(w.len() as u64)
                        .expect("mapped VRAM window end overflowed");
                    assert!(
                        off >= w.offset() && off < end,
                        "mapped VRAM window does not cover requested offset {off:#x}"
                    );
                    (Piece::Window(i), end - off)
                }
                // A failed map can consume the rest of this unpinned reservation range
                // in one fail-closed piece. In particular, it must still make progress
                // after the adaptive lookup has exhausted every window size.
                None => (Piece::Unmapped, self.end - a),
            };
            let mut n = available.min((len - done) as u64).min(self.end - a);
            // A window piece never runs into a pinned range (served by the pinned window).
            if let Some(next) = self
                .pinned
                .iter()
                .filter(|w| w.offset() > off)
                .map(|w| w.offset() - off)
                .min()
            {
                n = n.min(next);
            }
            // `a` is inside a non-empty remaining reservation range, and a returned
            // window covers `off`, so every bound above is positive.
            assert!(n > 0, "VRAM piece construction made no progress at {a:#x}");
            let n = n as usize;
            f(piece, a, n, done);
            done += n;
        }
    }
}

/// Where one piece of an FB access lands.
#[derive(Clone, Copy)]
enum Piece {
    /// Inside the reservation, in the window at this index.
    Window(usize),
    /// Inside the reservation, in the pinned window at this index.
    Pinned(usize),
    /// Inside the reservation, in the BAR2 memfd's window at this index.
    Bar2(usize),
    /// Inside the reservation, but the host granted no window.
    Unmapped,
    /// Outside the reservation: host RAM.
    Outside,
}

impl FbStore for VramStore {
    fn hold_windows(&self) -> Result<(), String> {
        self.hold_all()
    }

    fn window_ready(&self, pa: u64, len: usize) -> bool {
        let Some(off) = pa.checked_sub(self.base).filter(|_| pa < self.end) else { return true };
        let holds = |w: &dyn WindowBacking| off >= w.offset() && off + len as u64 <= w.offset() + w.len() as u64;
        self.windows.borrow().iter().chain(self.bar2.borrow().iter()).any(|s| holds(&*s.win))
            || self.pinned.iter().any(|w| holds(&**w))
    }

    fn read(&self, pa: u64, buf: &mut [u8]) {
        {
            use std::sync::atomic::Ordering::Relaxed;
            let why = READ_WHY.with(|w| w.get());
            READ_COUNT[why].fetch_add(1, Relaxed);
            READ_BYTES[why].fetch_add(buf.len() as u64, Relaxed);
        }
        {
            let mut st = self.stats.borrow_mut();
            st.reads += 1;
            st.bytes_read += buf.len() as u64;
        }
        if self.posted.replace(false) {
            self.fence();
        }
        let len = buf.len();
        self.pieces(pa, len, |w, a, n, done| match w {
            Piece::Window(i) => self.windows.borrow()[i]
                .win
                .read(a - self.base, &mut buf[done..done + n]),
            Piece::Pinned(i) => self.pinned[i].read(a - self.base, &mut buf[done..done + n]),
            Piece::Bar2(i) => self.bar2.borrow()[i]
                .win
                .read(a - self.base, &mut buf[done..done + n]),
            Piece::Outside => self.outside.borrow().read(a, &mut buf[done..done + n]),
            Piece::Unmapped => buf[done..done + n].fill(0xFF),
        });
    }

    /// The words of one window are read right behind each other.
    fn read_dwords(&self, pas: &[u64], out: &mut [u32]) {
        if self.posted.replace(false) {
            self.fence();
        }
        let mut left: Vec<usize> = (0..pas.len()).collect();
        let (mut offs, mut words) = (Vec::with_capacity(pas.len()), vec![0u32; pas.len()]);
        while let Some(&first) = left.first() {
            let inside = |pa: u64| pa >= self.base && pa.checked_add(4).is_some_and(|e| e <= self.end);
            let within = |w: &dyn WindowBacking, pa: u64| {
                let o = pa.wrapping_sub(self.base);
                inside(pa) && o >= w.offset() && o + 4 <= w.offset() + w.len() as u64
            };
            let pinned = self.pinned.iter().find(|w| within(&***w, pas[first]));
            let mapped = match pinned {
                None if inside(pas[first]) => self.window_for(pas[first] - self.base),
                _ => None,
            };
            let ws = self.windows.borrow();
            let Some(w) = pinned.map(|w| &**w).or(mapped.map(|i| &*ws[i].win)).filter(|w| within(*w, pas[first])) else {
                drop(ws);
                let mut b = [0u8; 4];
                self.read(pas[first], &mut b);
                out[first] = u32::from_le_bytes(b);
                left.remove(0);
                continue;
            };
            offs.clear();
            let (here, others): (Vec<usize>, Vec<usize>) = left.iter().partition(|&&i| within(w, pas[i]));
            offs.extend(here.iter().map(|&i| pas[i] - self.base));
            w.read_dwords(&offs, &mut words[..here.len()]);
            for (&i, d) in here.iter().zip(&words) {
                out[i] = *d;
            }
            use std::sync::atomic::Ordering::Relaxed;
            let why = READ_WHY.with(|w| w.get());
            READ_COUNT[why].fetch_add(1, Relaxed);
            READ_BYTES[why].fetch_add(4 * here.len() as u64, Relaxed);
            let mut st = self.stats.borrow_mut();
            st.reads += 1;
            st.pinned += u64::from(pinned.is_some());
            st.bytes_read += 4 * here.len() as u64;
            left = others;
        }
    }

    fn write(&mut self, pa: u64, data: &[u8]) {
        {
            let mut st = self.stats.borrow_mut();
            st.writes += 1;
            st.bytes_written += data.len() as u64;
        }
        self.dirty.set(true);
        let len = data.len();
        self.pieces(pa, len, |w, a, n, done| match w {
            Piece::Window(i) => self.windows.borrow()[i]
                .win
                .write(a - self.base, &data[done..done + n]),
            Piece::Pinned(i) => self.pinned[i].write(a - self.base, &data[done..done + n]),
            Piece::Bar2(i) => self.bar2.borrow()[i]
                .win
                .write(a - self.base, &data[done..done + n]),
            Piece::Outside => self.outside.borrow_mut().write(a, &data[done..done + n]),
            Piece::Unmapped => {}
        });
    }

    fn post(&mut self, pa: u64, data: &[u8]) {
        {
            let mut st = self.stats.borrow_mut();
            st.writes += 1;
            st.bytes_written += data.len() as u64;
        }
        self.dirty.set(true);
        self.posted.set(true);
        self.pieces(pa, data.len(), |w, a, n, done| {
            let (off, data) = (a.wrapping_sub(self.base), &data[done..done + n]);
            match w {
                Piece::Window(i) => self.windows.borrow()[i].win.post(off, data),
                Piece::Pinned(i) => self.pinned[i].post(off, data),
                Piece::Bar2(i) => self.bar2.borrow()[i].win.post(off, data),
                Piece::Outside => self.outside.borrow_mut().write(a, data),
                Piece::Unmapped => {}
            }
        });
    }

    /// The window is looked up and read back once per piece, not once per run.
    fn write_masked(&mut self, pa: u64, data: &[u8], mask: &[bool]) {
        {
            let mut st = self.stats.borrow_mut();
            st.writes += 1;
            st.bytes_written += mask.iter().filter(|m| **m).count() as u64;
        }
        self.dirty.set(true);
        self.pieces(pa, data.len(), |w, a, n, done| {
            let (data, mask) = (&data[done..done + n], &mask[done..done + n]);
            match w {
                Piece::Window(i) => self.windows.borrow()[i].win.write_masked(a - self.base, data, mask),
                Piece::Pinned(i) => self.pinned[i].write_masked(a - self.base, data, mask),
                Piece::Bar2(i) => self.bar2.borrow()[i].win.write_masked(a - self.base, data, mask),
                Piece::Outside => self.outside.borrow_mut().write_masked(a, data, mask),
                Piece::Unmapped => {}
            }
        });
    }

    fn pages_touched(&self) -> usize {
        self.outside.borrow().pages_touched()
    }

    fn vram_stats(&self) -> Option<VramStats> {
        Some(self.stats())
    }

    fn flush(&self) {
        if !crate::launch::flush_needed(self.dirty.get()) {
            return;
        }
        // The windows are parts of one BAR: the fence empties the CPU's buffers of them all, and
        // one read, a bus round trip, follows every store to the card.
        let (data, side) = (self.windows.borrow(), self.bar2.borrow());
        let any = data.iter().chain(side.iter()).map(|s| &s.win).chain(&self.pinned).next();
        if let Some(w) = any {
            w.flush();
        }
        self.dirty.set(false);
        self.posted.set(false);
    }

    fn owes(&self) -> bool {
        self.dirty.get()
    }

    fn order(&self, owed: bool) {
        // SAFETY: SSE is part of x86-64, and sfence has no operands.
        #[allow(unused_unsafe)]
        unsafe {
            std::arch::x86_64::_mm_sfence()
        }
        self.posted.set(false);
        self.dirty.set(owed);
    }

    fn shutdown(&mut self) {
        // The LRU windows carry RM_UNMAP_MEMORY cookies. They must go while the root
        // client and reservation still exist; dropping them with the rest of the device
        // after HostMemory::shutdown only produces stale-client unmap failures.
        let windows = self.windows.get_mut();
        for slot in windows.drain(..).chain(self.bar2.get_mut().drain(..)) {
            slot.win.flush();
            let len = slot.win.len();
            drop(slot);
            self.src.get_mut().released(len);
        }
        // The BAR1 pool's pinned dma-buf mapping has no RM_UNMAP_MEMORY, but it too must
        // stop retaining its mapping FD before the reservation/client teardown.
        for w in &self.pinned {
            w.flush();
        }
        self.pinned.clear();
    }

    /// The windows stay: a share given back could be gone to another device.
    fn outlives_reset(&self) -> bool {
        true
    }

    fn after_reset(&mut self) {
        // The slice is cleared next: no store of the old guest may arrive after that.
        for w in self.windows.get_mut().iter().chain(self.bar2.get_mut().iter()) {
            w.win.flush();
        }
        for w in &self.pinned {
            w.flush();
        }
        for w in self.pinned.drain(self.kept..) {
            self.src.get_mut().released(w.len());
        }
        self.outside = Default::default();
        self.cooldown_until.set(None);
        self.bar2_off_until.set(None);
        self.dirty.set(true);
    }

    fn pin_window(&mut self, w: Box<dyn WindowBacking>) -> bool {
        self.pinned.insert(self.kept, w);
        self.kept += 1;
        true
    }

    fn share_window(&mut self, pa: u64, len: usize) -> Option<std::sync::Arc<dyn SharedWindow>> {
        let end = pa.checked_add(len as u64)?;
        if pa < self.base || end > self.end {
            return None;
        }
        let off = pa - self.base;
        // A range another pinned window serves stays with it (the BAR1 pool's mapping).
        if self
            .pinned
            .iter()
            .any(|w| w.offset() < off + len as u64 && off < w.offset() + w.len() as u64)
        {
            return None;
        }
        let w = self.src.get_mut().map_shared(off, len).ok()?;
        self.stats.get_mut().maps += 1;
        self.pinned.push(Box::new(ArcWindow(w.clone())));
        Some(w)
    }
}

/// Where the bytes of an FB page live right now ([`FakeFb::backing`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backing {
    /// The FB store: the reserved VRAM (or host RAM without a reservation).
    Store,
    /// The BAR2 memfd at this offset: the page is mapped through guest BAR2 while
    /// the memfd is on (llm/design/vfio/bar2-memfd.md), so the guest's current
    /// content is there; VRAM catches up at the next sync.
    Bar2Memfd(u64),
}

/// The memory the channels of a ring could observe behind the BAR2 memfd and the BAR1 pool's
/// replicas (the doorbell rule's set, boot.rs `BootModel::bar2_before_ring_chids`). A private
/// USERD's GPPut is sampled after the doorbell's own compare, and the guest may have written
/// between the two, so its publication compares these pages once more (mirror.rs
/// `sync_private_userd_data`).
pub struct RingScope {
    pub chids: Vec<u32>,
    /// Page keys, ascending.
    pub bar2: Vec<u64>,
    /// The replicas' area pages.
    pub replicas: Vec<u64>,
}

pub struct FakeFb {
    size: u64,
    /// What the ring in progress could observe; `None` outside one, or when the device cannot
    /// name it: then everything counts.
    ring_scope: Option<RingScope>,
    store: Box<dyn FbStore>,
    filter: Box<dyn WriteFilter>,
    /// The reservation; accesses outside it are counted in `outside`.
    bounds: Option<(u64, u64)>,
    pub outside: Outside,
    /// Distinct `(kind, comptagline)` of the vidmem PTEs the walker resolved, capped, for
    /// the comptag safety check (execution.md §7): every vidmem PTE must be kind 0x06/0x00
    /// with comptagline 0 before any mirrored execution. `(kind, comptagline) -> count`.
    pte_kinds: RefCell<std::collections::BTreeMap<(u8, u32), u64>>,
    /// The same per kind alone, complete: the map above stops at 64 different lines.
    pte_kind_totals: RefCell<std::collections::BTreeMap<u8, u64>>,
    /// The cached walk of every guest root the shadow mirrors (ptcache.rs), keyed by the
    /// root's FB address (a sysmem root with bit 63): a guest write to one of its table
    /// pages marks that page dirty, and the next update re-reads only the dirty pages.
    walks: RefCell<std::collections::BTreeMap<u64, crate::ptcache::WalkCache>>,
    /// Table pages a walk (by its key) read for the first time while they were live in BAR2. The
    /// memfd may hold what no compare has seen yet; if the guest puts the old bytes back before
    /// the next compare, that finds no change. So the next table sync has them read again.
    uncompared: RefCell<Vec<(u64, u64)>>,
    /// The live BAR2 pages among each walk's table pages, as of the walk's tables
    /// generation and the BAR2 live generation ([`Self::bar2_sync_tables`]): key, the two
    /// generations, the pages. The BAR2 walk's own under [`BAR2_WALK_KEY`].
    live_tables: RefCell<PageMap<LiveTables>>,
    /// The state trapped status reads are answered from without the device lock
    /// (fastread.rs): a write to the BAR2 flush page's FB page drops its copy.
    fast: Option<std::sync::Arc<crate::fastread::FastReads>>,
    /// The BAR2 victim cache's table epoch (bar2area.rs `Victims`). It no longer moves:
    /// a snapshot is dropped when no walk reads its page any more ([`Self::forget_victims`]),
    /// not every snapshot whenever any walk drops any page.
    table_epoch: Cell<u64>,
    /// The BAR aperture TLB (llm/design/vfio/mapping.md §3): `(root, va page) -> the page's
    /// target`, filled by the walk of a trapped BAR1/BAR2 access. Every BAR access used to
    /// walk five table levels through uncached BAR1 reads; a context creation makes about
    /// 100k of them. Flushed whole when a guest write reaches a table page any entry was
    /// walked through (`bar_tlb_pages`); `LVFIO_BAR_TLB=0` walks every access.
    bar_tlb: RefCell<HashMap<(u64, u64), Target>>,
    bar_tlb_pages: RefCell<PageSet>,
    /// The display's FB record windows granted with the BAR1 pool on
    /// ([`Self::share_record_window`]).
    record_grants: RefCell<Vec<RecordGrant>>,
    records_revoked: Cell<u64>,
    pub bar_tlb_stats: Cell<(u64, u64, u64)>,
    /// The software executor's translations ([`ExecTlb`], [`Self::translate_pages`]).
    exec_tlb: RefCell<ExecTlb>,
    /// BAR pages of a compressible kind the guest's CPU looked up: it sees them raw.
    bar_packed: Cell<u64>,
    /// The device CE has a compressible window ([`crate::devce::Window::packed`]).
    ce_packed: bool,
    /// Watched dwords: `pa -> last value written or read`, kept current by `note_write`
    /// (every guest write to VRAM passes it), so that a hot reader such as the token-less
    /// doorbell scan (channel.rs `Registry::pending`, USERD GPPut of every channel) costs a
    /// map lookup instead of an uncached BAR1 read (measured 1.6 us per read, 2.5 ms on a
    /// window miss). `watched_pages` is the page set for the fast check in `note_write`.
    watched: RefCell<PageMap<u32>>,
    watched_pages: RefCell<PageSet>,
    /// P21 design H: the BAR1 pool and its remap table, when on (bar1pool.rs). Every FB
    /// access of this model goes through [`Self::remap`].
    pool: RefCell<Option<crate::bar1pool::Bar1Pool>>,
    /// Guest BAR2 as a memfd (bar2area.rs); the FB pages mapped
    /// through BAR2 live there ([`Self::backing`]).
    bar2: Option<Box<crate::bar2area::Bar2Area>>,
    /// The device-owned host copy engine that moves the software CE's large transfers
    /// (devce.rs), when the mirror built one; shared with the mirror, which frees it.
    device_ce: Option<crate::devce::SharedEngine>,
    /// Reads whole pages into the device's RAM (pageread.rs), when the mirror built one.
    page_reader: Option<crate::pageread::SharedReader>,
    /// Drops the card's L2 lines of guest RAM; set where guest RAM is mapped GPU cacheable.
    l2_drop: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    /// The guest's page tables are in the GMMU v3 format (Hopper and Blackwell,
    /// `gmmu-v3-57bit`): the walks below hand over to [`crate::gmmu_v3`]; false keeps the
    /// v2 walker of this file.
    mmu_v3: bool,
    /// The device's private pages at the top of the reservation (devce.rs `PRIVATE_AT`:
    /// the device CE's and the invalidator's tables and rings), with host execution: a
    /// guest BAR access or BAR table there is refused ([`Self::bar_access`], the PRAMIN
    /// window in boot.rs, the BAR2 memfd), and counted.
    private: Vec<(u64, u64)>,
    /// The carve-out with the BAR roots ([`FbLayout::carve_out`]): refused to the engines as
    /// the private pages are, open to the guest's BARs and PRAMIN.
    carve_out: Option<(u64, u64)>,
    private_refused: Cell<u64>,
}

impl Default for FakeFb {
    fn default() -> Self {
        FakeFb::new(0)
    }
}

impl FakeFb {
    pub fn new(size: u64) -> Self {
        FakeFb {
            size,
            store: Box::new(HostRamStore::default()),
            filter: Box::new(NoFilter),
            bounds: None,
            outside: Outside::default(),
            pte_kinds: RefCell::new(std::collections::BTreeMap::new()),
            pte_kind_totals: RefCell::default(),
            walks: RefCell::new(std::collections::BTreeMap::new()),
            uncompared: RefCell::default(),
            live_tables: RefCell::default(),
            fast: None,
            table_epoch: Cell::new(0),
            bar_tlb: RefCell::new(HashMap::new()),
            bar_tlb_pages: RefCell::default(),
            record_grants: RefCell::new(Vec::new()),
            records_revoked: Cell::new(0),
            bar_tlb_stats: Cell::new((0, 0, 0)),
            exec_tlb: RefCell::new(ExecTlb::default()),
            bar_packed: Cell::new(0),
            ce_packed: false,
            watched: RefCell::default(),
            watched_pages: RefCell::default(),
            pool: RefCell::new(None),
            bar2: None,
            ring_scope: None,
            device_ce: None,
            page_reader: None,
            l2_drop: None,
            mmu_v3: false,
            private: Vec::new(),
            carve_out: None,
            private_refused: Cell::new(0),
        }
    }

    /// See `FakeFb::private` (`FbLayout::private_ranges`); the BAR2 memfd follows.
    pub fn set_private(&mut self, private: Vec<(u64, u64)>) {
        if let Some(a) = self.bar2.as_deref_mut() {
            a.set_private(private.clone());
        }
        self.private = private;
    }

    /// See `FakeFb::carve_out` (`FbLayout::carve_out`).
    pub fn set_carve_out(&mut self, range: Option<(u64, u64)>) {
        self.carve_out = range;
    }

    /// Whether `[pa, pa + len)` touches pages no engine access of the guest may reach: the
    /// device's private pages and the carve-out with the BAR roots.
    pub fn private_overlaps(&self, pa: u64, len: u64) -> bool {
        let end = pa.saturating_add(len.max(1));
        self.bar_private_overlaps(pa, len) || self.carve_out.is_some_and(|(b, e)| pa < e && b < end)
    }

    /// The same for a guest BAR or PRAMIN access: the private pages alone.
    pub fn bar_private_overlaps(&self, pa: u64, len: u64) -> bool {
        let end = pa.saturating_add(len.max(1));
        self.private.iter().any(|&(b, e)| pa < e && b < end)
    }

    /// [`Self::read`] at an address the guest chose: refused at the private pages.
    pub fn read_guest(&self, pa: u64, buf: &mut [u8]) -> bool {
        if self.private_overlaps(pa, buf.len() as u64) {
            self.note_private_refused();
            return false;
        }
        self.read(pa, buf)
    }

    /// The bytes of `data` that `mask` marks, written at FB `pa` for the guest as one write: the
    /// watches, caches and copies of the pages hear of it once, as after a host engine's write
    /// ([`Self::note_range_changed`]), and not once per run (a compressed surface's page-table
    /// update marks four of every eight bytes; Windows spent 177 s in such runs, 1.7 us each).
    /// False when nothing was written and the caller has to write run by run: the range leaves
    /// the FB or meets a private page, the BAR2 memfd keeps a copy, or a page has BAR1 replicas.
    pub fn write_guest_masked(&mut self, pa: u64, data: &[u8], mask: &[bool]) -> bool {
        let len = data.len() as u64;
        if len == 0
            || mask.len() != data.len()
            || pa.saturating_add(len) > self.size
            || self.private_overlaps(pa, len)
            || self.bar2.is_some()
            || self.pool.borrow().as_ref().is_some_and(|p| p.has_replica_in(pa, len))
        {
            return false;
        }
        self.check('w', pa, data.len());
        {
            let _why = ReadWhy::DataWrite.scope_if_untagged();
            let pool = self.pool.borrow();
            let store = &mut self.store;
            match pool.as_ref().map(|p| &p.table).filter(|t| !t.is_empty()) {
                None => store.write_masked(pa, data, mask),
                Some(t) => t.for_each_piece(pa, data.len(), |hpa, off, n| {
                    store.write_masked(hpa, &data[off..off + n], &mask[off..off + n])
                }),
            }
        }
        self.note_fast(pa >> 12, (pa + len - 1) >> 12);
        self.note_range_changed(pa, len);
        true
    }

    /// [`Self::write`] at an address the guest chose: refused at the private pages.
    pub fn write_guest(&mut self, pa: u64, data: &[u8]) -> bool {
        if self.private_overlaps(pa, data.len() as u64) {
            self.note_private_refused();
            return false;
        }
        self.write(pa, data)
    }

    /// [`Self::write_guest`] with [`FbStore::post`].
    pub fn post_guest(&mut self, pa: u64, data: &[u8]) -> bool {
        if self.private_overlaps(pa, data.len() as u64) {
            self.note_private_refused();
            return false;
        }
        self.post(pa, data)
    }

    /// Count a guest access refused at the private pages (returns the new count).
    pub fn note_private_refused(&self) -> u64 {
        let n = self.private_refused.get() + 1;
        self.private_refused.set(n);
        n
    }

    /// Guest accesses refused at the private pages so far.
    pub fn private_refused(&self) -> u64 {
        self.private_refused.get()
    }

    /// The device-owned host copy engine for the software CE's large transfers (devce.rs).
    pub fn device_ce(&self) -> Option<crate::devce::SharedEngine> {
        self.device_ce.clone()
    }

    /// Whether that engine reads and writes compressed memory as such.
    pub fn ce_packed(&self) -> bool {
        self.ce_packed
    }

    /// The BAR pages of a compressible kind the guest's CPU looked up.
    pub fn bar_packed(&self) -> u64 {
        self.bar_packed.get()
    }

    /// [`FbStore::hold_windows`].
    pub fn hold_windows(&self) -> Result<(), String> {
        self.store.hold_windows()
    }

    /// Whether the CPU can store `len` bytes at FB address `pa` without mapping a window first
    /// ([`FbStore::window_ready`]).
    pub fn window_ready(&self, pa: u64, len: usize) -> bool {
        self.store.window_ready(pa, len)
    }

    /// The software CE wrote guest RAM from the CPU: the card's L2 drops the lines it holds
    /// of guest RAM. Nothing to do unless `LVFIO_SYSMEM_GPU_CACHE=1`.
    pub fn drop_l2_guest_ram(&self) {
        if let Some(drop) = &self.l2_drop {
            drop();
        }
    }

    /// How [`Self::drop_l2_guest_ram`] reaches the card.
    pub fn set_l2_drop(&mut self, drop: Option<std::sync::Arc<dyn Fn() + Send + Sync>>) {
        self.l2_drop = drop;
    }

    /// Hand the software CE a device-owned copy engine (`None`: CPU only again).
    pub fn set_device_ce(&mut self, engine: Option<crate::devce::SharedEngine>) {
        self.ce_packed = engine.as_ref().is_some_and(|e| e.lock().unwrap_or_else(|e| e.into_inner()).window().packed.is_some());
        self.device_ce = engine;
    }

    /// Read whole pages with a host copy engine from now on (`None`: with the CPU again).
    pub fn set_page_reader(&mut self, reader: Option<crate::pageread::SharedReader>) {
        self.page_reader = reader;
    }

    /// Read the 4 KiB pages at the store addresses `pas` ([`Self::read_raw`]) and give each to
    /// `seen` with its index: by the copy engine where there is one, else through BAR1.
    pub(crate) fn read_pages_raw(&self, pas: &[u64], seen: &mut dyn FnMut(usize, &[u8])) {
        let mut b = [0u8; PAGE as usize];
        if let (Some(r), Some(first)) = (&self.page_reader, pas.first()) {
            // The guest's own stores through BAR1 are posted: a read behind them brings them
            // to the card before the engine looks. The device's stores may still be in a
            // write-combining buffer.
            self.store.flush();
            self.store.read(*first, &mut b[..4]);
            let mut r = r.lock().unwrap_or_else(|e| e.into_inner());
            for (k, part) in pas.chunks(crate::pageread::MAX_PAGES).enumerate() {
                let at = k * crate::pageread::MAX_PAGES;
                if !r.read(part, &mut |i, page| seen(at + i, page)) {
                    for (i, pa) in part.iter().enumerate() {
                        self.store.read(*pa, &mut b);
                        seen(at + i, &b);
                    }
                }
            }
            return;
        }
        for (i, pa) in pas.iter().enumerate() {
            self.store.read(*pa, &mut b);
            seen(i, &b);
        }
    }

    /// Where the store holds home page `x` alone: its pool page or the page itself. `None`
    /// while the BAR2 memfd holds it as well ([`Self::read_home`] puts the two together).
    pub(crate) fn home_page_raw(&self, x: u64) -> Option<u64> {
        if self.bar2.as_deref().is_some_and(|a| a.backing(x).is_some()) {
            return None;
        }
        Some(self.pool.borrow().as_ref().map_or(x, |p| p.table.translate(x)))
    }

    /// Whether `[pa, pa + len)` lives in the store at its own address, where a host engine
    /// may read or write it directly (devce.rs): inside the FB, no page of it in the BAR2
    /// memfd, none moved by the BAR1 pool.
    pub fn plain_vram(&self, pa: u64, len: u64) -> bool {
        if len == 0 || pa.checked_add(len).is_none_or(|end| end > self.size) {
            return false;
        }
        if let Some(a) = self.bar2.as_deref() {
            if a.backs_any(pa >> 12, (pa + len - 1) >> 12) {
                return false;
            }
        }
        let pool = self.pool.borrow();
        if let Some(p) = pool.as_ref().filter(|p| p.table.any_in(pa, len)) {
            let mut moved = false;
            let mut retired = false;
            p.table.for_each_piece(pa, len as usize, |hpa, off, n| {
                if hpa != pa + off as u64 {
                    moved = true;
                    // A pooled page's area page: pieces are single pages or runs of them.
                    let (pool0, _) = p.table.pool();
                    retired |= (0..n.div_ceil(PAGE as usize))
                        .any(|i| p.is_retired((hpa & !(PAGE - 1)) - pool0 + i as u64 * PAGE));
                }
            });
            if moved {
                // Counted for the pool's summary (llm/design/vfio/bar1-pool.md §13).
                p.stats.devce_blocked.set(p.stats.devce_blocked.get() + 1);
                if retired {
                    p.stats.devce_blocked_retired.set(p.stats.devce_blocked_retired.get() + 1);
                }
                return false;
            }
        }
        true
    }

    /// `[pa, pa + len)` changed behind the device: a host engine wrote it (devce.rs).
    /// [`Self::note_pages_changed`] for a range: the walk caches re-read its pages, the BAR
    /// TLB and the watched dwords drop what they held there, the BAR1 pool forgets its
    /// copies of those pages.
    pub fn note_range_changed(&self, pa: u64, len: u64) {
        if len == 0 {
            return;
        }
        if let Some(a) = self.bar2.as_deref() {
            a.drop_victims(pa, len);
        }
        let (first, last) = (pa >> 12, (pa + len - 1) >> 12);
        let within = |p: u64| p >= first && p <= last;
        if let Some(p) = self.pool.borrow_mut().as_mut() {
            p.note_table_write(first, last);
            p.note_range_unknown(first, last);
        }
        if self.watched_pages.borrow().iter().any(|p| within(*p)) {
            self.watched.borrow_mut().retain(|k, _| !within(k >> 12));
        }
        {
            let mut tp = self.bar_tlb_pages.borrow_mut();
            if tp.iter().any(|p| within(*p)) {
                tp.clear();
                self.bar_tlb.borrow_mut().clear();
                let (h, m, f) = self.bar_tlb_stats.get();
                self.bar_tlb_stats.set((h, m, f + 1));
            }
        }
        self.exec_tlb.borrow_mut().flush_if(|t| t.iter().any(|p| within(*p)));
        for c in self.walks.borrow_mut().values_mut() {
            c.mark_range_dirty(first, last);
        }
    }

    /// Write the store behind the model's back, as a host engine does (tests of devce.rs):
    /// no watch, cache or pool sees it until [`Self::note_range_changed`].
    #[cfg(test)]
    pub fn write_behind(&mut self, pa: u64, data: &[u8]) {
        self.store.write(pa, data);
    }

    /// Select the page-table format of the chip (`ChipData::gmmu.mmu_format`):
    /// `gmmu-v3-57bit` walks with [`crate::gmmu_v3`], anything else with the v2 walker.
    pub fn with_mmu_format(mut self, format: &str) -> Self {
        self.mmu_v3 = format == "gmmu-v3-57bit";
        self
    }

    /// The current value of the dword at `pa`, watched from now on: the first call reads
    /// it from the store, later calls answer from the copy `note_write` keeps current.
    /// `None` when `pa` is outside the store.
    pub fn watched_dword(&self, pa: u64) -> Option<u32> {
        if self.is_remapped(pa) || matches!(self.backing(pa), Backing::Bar2Memfd(_)) {
            // A BAR1 pool page or a page behind the BAR2 memfd: the guest writes it without
            // the device seeing it (`note_write` is bypassed), so a copy would go stale.
            // Read it every time (VRAM with the unsynced BAR2 bytes over it).
            let mut b = [0u8; 4];
            return self.read(pa, &mut b).then(|| u32::from_le_bytes(b));
        }
        if let Some(v) = self.watched.borrow().get(&pa) {
            return Some(*v);
        }
        let mut b = [0u8; 4];
        if !self.read(pa, &mut b) {
            return None;
        }
        let v = u32::from_le_bytes(b);
        self.watched.borrow_mut().insert(pa, v);
        self.watched_pages.borrow_mut().insert(pa >> 12);
        Some(v)
    }

    /// [`Self::watched_dword`] of several places. Those in the BAR1 pool are read side by side:
    /// a read of the card is a bus round trip, and the bus carries many at a time.
    pub fn watched_dwords(&self, pas: &[u64]) -> Vec<Option<u32>> {
        let mut out = vec![None; pas.len()];
        let (mut at, mut of) = (Vec::with_capacity(pas.len()), Vec::with_capacity(pas.len()));
        {
            let pool = self.pool.borrow();
            let table = pool.as_ref().filter(|p| !p.has_replicas()).map(|p| &p.table);
            for (i, &pa) in pas.iter().enumerate() {
                if let Some(t) = table.filter(|t| t.is_remapped(pa) && self.backing(pa) == Backing::Store) {
                    at.push(t.translate(pa));
                    of.push(i);
                }
            }
        }
        if !at.is_empty() {
            let _why = ReadWhy::Data.scope();
            let mut read = vec![0u32; at.len()];
            self.store.read_dwords(&at, &mut read);
            for (i, v) in of.iter().zip(read) {
                out[*i] = Some(v);
            }
        }
        for (v, &pa) in out.iter_mut().zip(pas).filter(|(v, _)| v.is_none()) {
            *v = self.watched_dword(pa);
        }
        out
    }

    /// Forget the watch on `pa` (the next `watched_dword` reads the store again).
    pub fn unwatch_dword(&self, pa: u64) {
        self.watched.borrow_mut().remove(&pa);
    }

    fn watch_key(root: Target) -> u64 {
        match root {
            Target::Fb(pa) => pa,
            Target::Sys(pa) => pa | 1 << 63,
            _ => u64::MAX,
        }
    }

    /// Whether the cached walk of `root` has work to do (never built, a table page was
    /// written since the last update, or a table lives in sysmem).
    pub fn tables_dirty(&self, root: Target) -> bool {
        self.walks
            .borrow()
            .get(&Self::watch_key(root))
            .is_none_or(|c| c.is_dirty())
    }

    /// Cached walks held (one per watched guest root), for the soak line.
    pub fn walk_caches(&self) -> usize {
        self.walks.borrow().len()
    }

    fn forget_victims(&self, pages: &[u64]) {
        let Some(a) = self.bar2.as_deref() else {
            return;
        };
        if pages.is_empty() || a.victims.borrow().is_empty() {
            return;
        }
        let walks = self.walks.borrow();
        for &p in pages {
            if !walks.values().any(|c| c.watches(p)) {
                a.forget_victim(p);
            }
        }
    }

    /// Stop watching `root` (drops its cached walk).
    pub fn unwatch_tables(&self, root: Target) {
        let gone: Vec<u64> = self
            .walks
            .borrow_mut()
            .remove(&Self::watch_key(root))
            .map(|c| c.watched_pages().collect())
            .unwrap_or_default();
        self.forget_victims(&gone);
        // Its table pages may stop being table pages: the pool's replicas of them may
        // move into the pool again (checked at the next poll).
        if let Some(p) = self.pool.borrow_mut().as_mut() {
            p.note_new_table_pages(&[], true);
        }
    }

    /// Bring the cached walk of `root` up to date (ptcache.rs): only the dirty table pages
    /// are read again, or everything on the first call or when a table lives in guest sysmem.
    /// Returns the units whose leaves may have changed.
    pub fn walk_update(
        &self,
        sys: Option<&GuestMemory>,
        root: Target,
        max_leaves: usize,
    ) -> crate::ptcache::Update {
        let reader = FbReader { fb: self, sys };
        let mut walks = self.walks.borrow_mut();
        // What the other roots leave of the VM's cached leaves (limits.rs).
        let key = Self::watch_key(root);
        let others: usize = walks.iter().filter(|(k, _)| **k != key).map(|(_, c)| c.leaf_count()).sum();
        let max_leaves = max_leaves.min(crate::limits::MAX_CACHED_LEAVES.saturating_sub(others));
        let c = walks
            .entry(key)
            .or_insert_with(|| crate::ptcache::WalkCache::new(root, max_leaves));
        c.max_leaves = max_leaves;
        let u = c.update(&reader, false);
        drop(walks);
        self.forget_victims(&u.left);
        if let Some(a) = self.bar2.as_deref() {
            let live = u.new.iter().filter(|p| a.is_live(**p));
            self.uncompared.borrow_mut().extend(live.map(|p| (key, *p)));
        }
        // The pool checks only the pages this walk started to read (a pooled page that
        // became a table page is evicted at the next poll), not every table page of
        // every walk (llm/design/vfio/bar1-pool.md §11).
        if !u.added.is_empty() || u.dropped {
            if let Some(p) = self.pool.borrow_mut().as_mut() {
                p.note_new_table_pages(&u.added, u.dropped);
            }
        }
        u
    }

    /// The generation of the cached walk of `root` (ptcache.rs `WalkCache::generation`),
    /// `None` without one: unchanged while no update changed its leaves.
    pub fn walk_generation(&self, root: Target) -> Option<u64> {
        self.walks
            .borrow()
            .get(&Self::watch_key(root))
            .map(|c| c.generation())
    }

    /// Run `f` on the cached walk of `root` (after [`Self::walk_update`]).
    pub fn with_walk<R>(
        &self,
        root: Target,
        f: impl FnOnce(&crate::ptcache::WalkCache) -> R,
    ) -> Option<R> {
        self.walks.borrow().get(&Self::watch_key(root)).map(f)
    }

    /// The published state of the reads without the device lock (fastread.rs).
    pub fn set_fast(&mut self, f: std::sync::Arc<crate::fastread::FastReads>) {
        self.fast = Some(f);
    }

    fn note_fast(&self, first: u64, last: u64) {
        if let Some(f) = &self.fast {
            f.note_fb_write(first, last);
        }
    }

    /// The BAR2 walk re-pointed pages (`walks` counted before and after a sync): the flush
    /// page's copy goes (fastread.rs).
    fn note_bar2_walks(&self, before: u64) {
        let after = self.bar2.as_deref().map_or(before, |a| a.stats.walks);
        if after != before {
            if let Some(f) = &self.fast {
                f.drop_flush();
            }
        }
    }

    fn note_write(&self, pa: u64, data: &[u8]) {
        let last = (pa + data.len().max(1) as u64 - 1) >> 12;
        self.note_fast(pa >> 12, last);
        if let Some(p) = self.pool.borrow_mut().as_mut() {
            p.note_table_write(pa >> 12, last);
            p.note_write_data(pa, data);
        }
        {
            let wp = self.watched_pages.borrow();
            if !wp.is_empty() && (pa >> 12..=last).any(|p| wp.contains(&p)) {
                let end = pa + data.len() as u64;
                let mut w = self.watched.borrow_mut();
                let hit: Vec<u64> = w
                    .keys()
                    .copied()
                    .filter(|&k| k < end && k + 4 > pa)
                    .collect();
                for k in hit {
                    if k >= pa && k + 4 <= end {
                        let o = (k - pa) as usize;
                        w.insert(k, u32::from_le_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]]));
                    } else {
                        // A partial overwrite: re-read from the store on the next use.
                        w.remove(&k);
                    }
                }
            }
        }
        {
            let mut tp = self.bar_tlb_pages.borrow_mut();
            if !tp.is_empty() && (pa >> 12..=last).any(|p| tp.contains(&p)) {
                tp.clear();
                self.bar_tlb.borrow_mut().clear();
                let (h, m, f) = self.bar_tlb_stats.get();
                self.bar_tlb_stats.set((h, m, f + 1));
            }
        }
        {
            let mut e = self.exec_tlb.borrow_mut();
            if !e.roots.is_empty() {
                e.flush_if(|t| (pa >> 12..=last).any(|p| t.contains(&p)));
            }
        }
        if let Some(a) = self.bar2.as_deref() {
            a.note_table_write(pa, data);
        }
        let mut walks = self.walks.borrow_mut();
        if walks.is_empty() {
            return;
        }
        for page in pa >> 12..=last {
            for c in walks.values_mut() {
                if c.watches(page) {
                    c.note_write(page, pa, data);
                }
            }
        }
    }

    /// Where FB address `pa` lives right now: the one translation every FB access of the
    /// device goes through ([`Self::read`], [`Self::write`]). Today the only other home
    /// is the BAR2 memfd (bar2area.rs).
    pub fn backing(&self, pa: u64) -> Backing {
        match self.bar2.as_deref().and_then(|a| a.backing(pa)) {
            Some(off) => Backing::Bar2Memfd(off),
            None => Backing::Store,
        }
    }

    /// FB pages (4 KiB page numbers) whose content changed behind the device: guest
    /// writes through the BAR2 memfd that a sync found. Everything a trapped write of the
    /// same page would have told `note_write`, but of unknown content: the shadow's walk
    /// caches re-read the page (from the memfd, RAM speed), the BAR TLB and the watched
    /// dwords drop what they held for it, the P21 check walks again.
    pub fn note_pages_changed(&self, pages: &[u64]) {
        if pages.is_empty() {
            return;
        }
        for p in pages {
            self.note_fast(*p, *p);
        }
        // The BAR1 pool follows the guest's BAR1 tables over its area as `note_write` tells
        // it; with the memfd the guest RM writes those tables through BAR2, so the sync is
        // the only one that sees them. Without this the pool never moved a page and the
        // first cuCtxCreate hung (optimization-backlog.md §3.1, bar2-memfd.md §8).
        if let Some(p) = self.pool.borrow_mut().as_mut() {
            for &page in pages {
                p.note_table_write(page, page);
            }
            p.note_pages_unknown(pages);
        }
        {
            let wp = self.watched_pages.borrow();
            if pages.iter().any(|p| wp.contains(p)) {
                self.watched
                    .borrow_mut()
                    .retain(|k, _| !pages.contains(&(k >> 12)));
            }
        }
        {
            let mut tp = self.bar_tlb_pages.borrow_mut();
            if pages.iter().any(|p| tp.contains(p)) {
                tp.clear();
                self.bar_tlb.borrow_mut().clear();
                let (h, m, f) = self.bar_tlb_stats.get();
                self.bar_tlb_stats.set((h, m, f + 1));
            }
        }
        {
            self.exec_tlb.borrow_mut().flush_if(|t| pages.iter().any(|p| t.contains(p)));
        }
        for c in self.walks.borrow_mut().values_mut() {
            for &p in pages {
                if c.watches(p) {
                    c.mark_dirty(p);
                }
            }
        }
    }

    /// Put guest BAR2 in the memfd `area` (llm/design/vfio/bar2-memfd.md). Refused for the
    /// GMMU v3 format, whose tables the BAR2 walk (ptcache.rs, v2 geometry) cannot read.
    pub fn set_bar2_area(&mut self, area: crate::bar2area::Bar2Area) -> Result<(), String> {
        if self.mmu_v3 {
            return Err("the BAR2 memfd follows GMMU v2 tables only (this chip uses v3)".into());
        }
        let mut area = area;
        area.set_private(self.private.clone());
        self.bar2 = Some(Box::new(area));
        Ok(())
    }

    /// The BAR2 memfd, when on.
    pub fn bar2_area(&self) -> Option<&crate::bar2area::Bar2Area> {
        self.bar2.as_deref()
    }

    /// The BAR2 memfd, when on (its counters).
    pub fn bar2_area_mut(&mut self) -> Option<&mut crate::bar2area::Bar2Area> {
        self.bar2.as_deref_mut()
    }

    /// The doorbell rule's partial sync of the BAR2 memfd (bar2area.rs `Bar2Area::sync_pages`):
    /// only the live pages among `keys` are compared and written back; the changed ones are
    /// reported to the caches as at a full sync. Returns false when the memfd is off.
    pub fn bar2_sync_pages(&mut self, sys: Option<&GuestMemory>, keys: &[u64]) -> bool {
        let Some(a) = self.bar2.as_deref_mut() else {
            return false;
        };
        let pool = self.pool.borrow();
        let table = pool.as_ref().map(|p| &p.table).filter(|t| !t.is_empty());
        let tr = |pa: u64| table.map_or(pa, |t| t.translate(pa));
        let r = a.sync_pages(&mut *self.store, sys, &tr, keys);
        drop(pool);
        looked(Look::Bar2, keys.len() as u64);
        found(Late::Bar2, r.dirty.len() as u64);
        if !r.dirty.is_empty() {
            // The written-back bytes must reach VRAM before the doorbell is forwarded.
            self.store.flush();
        }
        self.note_pages_changed(&r.dirty);
        true
    }

    /// A sync of the BAR2 memfd (bar2area.rs `Bar2Area::sync`): guest writes found by the
    /// dirty scan are written back to VRAM and reported to the caches, then the BAR2
    /// tables under `root` (the BAR2 page directory) are followed. Returns false when the
    /// memfd is off.
    pub fn bar2_sync(&mut self, root: Option<u64>, sys: Option<&GuestMemory>) -> bool {
        let size = self.size;
        let Some(a) = self.bar2.as_deref_mut() else {
            return false;
        };
        // Write-backs and loads go where the page lives now: its pool page when the BAR1
        // pool holds it (bar2-memfd.md §8).
        let pool = self.pool.borrow();
        let table = pool.as_ref().map(|p| &p.table).filter(|t| !t.is_empty());
        let tr = |pa: u64| table.map_or(pa, |t| t.translate(pa));
        let walks = self.walks.borrow();
        let walked = |k: u64| walks.values().any(|c| c.watches(k));
        let view = crate::bar2area::TableView {
            epoch: self.table_epoch.get(),
            walked: &walked,
        };
        let (walks_before, compared_before) = (a.stats.walks, a.stats.compared);
        let r = a.sync_only(&mut *self.store, size, root, sys, &tr, None, &view);
        looked(Look::Bar2, a.stats.compared - compared_before);
        found(Late::Bar2, r.dirty.len() as u64);
        drop(walks);
        drop(pool);
        self.note_bar2_walks(walks_before);
        if !r.dirty.is_empty() {
            // The written-back bytes must reach VRAM before the GPU can be told to read
            // them (the RPC and invalidate paths that follow a sync).
            self.store.flush();
        }
        self.note_pages_changed(&r.dirty);
        true
    }

    /// Whether FB page `page` is a page table the device follows by physical address: a table
    /// of a cached guest walk, of the BAR2 walk, of the BAR1 walk or the BAR1 pool's area
    /// walk, or a page the BAR TLB read ([`Self::device_table_page`] without the pool's
    /// replica homes, which are there for their merge, not because a walk reads them).
    pub fn followed_table_page(&self, page: u64) -> bool {
        self.walks.borrow().values().any(|c| c.watches(page))
            || self.bar2.as_deref().is_some_and(|a| a.watches_table(page))
            || self.pool.borrow().as_ref().is_some_and(|p| p.follows_table(page))
            || self.bar_tlb_pages.borrow().contains(&page)
    }

    /// Whether FB page `page` (4 KiB page number) is a table page a device cache follows
    /// by physical address: a table of a cached guest walk (the shadows'), of the BAR2
    /// walk, of the BAR1 walk or the BAR1 pool's area walk, a page the BAR TLB read, or a
    /// replica home of the pool. Exactly the pages whose change `note_pages_changed` acts on
    /// beyond dropping a copy.
    pub fn device_table_page(&self, page: u64) -> bool {
        self.walks.borrow().values().any(|c| c.watches(page))
            || self.bar2.as_deref().is_some_and(|a| a.watches_table(page))
            || self.pool.borrow().as_ref().is_some_and(|p| p.tracks_page(page))
            || self.bar_tlb_pages.borrow().contains(&page)
    }

    /// The MMU invalidate's sync of the BAR2 memfd (llm/design/vfio/bar2-memfd.md §3, rules 2
    /// and 3): the MMU re-reads page tables from here on, so the live pages that are table
    /// pages ([`Self::device_table_page`]) are compared and written back, and the BAR2
    /// tables followed (a page that leaves the mapping is written back first). Data the
    /// guest wrote through BAR2 reaches VRAM at the engine start that gives it to an engine
    /// (a doorbell, a GSP command, or the flush clock for an owed flush): an owed flush stays
    /// owed. Returns false when the memfd is off.
    pub fn bar2_sync_tables(&mut self, root: Option<u64>, sys: Option<&GuestMemory>) -> bool {
        self.sync_tables_of(None, root, sys)
    }

    /// [`Self::bar2_sync_tables`] of the pages the walks of `roots` watch (all for `None`): an
    /// invalidate that names a page directory says nothing about the tables of another one.
    pub fn sync_tables_of(&mut self, roots: Option<&[u64]>, root: Option<u64>, sys: Option<&GuestMemory>) -> bool {
        let Some(a) = self.bar2.as_deref() else {
            return false;
        };
        let named = |key: &u64| roots.is_none_or(|r| r.contains(key));
        let t0 = std::time::Instant::now();
        let live_gen = a.live_generation();
        let mut memo = self.live_tables.borrow_mut();
        let (mut reused, mut listed) = (0u64, 0u64);
        let mut keys: Vec<u64> = Vec::new();
        let mut live_of = |key: u64, gen: u64, pages: &mut dyn Iterator<Item = u64>| {
            match memo.get(&key) {
                Some((g, l, live)) if *g == gen && *l == live_gen => {
                    reused += 1;
                    keys.extend_from_slice(live);
                }
                _ => {
                    listed += 1;
                    let live: Vec<u64> = pages.filter(|&k| a.is_live(k)).collect();
                    keys.extend_from_slice(&live);
                    memo.insert(key, (gen, live_gen, live));
                }
            }
        };
        if let Some(gen) = a.tables_generation().filter(|_| roots.is_none()) {
            live_of(BAR2_WALK_KEY, gen, &mut a.table_pages().into_iter());
        }
        let walks = self.walks.borrow();
        for (&root, c) in walks.iter().filter(|(k, _)| named(k)) {
            live_of(root, c.tables_generation(), &mut c.watched_pages());
        }
        memo.retain(|k, _| *k == BAR2_WALK_KEY || walks.contains_key(k));
        drop(walks);
        drop(memo);
        let from_walks = keys.len();
        if roots.is_none() {
            if let Some(p) = self.pool.borrow().as_ref() {
                keys.extend(p.tracked_pages());
            }
            keys.extend(self.bar_tlb_pages.borrow().iter().copied());
        }
        // The walks' pages are live already; the rest is checked here.
        let mut rest = keys.split_off(from_walks);
        rest.retain(|&k| a.is_live(k));
        keys.extend(rest);
        keys.sort_unstable();
        keys.dedup();
        crate::dlock::work("BAR2 table sync", "table page keys".into(), t0.elapsed());
        let size = self.size;
        let a = self.bar2.as_deref_mut().expect("checked");
        let pool = self.pool.borrow();
        let table = pool.as_ref().map(|p| &p.table).filter(|t| !t.is_empty());
        let tr = |pa: u64| table.map_or(pa, |t| t.translate(pa));
        let walks = self.walks.borrow();
        let walked = |k: u64| walks.values().any(|c| c.watches(k));
        let view = crate::bar2area::TableView {
            epoch: self.table_epoch.get(),
            walked: &walked,
        };
        let walks_before = a.stats.walks;
        let r = a.sync_only(&mut *self.store, size, root, sys, &tr, Some(&keys), &view);
        looked(Look::Tables, keys.len() as u64);
        found(Late::Bar2, r.dirty.len() as u64);
        drop(walks);
        a.stats.table_syncs += 1;
        a.stats.table_key_lists_reused += reused;
        a.stats.table_key_lists_listed += listed;
        a.stats.table_syncs_owed += u64::from(a.flush_told());
        a.stats.table_sync_pages += keys.len() as u64;
        a.stats.table_sync_ns += t0.elapsed().as_nanos() as u64;
        drop(pool);
        self.note_bar2_walks(walks_before);
        if !r.dirty.is_empty() {
            self.store.flush();
        }
        self.note_pages_changed(&r.dirty);
        let mut walks = self.walks.borrow_mut();
        let (compared, later): (Vec<_>, Vec<_>) = self.uncompared.take().into_iter().partition(|(k, _)| named(k));
        self.uncompared.replace(later);
        for (key, page) in compared {
            if let Some(c) = walks.get_mut(&key).filter(|c| c.watches(page)) {
                c.mark_dirty(page);
            }
        }
        true
    }

    /// A flush read with the BAR2 memfd: true when it only marked the sync owed
    /// (bar2area.rs `DeferredFlush`), false when the caller must sync now.
    pub fn bar2_defer_flush(&mut self) -> bool {
        self.bar2.as_deref_mut().is_some_and(|a| a.defer_flush())
    }

    /// Whether a deferred flush read's sync is owed.
    pub fn bar2_flush_pending(&self) -> bool {
        self.bar2.as_deref().is_some_and(|a| a.flush_pending())
    }

    /// Whether the guest is known to have flushed since the last sync (bar2area.rs
    /// `DeferredFlush::told`): what a doorbell settles in full.
    pub fn bar2_flush_told(&self) -> bool {
        self.bar2.as_deref().is_some_and(|a| a.flush_told())
    }

    /// What the ring that begins could observe ([`RingScope`]); `None` ends the ring.
    pub fn set_ring_scope(&mut self, scope: Option<RingScope>) {
        self.ring_scope = scope;
    }

    /// The pages a publication on channel `chid` has to compare, when the ring in progress names
    /// them and no flush of the guest is owed (that one is settled in full).
    pub fn ring_scope_of(&self, chid: u32) -> Option<(Vec<u64>, Vec<u64>)> {
        let s = self.ring_scope.as_ref().filter(|s| s.chids.contains(&chid) && !self.bar2_flush_told())?;
        Some((s.bar2.clone(), s.replicas.clone()))
    }

    /// A flush point's sync begins: it covers the flushes until now.
    pub fn bar2_flush_begins(&mut self) {
        if let Some(a) = self.bar2.as_deref_mut() {
            a.flush_begins();
        }
    }

    /// A flush point's sync ran: an owed flush is settled (counted by `cause`).
    pub fn bar2_flush_settled(&mut self, cause: crate::bar2area::Settle) {
        if let Some(a) = self.bar2.as_deref_mut() {
            a.flush_settled(cause);
        }
    }

    /// Count an access of a trapped BAR2 page.
    pub fn bar2_note_trapped(&self) {
        if let Some(a) = self.bar2.as_deref() {
            a.note_trapped();
        }
    }

    /// Move the BAR2 memfd to `to` (the fresh model of a function-level reset): the VMM
    /// keeps the memfd mapped across the reset. What the guest wrote is written back
    /// first; the fresh model starts with nothing mapped and walks the BAR2 tables again
    /// at its first sync.
    pub fn carry_bar2_area(&mut self, to: &mut FakeFb) {
        let size = self.size;
        if let Some(mut a) = self.bar2.take() {
            let pool = self.pool.borrow();
            let table = pool.as_ref().map(|p| &p.table).filter(|t| !t.is_empty());
            let tr = |pa: u64| table.map_or(pa, |t| t.translate(pa));
            a.sync(&mut *self.store, size, None, None, &tr);
            drop(pool);
            self.store.flush();
            a.reset_mapping();
            a.set_private(to.private.clone());
            to.bar2 = Some(a);
        }
    }

    /// Zero the BAR2 memfd for a new client ([`crate::bar2area::Bar2Area::wipe`]).
    pub fn wipe_bar2_area(&mut self) {
        if let Some(a) = self.bar2.as_deref_mut() {
            a.wipe();
        }
    }

    /// Record the KIND (bits 63:56) and COMPTAGLINE (bits 55:36) of a vidmem PTE the
    /// walker resolved (Turing v2, exec-formats.md §2.6): distinct pairs, capped.
    fn observe_pte(&self, pte: u64) {
        if pte & 1 == 0 || (pte >> 1) & 3 != 0 {
            return; // not a valid vidmem PTE
        }
        let key = ((pte >> 56) as u8, ((pte >> 36) & 0xF_FFFF) as u32);
        *self.pte_kind_totals.borrow_mut().entry(key.0).or_insert(0) += 1;
        let mut m = self.pte_kinds.borrow_mut();
        if m.len() < 64 || m.contains_key(&key) {
            *m.entry(key).or_insert(0) += 1;
        }
    }

    /// The distinct `(kind, comptagline, count)` of the vidmem PTEs walked, for the
    /// exit summary. Kind 0x06/0x00 with comptagline 0 is the safe (uncompressed) set.
    pub fn pte_kinds(&self) -> Vec<(u8, u32, u64)> {
        self.pte_kinds
            .borrow()
            .iter()
            .map(|(&(k, c), &n)| (k, c, n))
            .collect()
    }

    /// The vidmem PTEs walked per kind.
    pub fn pte_kind_totals(&self) -> Vec<(u8, u64)> {
        self.pte_kind_totals.borrow().iter().map(|(&k, &n)| (k, n)).collect()
    }

    /// Put a write filter in front of the store (dma-routes.md §4; none today).
    pub fn set_write_filter(&mut self, filter: Box<dyn WriteFilter>) {
        self.filter = filter;
    }

    /// The VRAM store's counters, when the backing is the reserved VRAM.
    pub fn vram_stats(&self) -> Option<VramStats> {
        self.store.vram_stats()
    }

    /// Drain the store's write-combining buffers to VRAM before the GPU reads what the
    /// guest wrote (before a host doorbell or TLB invalidate).
    pub fn flush(&self) {
        self.store.flush();
    }

    /// [`FbStore::owes`].
    pub fn owes(&self) -> bool {
        self.store.owes()
    }

    /// [`FbStore::order`]: enough before the doorbell of a card that sees the CPU's stores to
    /// VRAM in their order (devce.rs `in_order`).
    pub fn order(&self, owed: bool) {
        self.store.order(owed)
    }

    /// Release store mappings before the host RM reservation and client are freed.
    pub fn shutdown(&mut self) {
        self.store.shutdown();
    }

    /// A window over `len` bytes at FB address `pa` that the display core reads and writes
    /// without the device mutex (its records: semaphores and notifiers in VRAM,
    /// llm/design/vfio/display-own-clock.md §2.3), mapped for good and serving the range here
    /// too. `None` where the FB address is not the VRAM page itself for good: the BAR1 pool
    /// remaps pages and the BAR2 memfd holds the guest's latest bytes of the pages it maps,
    /// so with either on the records stay on the device path.
    ///
    /// With the BAR1 pool or the BAR2 memfd on, a region is granted only while none of its
    /// pages is pooled, a replica's home or behind BAR2, and the grant is revoked (through
    /// `owner`) before one becomes so: the BAR2 memfd's load of a page (bar2area.rs
    /// `apply_unit`) and the pool's move or replica of one ([`Self::revoke_records`]) call it
    /// first, under the device lock.
    pub fn share_record_window(
        &mut self,
        pa: u64,
        len: usize,
        owner: &std::sync::Arc<dyn RecordRevoke>,
    ) -> Option<std::sync::Arc<dyn SharedWindow>> {
        let end = pa.checked_add(len as u64)?;
        if end > self.size || self.private_overlaps(pa, len as u64) {
            return None;
        }
        let (first, last) = (pa / PAGE, end.div_ceil(PAGE));
        if let Some(a) = self.bar2.as_deref() {
            let live = a.live_keys();
            let i = live.partition_point(|k| *k < first);
            if live.get(i).is_some_and(|k| *k < last) {
                return None;
            }
        }
        if let Some(p) = self.pool.borrow().as_ref() {
            if p.touches_home(first, last) {
                return None;
            }
        }
        let w = self.store.share_window(pa, len)?;
        let grant = RecordGrant {
            first,
            end: last,
            owner: std::sync::Arc::downgrade(owner),
        };
        if let Some(a) = self.bar2.as_deref() {
            a.records.borrow_mut().push(grant.clone());
        }
        self.record_grants.borrow_mut().push(grant);
        Some(w)
    }

    /// FB pages `[first, end)` are about to be pooled or replicated (bar1pool.rs): revoke
    /// the display record windows over them first. One check when none is granted.
    pub fn revoke_records(&self, first: u64, end: u64) {
        let gone = revoke_grants(&mut self.record_grants.borrow_mut(), first, end);
        if gone.is_empty() {
            return;
        }
        self.records_revoked.set(self.records_revoked.get() + gone.len() as u64);
        if let Some(a) = self.bar2.as_deref() {
            let mut r = a.records.borrow_mut();
            r.retain(|g| !gone.contains(&(g.first, g.end)));
        }
    }

    /// Record windows revoked because a page of theirs was pooled, replicated or entered
    /// BAR2.
    pub fn records_revoked(&self) -> u64 {
        self.records_revoked.get() + self.bar2.as_deref().map_or(0, |a| a.records_revoked.get())
    }

    /// Serve the range of `w` (reservation offsets) from `w` for good, outside the VRAM
    /// store's LRU windows: the BAR1 pool's dma-buf mapping (llm/design/vfio/bar1-pool.md
    /// §12). False when the store is not the VRAM store.
    pub fn pin_store_window(&mut self, w: Box<dyn WindowBacking>) -> bool {
        self.store.pin_window(w)
    }

    /// The fake FB of `layout`: its address space, counting accesses outside the
    /// reservation.
    pub fn for_layout(layout: &FbLayout) -> Self {
        let mut fb = FakeFb::new(layout.addr_space);
        fb.bounds = layout.reservation;
        fb
    }

    /// Replace the backing store (E5b part 2: the reserved VRAM).
    /// After a device reset: a store that outlives it moves on to the new model's FB.
    pub fn carry_store(&mut self, fresh: &mut FakeFb) {
        if self.store.outlives_reset() {
            std::mem::swap(&mut self.store, &mut fresh.store);
            fresh.store.after_reset();
        }
    }

    /// [`FbStore::wipe`].
    pub fn wipe_store(&mut self) {
        self.store.wipe();
    }

    /// [`FbStore::summary`].
    pub fn store_summary(&self) -> Option<String> {
        self.store.summary()
    }

    pub fn with_store(mut self, store: Box<dyn FbStore>) -> Self {
        self.store = store;
        self
    }

    fn check(&self, kind: char, pa: u64, len: usize) {
        if let Some((base, end)) = self.bounds {
            if pa < base || pa.checked_add(len as u64).is_none_or(|e| e > end) {
                let c = if kind == 'w' {
                    &self.outside.writes
                } else {
                    &self.outside.reads
                };
                c.set(c.get() + 1);
                let mut f = self.outside.first.borrow_mut();
                if f.len() < 16 {
                    f.push((kind, pa, len));
                }
            }
        }
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn pages_touched(&self) -> usize {
        self.store.pages_touched()
    }

    /// Read FB `[pa, pa + buf.len())` as the GPU would: VRAM where design H (bar1pool.rs)
    /// puts each page (its pool page when remapped, else `pa`), with the bytes the guest
    /// wrote through the BAR2 memfd since its last sync over it (bar2area.rs
    /// `Bar2Area::read_merged`, bar2-memfd.md §3 rule 5): a page behind BAR2 may also be
    /// written through the BAR1 pool or by a host engine (a channel's USERD: nouveau clears
    /// it through BAR2 and writes GPPut through BAR1, the host PBDMA writes GPGet).
    ///
    /// A page the guest also maps at a second BAR1 address is read with what it wrote there
    /// since the last merge (bar1pool.rs `Bar1Pool::overlay_replicas`, bar1-pool.md §18).
    pub fn read(&self, pa: u64, buf: &mut [u8]) -> bool {
        if !self.read_home(pa, buf) {
            return false;
        }
        if let Some(p) = self.pool.borrow().as_ref().filter(|p| p.has_replicas()) {
            p.overlay_replicas(&*self.store, pa, buf);
        }
        true
    }

    /// [`Self::read`] without the replicas' area writes: the page's own bytes, for the merge.
    pub(crate) fn read_home(&self, pa: u64, buf: &mut [u8]) -> bool {
        self.read_with(pa, buf, false)
    }

    /// [`Self::read`] of page-table memory: a page behind the BAR2 memfd is read from the
    /// memfd (RAM speed), which is exact for tables (bar2area.rs `Bar2Area::read_tables`).
    pub fn read_table(&self, pa: u64, buf: &mut [u8]) -> bool {
        self.read_with(pa, buf, true)
    }

    fn read_table_u64(&self, pa: u64) -> Option<u64> {
        let mut b = [0u8; 8];
        self.read_table(pa, &mut b).then(|| u64::from_le_bytes(b))
    }

    fn read_with(&self, pa: u64, buf: &mut [u8], tables: bool) -> bool {
        let _why = if tables { ReadWhy::Tables } else { ReadWhy::Data }.scope();
        self.check('r', pa, buf.len());
        if pa.saturating_add(buf.len() as u64) > self.size {
            return false;
        }
        let since = std::time::Instant::now();
        // The BAR2 memfd (bar2area.rs) is keyed by the guest FB address (`pa`); the store
        // holds each page where design H puts it (bar2-memfd.md §8).
        let pool = self.pool.borrow();
        let table = pool.as_ref().map(|p| &p.table).filter(|t| !t.is_empty());
        match (self.bar2.as_deref().filter(|a| a.has_live()), table) {
            (Some(a), t) => {
                let tr = |x: u64| t.map_or(x, |t| t.translate(x));
                let epoch = self.table_epoch.get();
                if tables {
                    a.read_tables(&*self.store, &tr, pa, buf, epoch)
                } else {
                    a.read_merged(&*self.store, &tr, pa, buf, epoch)
                }
            }
            (None, None) => self.store.read(pa, buf),
            (None, Some(t)) => t.for_each_piece(pa, buf.len(), |hpa, off, n| {
                self.store.read(hpa, &mut buf[off..off + n])
            }),
        }
        if tables {
            crate::flight::span("table read", since, pa, buf.len() as u64);
        }
        true
    }

    /// Write FB `[pa, pa + data.len())` as an engine would. A page the guest also maps at a
    /// second BAR1 address gets the bytes there too (bar1-pool.md §18).
    pub fn write(&mut self, pa: u64, data: &[u8]) -> bool {
        self.write_as(pa, data, false)
    }

    /// [`Self::write`] with [`FbStore::post`].
    pub fn post(&mut self, pa: u64, data: &[u8]) -> bool {
        self.write_as(pa, data, true)
    }

    fn write_as(&mut self, pa: u64, data: &[u8], post: bool) -> bool {
        if !self.write_home_as(pa, data, post) {
            return false;
        }
        if let Some(p) = self.pool.borrow_mut().as_mut().filter(|p| p.has_replicas()) {
            p.write_through_replicas(&mut *self.store, pa, data);
        }
        true
    }

    /// [`Self::write`] of the page alone: what a merge carries home.
    pub(crate) fn write_home(&mut self, pa: u64, data: &[u8]) -> bool {
        self.write_home_as(pa, data, false)
    }

    fn write_home_as(&mut self, pa: u64, data: &[u8], post: bool) -> bool {
        self.check('w', pa, data.len());
        if pa.saturating_add(data.len() as u64) > self.size {
            return false;
        }
        self.filter.before_write(pa, data);
        self.note_write(pa, data);
        let _why = ReadWhy::DataWrite.scope_if_untagged();
        // The same order as `read`: VRAM for the GPU at the address the BAR1 pool's remap
        // gives, and, when the BAR2 memfd is on, the memfd for the guest's BAR2 view by the
        // guest address, its key (write-through).
        let pool = self.pool.borrow();
        let table = pool.as_ref().map(|p| &p.table).filter(|t| !t.is_empty());
        let store = &mut self.store;
        let mut put = |pa: u64, data: &[u8]| match post {
            true => store.post(pa, data),
            false => store.write(pa, data),
        };
        match table {
            None => put(pa, data),
            Some(t) => t.for_each_piece(pa, data.len(), |hpa, off, n| put(hpa, &data[off..off + n])),
        }
        if let Some(a) = self.bar2.as_deref_mut() {
            a.device_write(pa, data);
        }
        true
    }

    pub fn read_u64(&self, pa: u64) -> Option<u64> {
        let mut b = [0u8; 8];
        self.read(pa, &mut b).then(|| u64::from_le_bytes(b))
    }

    pub fn write_u64(&mut self, pa: u64, v: u64) -> bool {
        self.write(pa, &v.to_le_bytes())
    }

    /// Follow a PDE (PD3/PD2/PD1): aperture bits 2:1 (1 video, 2/3 sysmem); the
    /// video address is bits 32:8, the sysmem address bits 53:8, both `<< 12`
    /// (`pascal/gp100/dev_mmu.h:113-119`; llm/design/vfio/fb-model.md §1.5).
    fn next_table(entry: u64) -> Option<Target> {
        match (entry >> 1) & 3 {
            1 => Some(Target::Fb(((entry >> 8) & 0x1FF_FFFF) << 12)),
            2 | 3 => Some(Target::Sys(((entry >> 8) & 0x3FFF_FFFF_FFFF) << 12)),
            _ => None,
        }
    }

    /// The big-page table of a dual PDE's low qword: aperture 2:1, address bits
    /// 32:4 (video) or 53:4 (sysmem) `<< 8` (`pascal/gp100/dev_mmu.h:98-103`).
    fn big_table(lo: u64) -> Option<Target> {
        match (lo >> 1) & 3 {
            1 => Some(Target::Fb(((lo >> 4) & 0x1FFF_FFFF) << 8)),
            2 | 3 => Some(Target::Sys(((lo >> 4) & 0x3_FFFF_FFFF_FFFF) << 8)),
            _ => None,
        }
    }

    fn decode_pte(pte: u64, offset: u64) -> Target {
        if pte & 1 == 0 {
            return if pte & 8 != 0 {
                Target::Sparse
            } else {
                Target::Unmapped { level: 0 }
            };
        }
        match (pte >> 1) & 3 {
            0 => Target::Fb((((pte >> 8) & 0x1FF_FFFF) << 12) + offset),
            2 | 3 => Target::Sys((((pte >> 8) & 0x3FFF_FFFF_FFFF) << 12) + offset),
            _ => Target::Unmapped { level: 0 },
        }
    }

    /// One qword of a page table that lives in the fake FB or, when `sys` is
    /// given, in guest RAM.
    fn table_u64(&self, sys: Option<&GuestMemory>, table: Target, off: u64) -> Option<u64> {
        match table {
            Target::Fb(pa) => self.read_table_u64(pa + off),
            Target::Sys(pa) => sys?.read_u64(pa + off),
            _ => None,
        }
    }

    /// Translate `va` through the 49-bit GMMU format rooted at `root` (a PD3 in
    /// the fake FB): fb-model.md §4b. Page tables in sysmem are not followed,
    /// which is right for BAR1/BAR2 on TU (fb-model.md §4b).
    pub fn translate(&self, root: u64, va: u64) -> Target {
        self.translate_in(None, Target::Fb(root), va)
    }

    /// The same walk for a GPU virtual address space whose tables may also live
    /// in guest RAM (`sys`), as UVM's and the channels' address spaces can.
    pub fn translate_in(&self, sys: Option<&GuestMemory>, root: Target, va: u64) -> Target {
        self.walk_in(sys, root, va).0
    }

    /// Enumerate every present leaf mapping of the GMMU tree rooted at `root` (the guest
    /// root, in the reservation): each is `(va, target, size, kind)` where `size` is 2 MiB,
    /// 64 KiB or 4 KiB. Used to mirror the guest's set-A mappings into a host-managed
    /// shadow VA space by fixed-VA `RM_MAP_MEMORY_DMA` (D17 stage 1, `shadow.rs`). Capped
    /// at `max` leaves. Big/small precedence follows §2.3 (big PTE first, zero big -> small).
    pub fn enumerate_leaves(
        &self,
        sys: Option<&GuestMemory>,
        root: Target,
        max: usize,
    ) -> Vec<(u64, Target, u64, u8)> {
        if self.mmu_v3 {
            return crate::gmmu_v3::enumerate_leaves(&FbReader { fb: self, sys }, root, max);
        }
        let mut out = Vec::new();
        let leaf = |pte: u64, va: u64, size: u64| -> Option<(u64, Target, u64, u8)> {
            if pte & 1 == 0 {
                return None; // invalid or sparse: nothing physical to mirror
            }
            let kind = (pte >> 56) as u8;
            let t = match (pte >> 1) & 3 {
                0 => Target::Fb(((pte >> 8) & 0x1FF_FFFF) << 12),
                2 | 3 => Target::Sys(((pte >> 8) & 0x3FFF_FFFF_FFFF) << 12),
                _ => return None,
            };
            Some((va, t, size, kind))
        };
        // PD3 (VA 48:47) -> PD2 (46:38) -> PD1 (37:29) -> PD0 (28:21) -> PT. Each table
        // is read in one block (BAR1 reads are uncached bus round trips; per-entry reads
        // and a re-read of the big PTE for every small slot made this walk ~250 ms).
        let Some(pd3) = self.table_block(sys, root, 4) else {
            return out;
        };
        for (i3, e3) in pd3.iter().enumerate() {
            if out.len() >= max {
                break;
            }
            let Some(pd2t) = Self::next_table(*e3) else {
                continue;
            };
            let Some(pd2) = self.table_block(sys, pd2t, 512) else {
                continue;
            };
            for (i2, e2) in pd2.iter().enumerate() {
                if out.len() >= max {
                    break;
                }
                let Some(pd1t) = Self::next_table(*e2) else {
                    continue;
                };
                let Some(pd1) = self.table_block(sys, pd1t, 512) else {
                    continue;
                };
                for (i1, e1) in pd1.iter().enumerate() {
                    if out.len() >= max {
                        break;
                    }
                    let Some(pd0t) = Self::next_table(*e1) else {
                        continue;
                    };
                    let Some(pd0) = self.table_block(sys, pd0t, 512) else {
                        continue;
                    };
                    for i0 in 0..256usize {
                        if out.len() >= max {
                            break;
                        }
                        let base = ((i3 as u64) << 47)
                            | ((i2 as u64) << 38)
                            | ((i1 as u64) << 29)
                            | ((i0 as u64) << 21);
                        let (lo, hi) = (pd0[2 * i0], pd0[2 * i0 + 1]);
                        if lo & 1 == 1 {
                            // 2 MiB page (dual PDE low qword is a PTE).
                            if let Some(l) = leaf(lo, base, 0x20_0000) {
                                out.push(l);
                            }
                            continue;
                        }
                        // 64 KiB big-page table (VA 20:16, 32 entries).
                        let big = Self::big_table(lo).and_then(|t| self.table_block(sys, t, 32));
                        if let Some(bt) = &big {
                            for (b, pte) in bt.iter().enumerate() {
                                if out.len() >= max {
                                    break;
                                }
                                if let Some(l) = leaf(*pte, base | ((b as u64) << 16), 0x1_0000) {
                                    out.push(l);
                                }
                            }
                        }
                        // 4 KiB small-page table (VA 20:12, 512 entries); skip a 4 KiB slot
                        // already covered by a valid 64 KiB big PTE.
                        let Some(pt) =
                            Self::next_table(hi).and_then(|t| self.table_block(sys, t, 512))
                        else {
                            continue;
                        };
                        for (sidx, pte) in pt.iter().enumerate() {
                            if out.len() >= max {
                                break;
                            }
                            if big.as_ref().is_some_and(|bt| bt[sidx >> 4] & 1 == 1) {
                                continue;
                            }
                            if let Some(l) = leaf(*pte, base | ((sidx as u64) << 12), 0x1000) {
                                out.push(l);
                            }
                        }
                    }
                }
            }
        }
        out
    }

    /// `n` consecutive qwords of a page-table page (in the FB store, or in guest RAM).
    fn table_block(&self, sys: Option<&GuestMemory>, table: Target, n: usize) -> Option<Vec<u64>> {
        let mut b = vec![0u8; n * 8];
        let ok = match table {
            Target::Fb(pa) => self.read_table(pa, &mut b),
            Target::Sys(pa) => sys?.read(pa, &mut b),
            _ => false,
        };
        ok.then(|| {
            b.chunks_exact(8)
                .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
                .collect()
        })
    }

    /// `translate_in` plus the raw last-level entry the walk ended on (the PTE, or the
    /// 2 MiB PDE-as-PTE; 0 when a directory level was missing), for the mirror's
    /// read-only diagnostics of what the physical GMMU will see (exec-formats.md §2.2).
    pub fn walk_in(&self, sys: Option<&GuestMemory>, root: Target, va: u64) -> (Target, u64) {
        if self.mmu_v3 {
            return crate::gmmu_v3::walk(&FbReader { fb: self, sys }, root, va, &mut Vec::new());
        }
        let Some(e3) = self.table_u64(sys, root, 8 * ((va >> 47) & 3)) else {
            return (Target::Unmapped { level: 3 }, 0);
        };
        let Some(pd2) = Self::next_table(e3) else {
            return (Target::Unmapped { level: 3 }, e3);
        };
        let Some(e2) = self.table_u64(sys, pd2, 8 * ((va >> 38) & 0x1FF)) else {
            return (Target::Unmapped { level: 2 }, 0);
        };
        let Some(pd1) = Self::next_table(e2) else {
            return (Target::Unmapped { level: 2 }, e2);
        };
        let Some(e1) = self.table_u64(sys, pd1, 8 * ((va >> 29) & 0x1FF)) else {
            return (Target::Unmapped { level: 1 }, 0);
        };
        let Some(pd0) = Self::next_table(e1) else {
            return (Target::Unmapped { level: 1 }, e1);
        };
        let idx0 = (va >> 21) & 0xFF;
        let (Some(lo), Some(hi)) = (
            self.table_u64(sys, pd0, 16 * idx0),
            self.table_u64(sys, pd0, 16 * idx0 + 8),
        ) else {
            return (Target::Unmapped { level: 0 }, 0);
        };
        if lo & 1 == 1 {
            // A 2 MiB page: the low qword is a PTE.
            self.observe_pte(lo);
            return (Self::decode_pte(lo, va & 0x1F_FFFF), lo);
        }
        let small = Self::next_table(hi);
        let big = Self::big_table(lo);
        // A valid big PTE is the page (llm/design/vfio/exec-formats.md §2.3).
        let big_pte = big.and_then(|pt| self.table_u64(sys, pt, 8 * ((va >> 16) & 0x1F)));
        if let Some(pt) = small.filter(|_| big_pte.is_none_or(|e| e & 1 == 0)) {
            if let Some(pte) = self.table_u64(sys, pt, 8 * ((va >> 12) & 0x1FF)) {
                let t = Self::decode_pte(pte, va & 0xFFF);
                if !matches!(t, Target::Unmapped { .. }) || big.is_none() {
                    self.observe_pte(pte);
                    return (t, pte);
                }
            }
        }
        if let Some(pte) = big_pte {
            self.observe_pte(pte);
            return (Self::decode_pte(pte, va & 0xFFFF), pte);
        }
        (Target::Unmapped { level: 0 }, 0)
    }

    /// Where `len` bytes at `va` are when they lie in one 4 KiB page whose translation is cached.
    pub fn translate_within_page(&self, sys: Option<&GuestMemory>, root: Target, va: u64, len: u64) -> Option<Target> {
        if self.mmu_v3 || len == 0 || (va & 0xFFF) + len > 0x1000 {
            return None;
        }
        if let Some(t) = self.exec_tlb.borrow_mut().page(Self::watch_key(root), va) {
            return Some(t);
        }
        match self.translate_pages(sys, root, va, len)[..] {
            [(t @ (Target::Fb(_) | Target::Sys(_)), _)] => Some(t),
            _ => None,
        }
    }

    /// [`Self::walk_in`] for every 4 KiB page of `[va, va + len)`: `(target, bytes)` pieces, a
    /// page each, with FB pages that follow one another in one piece; each page exactly what
    /// `walk_in` gives for that address. The directories are read once per 512 MiB and the page-table
    /// entries of a 2 MiB unit in one block per table, so a long range costs a few table reads instead of
    /// five uncached words per page, each of which could evict the window the previous one
    /// mapped (Windows C65: software CE memsets of several MB, 200-540 ms per doorbell under
    /// the device lock; llm/design/vfio/execution.md §9.6). A unit whose pages the executor TLB
    /// holds reads no table at all ([`ExecTlb`], §9.7).
    pub fn translate_pages(
        &self,
        sys: Option<&GuestMemory>,
        root: Target,
        va: u64,
        len: u64,
    ) -> Vec<(Target, usize)> {
        let mut out = Vec::new();
        // A range past the end of the address space (the guest names a GPFIFO's VA with 64
        // bits) maps nothing; the loops below count up to its end.
        if va.checked_add(len).is_none() {
            return vec![(Target::Unmapped { level: 3 }, len as usize)];
        }
        if self.mmu_v3 {
            push_pages(&mut out, va, va + len, |a| self.walk_in(sys, root, a & !0xFFF).0);
            return out;
        }
        let run = |t: Target, first: u64, n: usize| -> Option<Vec<u64>> {
            let at = match t {
                Target::Fb(pa) => Target::Fb(pa + 8 * first),
                Target::Sys(pa) => Target::Sys(pa + 8 * first),
                _ => return None,
            };
            self.table_block(sys, at, n)
        };
        let rk = Self::watch_key(root);
        // What the directories of one PD0 (512 MiB) say.
        #[allow(clippy::type_complexity)]
        let mut held: Option<(u64, Result<(u64, Vec<u64>, [Target; 4]), Target>)> = None;
        let mut done = 0u64;
        while done < len {
            let a = va + done;
            // The pages of this call inside a's 2 MiB unit share every directory entry.
            let unit_end = (a | 0x1F_FFFF).saturating_add(1);
            let run_end = unit_end.min(va + len);
            done = run_end - va;
            // Every page cached (ExecTlb): no table read.
            if self.exec_tlb.borrow_mut().lookup(rk, a, run_end, &mut out) {
                continue;
            }
            // Directories PD3 -> PD0 (as `walk_in`), read once per PD0 with the entries of
            // every unit of this range, and the tables read.
            let within = a >> 29;
            if held.as_ref().is_none_or(|(w, _)| *w != within) {
                let dirs = (|| -> Result<(u64, Vec<u64>, [Target; 4]), Target> {
                    let e3 = self
                        .table_u64(sys, root, 8 * ((a >> 47) & 3))
                        .ok_or(Target::Unmapped { level: 3 })?;
                    let pd2 = Self::next_table(e3).ok_or(Target::Unmapped { level: 3 })?;
                    let e2 = self
                        .table_u64(sys, pd2, 8 * ((a >> 38) & 0x1FF))
                        .ok_or(Target::Unmapped { level: 2 })?;
                    let pd1 = Self::next_table(e2).ok_or(Target::Unmapped { level: 2 })?;
                    let e1 = self
                        .table_u64(sys, pd1, 8 * ((a >> 29) & 0x1FF))
                        .ok_or(Target::Unmapped { level: 1 })?;
                    let pd0 = Self::next_table(e1).ok_or(Target::Unmapped { level: 1 })?;
                    let (first, last) = (a >> 21, (va + len - 1).min(a | 0x1FFF_FFFF) >> 21);
                    let entries = run(pd0, 2 * (first & 0xFF), 2 * (last - first + 1) as usize)
                        .ok_or(Target::Unmapped { level: 0 })?;
                    Ok((first, entries, [root, pd2, pd1, pd0]))
                })();
                held = Some((within, dirs));
            }
            let dirs = match &held {
                Some((_, Ok((first, entries, dt)))) => {
                    let i = 2 * ((a >> 21) - first) as usize;
                    Ok((entries[i], entries[i + 1], *dt))
                }
                Some((_, Err(t))) => Err(*t),
                None => Err(Target::Unmapped { level: 3 }),
            };
            // Per page: its target at offset 0 (what the TLB keeps), the tables read. Or the
            // target of the unit's one 2 MiB page.
            let mut bases: Vec<Target> = Vec::new();
            let mut whole = None;
            // Its 64 KiB pages walked, and those of a compressible kind.
            let mut kinds = (0u32, 0u32);
            let mut tables: Vec<Target> = Vec::new();
            let page0 = a & !0xFFF;
            match dirs {
                Err(t) => bases.resize((((run_end - 1) >> 12) - (a >> 12) + 1) as usize, t),
                Ok((lo, _, dt)) if lo & 1 == 1 => {
                    // A 2 MiB page: the low qword is a PTE.
                    tables.extend(dt);
                    self.observe_pte(lo);
                    kinds = (!0, if packed(lo) { !0 } else { 0 });
                    whole = Some(Self::decode_pte(lo, 0));
                }
                Ok((lo, hi, dt)) => {
                    tables.extend(dt);
                    let small = Self::next_table(hi);
                    let big = Self::big_table(lo);
                    let first = (a >> 12) & 0x1FF;
                    let last = ((run_end - 1) >> 12) & 0x1FF;
                    let (bfirst, blast) = (first >> 4, last >> 4);
                    let big_ptes = big.and_then(|t| run(t, bfirst, (blast - bfirst + 1) as usize));
                    // A valid big PTE is the page, so the small table, sixteen times as long, is
                    // read only for the others.
                    let small = small.filter(|_| big_ptes.as_ref().is_none_or(|b| b.iter().any(|e| e & 1 == 0)));
                    let small_ptes = small.and_then(|t| run(t, first, (last - first + 1) as usize));
                    tables.extend(small);
                    tables.extend(big);
                    bases.reserve_exact((last - first + 1) as usize);
                    let mut p = page0;
                    while p < run_end {
                        let i = ((p >> 12) & 0x1FF) - first;
                        let bit = 1u32 << (p >> 16 & 0x1F);
                        kinds.0 |= bit;
                        let bi = ((p >> 16) & 0x1F) - bfirst;
                        let big_pte = big_ptes.as_ref().map(|b| b[bi as usize]);
                        if let Some(pte) = big_pte.filter(|e| e & 1 == 1) {
                            // One look at the PTE for its sixteen pages.
                            self.observe_pte(pte);
                            kinds.1 |= if packed(pte) { bit } else { 0 };
                            let (t, end) = (Self::decode_pte(pte, 0), run_end.min((p | 0xFFFF).saturating_add(1)));
                            bases.extend((p..end).step_by(0x1000).map(|p| offset(t, p & 0xF000)));
                            p = end;
                            continue;
                        }
                        p = p.saturating_add(0x1000);
                        if let Some(pte) = small_ptes.as_ref().map(|s| s[i as usize]) {
                            let t = Self::decode_pte(pte, 0);
                            if !matches!(t, Target::Unmapped { .. }) || big.is_none() {
                                self.observe_pte(pte);
                                kinds.1 |= if packed(pte) { bit } else { 0 };
                                bases.push(t);
                                continue;
                            }
                        }
                        // Sparse, or no page at all.
                        bases.push(big_pte.map_or(Target::Unmapped { level: 0 }, |pte| Self::decode_pte(pte, 0)));
                    }
                }
            }
            match whole {
                Some(t) => push_whole(&mut out, t, a, run_end),
                None => push_pages(&mut out, a, run_end, |p| bases[((p - page0) >> 12) as usize]),
            }
            // Cached only from VRAM tables the device tracks: not through sysmem, the BAR1
            // pool or the private pages.
            let cacheable = !tables.is_empty()
                && tables.iter().all(|t| match *t {
                    Target::Fb(pa) => !self.is_remapped(pa) && !self.private_overlaps(pa & !0xFFF, 0x1000),
                    _ => false,
                });
            let found = match whole {
                Some(t @ (Target::Fb(_) | Target::Sys(_))) => Ok(t),
                Some(_) => continue,
                None => Err(bases.as_slice()),
            };
            if cacheable {
                self.exec_tlb.borrow_mut().insert(rk, a, found, kinds, &tables);
            }
        }
        out
    }

    /// Whether the guest maps `va` with a generic compressible kind (`packed`).
    pub fn packed_at(&self, sys: Option<&GuestMemory>, root: Target, va: u64) -> bool {
        if self.mmu_v3 {
            return false;
        }
        let cached = self.exec_tlb.borrow().packed(Self::watch_key(root), va);
        cached.unwrap_or_else(|| packed(self.walk_in(sys, root, va).1))
    }

    /// An MMU invalidate or a `MEM_OP` TLB invalidate of page directory `root` (`None`: all):
    /// the executor's cached translations of it go ([`ExecTlb`]).
    pub fn exec_tlb_invalidate(&self, root: Option<Target>) {
        let mut e = self.exec_tlb.borrow_mut();
        match root {
            Some(r) => e.flush_root(Self::watch_key(r)),
            None => e.flush(),
        }
    }

    /// The executor TLB's page hits, misses (per 2 MiB unit walked) and flushed roots.
    pub fn exec_tlb_stats(&self) -> (u64, u64, u64) {
        let e = self.exec_tlb.borrow();
        (e.hits, e.misses, e.flushes)
    }

    /// [`Self::translate`] through the BAR TLB: a hit costs no table read; a miss walks
    /// and records the table pages it read, so that a later write to one flushes the TLB.
    pub fn bar_translate(&self, root: u64, va: u64) -> Target {
        let key = (root, va >> 12);
        let off = va & 0xFFF;
        let (h, m, f) = self.bar_tlb_stats.get();
        if let Some(t) = self.bar_tlb.borrow().get(&key) {
            self.bar_tlb_stats.set((h + 1, m, f));
            return match *t {
                Target::Fb(pa) => Target::Fb(pa + off),
                Target::Sys(pa) => Target::Sys(pa + off),
                other => other,
            };
        }
        self.bar_tlb_stats.set((h, m + 1, f));
        let (t, pages) = self.walk_pages(root, va & !0xFFF);
        // A guest BAR table in the private pages is no table (their words are host PAs).
        let t = if pages.iter().any(|p| self.bar_private_overlaps(p << 12, 0x1000)) {
            Target::Unmapped { level: 0 }
        } else {
            t
        };
        if matches!(t, Target::Fb(_) | Target::Sys(_)) {
            self.bar_tlb_pages.borrow_mut().extend(pages);
            self.bar_tlb.borrow_mut().insert(key, t);
        }
        match t {
            Target::Fb(pa) => Target::Fb(pa + off),
            Target::Sys(pa) => Target::Sys(pa + off),
            other => other,
        }
    }

    /// The walk of `translate` for a page-aligned `va`, and the FB table pages it read.
    fn walk_pages(&self, root: u64, va: u64) -> (Target, Vec<u64>) {
        if self.mmu_v3 {
            let mut pages = Vec::new();
            let r = FbReader {
                fb: self,
                sys: None,
            };
            let (t, _) = crate::gmmu_v3::walk(&r, Target::Fb(root), va, &mut pages);
            return (t, pages);
        }
        let mut pages = vec![root >> 12];
        let at = |pages: &mut Vec<u64>, t: Target| {
            if let Target::Fb(pa) = t {
                pages.push(pa >> 12);
            }
        };
        let Some(e3) = self.read_table_u64(root + 8 * ((va >> 47) & 3)) else {
            return (Target::Unmapped { level: 3 }, pages);
        };
        let Some(pd2) = Self::next_table(e3) else {
            return (Target::Unmapped { level: 3 }, pages);
        };
        at(&mut pages, pd2);
        let Some(e2) = self.table_u64(None, pd2, 8 * ((va >> 38) & 0x1FF)) else {
            return (Target::Unmapped { level: 2 }, pages);
        };
        let Some(pd1) = Self::next_table(e2) else {
            return (Target::Unmapped { level: 2 }, pages);
        };
        at(&mut pages, pd1);
        let Some(e1) = self.table_u64(None, pd1, 8 * ((va >> 29) & 0x1FF)) else {
            return (Target::Unmapped { level: 1 }, pages);
        };
        let Some(pd0) = Self::next_table(e1) else {
            return (Target::Unmapped { level: 1 }, pages);
        };
        at(&mut pages, pd0);
        let (t, pte) = self.walk_in(None, Target::Fb(root), va);
        if packed(pte) {
            self.bar_packed.set(self.bar_packed.get() + 1);
        }
        // The last level: the small and big tables the dual PDE names.
        let idx0 = (va >> 21) & 0xFF;
        if let (Some(lo), Some(hi)) = (
            self.table_u64(None, pd0, 16 * idx0),
            self.table_u64(None, pd0, 16 * idx0 + 8),
        ) {
            if lo & 1 == 0 {
                for tt in [Self::big_table(lo), Self::next_table(hi)].into_iter().flatten() {
                    if let Target::Fb(pa) = tt {
                        pages.push(pa >> 12);
                    }
                }
            }
        }
        (t, pages)
    }

    /// Perform a BAR access at `va`: read into or write from `data`.
    /// Returns the target for the trace.
    pub fn bar_access(
        &mut self,
        mem: &GuestMemory,
        root: u64,
        va: u64,
        data: &mut [u8],
        write: bool,
    ) -> Target {
        let t = self.bar_translate(root, va);
        match t {
            Target::Fb(pa) if self.bar_private_overlaps(pa, data.len() as u64) => {
                self.note_private_refused();
                if !write {
                    data.fill(0);
                }
            }
            Target::Fb(pa) => {
                if write {
                    self.write(pa, data);
                } else if !self.read(pa, data) {
                    data.fill(0);
                }
            }
            Target::Sys(pa) => {
                if write {
                    mem.write(pa, data);
                } else if !mem.read(pa, data) {
                    data.fill(0);
                }
            }
            Target::Sparse | Target::Unmapped { .. } => {
                if !write {
                    data.fill(0);
                }
            }
        }
        t
    }

    /// Move the BAR1 pool to `to` (the fresh model of a function-level reset).
    pub fn carry_bar1_pool(&self, to: &FakeFb) {
        // The pool area stays mapped by the VMM across the reset; the remaps go
        // with the old model (its host channels and shadows are freed with it) and the
        // fresh model walks the guest's new BAR1 tables from scratch. No data is copied
        // back: the guest re-initializes its FB after a function-level reset.
        if let Some(p) = self.pool.borrow_mut().take() {
            *to.pool.borrow_mut() = Some(p.after_reset());
        }
    }

    /// Turn on the BAR1 pool (P21 design H, llm/design/vfio/bar1-pool.md): guest BAR1
    /// `[0, len)` is backed by the pool `[pool0, pool0 + len)`, the guest's BAR1 tables are
    /// rooted at `root`, and only pages of `usable` may be remapped into the pool. The first
    /// [`crate::bar1pool::poll`] walks the whole area.
    pub fn set_bar1_pool(&mut self, root: u64, pool0: u64, len: u64, usable: (u64, u64)) {
        *self.pool.borrow_mut() = Some(crate::bar1pool::Bar1Pool::new(root, pool0, len, usable));
    }

    /// `(pool0, len)` of the BAR1 pool, when on.
    pub fn bar1_pool(&self) -> Option<(u64, u64)> {
        self.pool.borrow().as_ref().map(|p| p.table.pool())
    }

    /// The pool state (bar1pool.rs).
    pub(crate) fn pool_mut(&self) -> std::cell::RefMut<'_, Option<crate::bar1pool::Bar1Pool>> {
        self.pool.borrow_mut()
    }

    /// The one translation every device path applies to a guest FB address (P21 design
    /// H): a page the guest maps into the BAR1 pool area lives at its pool page, every
    /// other address at itself. The FB store (and with it BAR2, PRAMIN, the BAR aperture
    /// TLB's targets, the table walks and the software executor) applies it inside
    /// [`Self::read`] and [`Self::write`]; the shadow (its leaves) and the mirror (USERD
    /// handed to a host channel) call it for the addresses they give the host RM.
    pub fn remap(&self, pa: u64) -> u64 {
        match self.pool.borrow().as_ref() {
            Some(p) => p.table.translate(pa),
            None => pa,
        }
    }

    /// Whether the page of `pa` is remapped into the pool now.
    pub fn is_remapped(&self, pa: u64) -> bool {
        self.pool
            .borrow()
            .as_ref()
            .is_some_and(|p| p.table.is_remapped(pa))
    }

    /// Guest GMMU leaves `(va, target, size, kind)` as the physical GPU must see them: a
    /// leaf on a page that lives in the pool now points at its pool page; a 64 KiB or
    /// 2 MiB leaf with a remapped page inside is split into 4 KiB leaves (the shadow maps
    /// them one by one and coalesces the contiguous rest). Unchanged without a pool.
    pub fn remap_leaves(&self, leaves: Vec<(u64, Target, u64, u8)>) -> Vec<(u64, Target, u64, u8)> {
        match self.pool.borrow().as_ref().map(|p| &p.table).filter(|t| !t.is_empty()) {
            None => leaves,
            Some(t) => leaves.into_iter().flat_map(|l| t.split_leaf(l)).collect(),
        }
    }

    /// Whether a remap changed a page the shadow of guest root `root` maps (the shadow must
    /// re-diff every unit of that root at its next sync).
    pub fn pool_rediff_pending(&self, root: u64) -> bool {
        self.pool
            .borrow()
            .as_ref()
            .is_some_and(|p| p.rediff.contains(&root))
    }

    /// [`Self::pool_rediff_pending`], and clear it (the shadow's plan is taking it).
    pub fn take_pool_rediff(&self, root: u64) -> bool {
        self.pool
            .borrow_mut()
            .as_mut()
            .is_some_and(|p| p.rediff.remove(&root))
    }

    /// Copy one 4 KiB page from FB address `from` to `to` in the store itself, past the
    /// remap (the pool's copy-in and copy-back).
    pub(crate) fn copy_page_raw(&mut self, from: u64, to: u64) {
        let mut b = vec![0u8; PAGE as usize];
        self.store.read(from, &mut b);
        self.store.write(to, &b);
        self.note_fast(to >> 12, to >> 12);
        // Bytes written past `note_write`: the pool's copies of `to` are stale.
        if let Some(p) = self.pool.borrow_mut().as_mut() {
            p.note_pages_unknown(&[to >> 12]);
        }
    }

    /// Drop the watched copies of the dwords on page `page` (its bytes moved).
    pub(crate) fn forget_watched_page(&self, page: u64) {
        self.watched.borrow_mut().retain(|k, _| k >> 12 != page);
    }

    /// Whether page `page` is a guest page-table page one of the cached walks watches.
    pub(crate) fn watches_table_page(&self, page: u64) -> bool {
        self.walks.borrow().values().any(|c| c.watches(page))
    }

    /// Read FB address `pa` in the store itself, past the remap and the BAR2 memfd (a
    /// pool page as the guest's area accesses reach it).
    pub(crate) fn read_raw(&self, pa: u64, buf: &mut [u8]) {
        self.store.read(pa, buf);
    }

    /// Write FB address `pa` in the store itself, past the remap, the BAR2 memfd and the
    /// write tracking (a pool page the guest reads through the area).
    pub(crate) fn write_raw(&mut self, pa: u64, data: &[u8]) {
        self.store.write(pa, data);
        self.note_fast(pa >> 12, (pa + data.len().max(1) as u64 - 1) >> 12);
        if let Some(p) = self.pool.borrow_mut().as_mut() {
            p.note_raw_write(pa, data.len());
        }
    }

    /// The pool's exit-summary line, when on.
    pub fn bar1_pool_summary(&self) -> Option<String> {
        self.pool.borrow().as_ref().map(|p| p.summary())
    }

    /// The copy of FB table page `page` in `cache`, read whole from the FB first if it
    /// is not there.
    fn cached_page<'c>(&self, cache: &'c mut TablePageCache, page: u64) -> &'c [u8; 4096] {
        cache.entry(page).or_insert_with(|| {
            let mut b = Box::new([0u8; 4096]);
            self.read_table(page << 12, &mut b[..]);
            b
        })
    }

    /// One qword at `off` of table `t` (FB only; the BAR1 tables never live in sysmem
    /// here), from `cache` when given.
    fn cached_u64(&self, cache: &mut Option<&mut TablePageCache>, t: Target, off: u64) -> Option<u64> {
        let Target::Fb(pa) = t else { return None };
        let a = pa + off;
        match cache {
            None => self.read_table_u64(a),
            Some(c) => {
                let p = self.cached_page(c, a >> 12);
                let o = (a & 0xFFF) as usize;
                (o <= 4088).then(|| u64::from_le_bytes(p[o..o + 8].try_into().unwrap()))
            }
        }
    }

    /// `n` qwords of table `t` from its start (FB only), from `cache` when given.
    fn cached_block(&self, cache: &mut Option<&mut TablePageCache>, t: Target, n: usize) -> Option<Vec<u64>> {
        match (cache, t) {
            (Some(c), Target::Fb(pa)) if pa & 0xFFF == 0 && n <= 512 => {
                let p = self.cached_page(c, pa >> 12);
                Some(
                    p[..n * 8]
                        .chunks_exact(8)
                        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
                        .collect(),
                )
            }
            (_, t) => self.table_block(None, t, n),
        }
    }

    /// The directory path of the 2 MiB unit at BAR1 `va`: the directory pages read (the
    /// root, PD2, PD1, PD0 as far as the path goes) and the unit's PD0 entry `(lo, hi)`,
    /// `None` where the path ends above it. Five qword reads at most: the BAR1 pool
    /// compares this with the last walk when only a directory page of the unit was
    /// written (bar1pool.rs `poll`), and skips the page-table reads when it is unchanged.
    pub(crate) fn area_walk_path(
        &self,
        root: u64,
        va: u64,
        mut cache: Option<&mut TablePageCache>,
    ) -> (Vec<u64>, Option<(u64, u64)>) {
        let mut pages = vec![root >> 12];
        let note = |pages: &mut Vec<u64>, t: Target| {
            if let Target::Fb(pa) = t {
                pages.push(pa >> 12);
            }
        };
        let Some(e3) = self.cached_u64(&mut cache, Target::Fb(root), 8 * ((va >> 47) & 3)) else {
            return (pages, None);
        };
        let Some(pd2) = Self::next_table(e3) else {
            return (pages, None);
        };
        note(&mut pages, pd2);
        let Some(e2) = self.cached_u64(&mut cache, pd2, 8 * ((va >> 38) & 0x1FF)) else {
            return (pages, None);
        };
        let Some(pd1) = Self::next_table(e2) else {
            return (pages, None);
        };
        note(&mut pages, pd1);
        let Some(e1) = self.cached_u64(&mut cache, pd1, 8 * ((va >> 29) & 0x1FF)) else {
            return (pages, None);
        };
        let Some(pd0) = Self::next_table(e1) else {
            return (pages, None);
        };
        note(&mut pages, pd0);
        let idx0 = (va >> 21) & 0xFF;
        let (Some(lo), Some(hi)) = (
            self.cached_u64(&mut cache, pd0, 16 * idx0),
            self.cached_u64(&mut cache, pd0, 16 * idx0 + 8),
        ) else {
            return (pages, None);
        };
        (pages, Some((lo, hi)))
    }

    /// [`Self::area_walk_unit`] with the directory path and the leaf page tables apart.
    /// With `cache`, table pages are read from their copies there (a missing page is read
    /// once, whole, and kept): the BAR1 pool's write-through copies
    /// ([`crate::bar1pool::Bar1Pool`], llm/design/vfio/bar1-pool.md §12).
    pub(crate) fn area_walk_unit_parts(
        &self,
        root: u64,
        va: u64,
        n: usize,
        mut cache: Option<&mut TablePageCache>,
    ) -> AreaUnitWalk {
        let (dirs, pde) = self.area_walk_path(root, va, cache.as_deref_mut());
        let mut w = AreaUnitWalk {
            mapped: Vec::new(),
            dirs,
            leaf_tables: Vec::new(),
            pde,
        };
        let Some((lo, hi)) = pde else {
            return w;
        };
        if lo & 1 == 1 {
            // A 2 MiB page: every 4 KiB page of the unit at its offset.
            for i in 0..n as u64 {
                let t = Self::decode_pte(lo, i << 12);
                if matches!(t, Target::Fb(_) | Target::Sys(_)) {
                    w.mapped.push((va + (i << 12), t));
                }
            }
            return w;
        }
        let big_t = Self::big_table(lo);
        let small_t = Self::next_table(hi);
        for t in [big_t, small_t].into_iter().flatten() {
            if let Target::Fb(pa) = t {
                w.leaf_tables.push(pa >> 12);
            }
        }
        let big = big_t.and_then(|t| self.cached_block(&mut cache, t, 32));
        let small = small_t.and_then(|t| self.cached_block(&mut cache, t, 512));
        for i in 0..n {
            let g = va + ((i as u64) << 12);
            // walk_in's precedence: the small PTE unless it is invalid and a big
            // table exists, then the big PTE.
            let from_small = small
                .as_ref()
                .map(|pt| Self::decode_pte(pt[i], 0))
                .filter(|t| !matches!(t, Target::Unmapped { .. }) || big.is_none());
            let t = match from_small {
                Some(t) => t,
                None => match &big {
                    Some(bt) => Self::decode_pte(bt[i >> 4], (g & 0xFFFF) & !0xFFF),
                    None => Target::Unmapped { level: 0 },
                },
            };
            if matches!(t, Target::Fb(_) | Target::Sys(_)) {
                w.mapped.push((g, t));
            }
        }
        w
    }
}

/// The FB store (and guest RAM for sysmem tables) as the incremental walker's reader.
struct FbReader<'a> {
    fb: &'a FakeFb,
    sys: Option<&'a GuestMemory>,
}

impl crate::gmmu_v3::Tables for FbReader<'_> {
    fn block(&self, table: Target, n: usize) -> Option<Vec<u64>> {
        self.fb.table_block(self.sys, table, n)
    }
}

impl crate::ptcache::TableReader for FbReader<'_> {
    fn block(&self, table: Target, n: usize) -> Option<Vec<u64>> {
        self.fb.table_block(self.sys, table, n)
    }
}

/// Copies of FB table pages (4 KiB page number -> bytes), kept write-through by the BAR1
/// pool (bar1pool.rs `Bar1Pool::note_write_data`).
pub(crate) type TablePageCache = PageMap<Box<[u8; 4096]>>;

/// One 2 MiB unit of the BAR1 area as [`FakeFb::area_walk_unit_parts`] walked it.
#[derive(Debug, Clone, Default)]
pub(crate) struct AreaUnitWalk {
    /// Every mapped 4 KiB page: `(guest BAR1 offset, target)`.
    pub mapped: Vec<(u64, Target)>,
    /// The directory pages read (root, PD2, PD1, PD0), 4 KiB page numbers.
    pub dirs: Vec<u64>,
    /// The unit's page tables (big and small), 4 KiB page numbers.
    pub leaf_tables: Vec<u64>,
    /// The unit's PD0 entry `(lo, hi)`, when the path reaches it.
    pub pde: Option<(u64, u64)>,
}

/// A FB whose VRAM store is host RAM behind shareable windows (tests of the display
/// core's record windows, display/core_path.rs).
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct SharedRam(Arc<Mutex<HostRamStore>>);

    struct SharedRamWindow {
        offset: u64,
        len: usize,
        pages: Arc<Mutex<HostRamStore>>,
    }

    impl WindowBacking for SharedRamWindow {
        fn offset(&self) -> u64 {
            self.offset
        }
        fn len(&self) -> usize {
            self.len
        }
        fn read(&self, off: u64, buf: &mut [u8]) {
            assert!(off >= self.offset && off + buf.len() as u64 <= self.offset + self.len as u64);
            self.pages.lock().unwrap().read(off, buf)
        }
        fn write(&self, off: u64, data: &[u8]) {
            assert!(off >= self.offset && off + data.len() as u64 <= self.offset + self.len as u64);
            self.pages.lock().unwrap().write(off, data)
        }
    }

    impl SharedWindow for SharedRamWindow {}

    impl WindowSource for SharedRam {
        fn map(&mut self, offset: u64, len: usize) -> Result<Box<dyn WindowBacking>, u32> {
            Ok(Box::new(SharedRamWindow { offset, len, pages: self.0.clone() }))
        }
        fn map_shared(&mut self, offset: u64, len: usize) -> Result<Arc<dyn SharedWindow>, u32> {
            Ok(Arc::new(SharedRamWindow { offset, len, pages: self.0.clone() }))
        }
    }

    /// `size` bytes of FB, all of it the reservation, in 2 MiB windows.
    pub(crate) fn shared_ram_fb(size: u64) -> FakeFb {
        let store = VramStore::with_budget(
            Box::new(SharedRam(Arc::new(Mutex::new(HostRamStore::default())))),
            0,
            size,
            2 << 20,
            2,
        );
        FakeFb::new(size).with_store(Box::new(store))
    }
}

#[cfg(test)]
mod tests {
    /// The budget: 32 MiB of host BAR1 beside the pool, in eight windows.
    #[test]
    fn the_bar1_budget_follows_the_vram() {
        for (mib, windows) in [(256, 2), (512, 2), (1024, 4), (2048, 8), (4096, 8), (8192, 8)] {
            assert_eq!(super::bar1_budget(mib << 20), (4 << 20, windows), "{mib} MiB");
        }
    }

    #[test]
    fn watched_dword_follows_writes() {
        let mut fb = super::FakeFb::new(1 << 20);
        fb.write(0x1000, &[1, 0, 0, 0, 2, 0, 0, 0]);
        // First read comes from the store, later ones from the copy.
        assert_eq!(fb.watched_dword(0x1004), Some(2));
        fb.write(0x1004, &7u32.to_le_bytes());
        assert_eq!(fb.watched_dword(0x1004), Some(7));
        // A write elsewhere on the page leaves it alone; a partial overwrite drops the
        // copy and the next read goes to the store again.
        fb.write(0x1000, &9u32.to_le_bytes());
        assert_eq!(fb.watched_dword(0x1004), Some(7));
        fb.write(0x1006, &[0xAA, 0xBB]);
        assert_eq!(fb.watched_dword(0x1004), Some(0xBBAA_0007));
        assert_eq!(fb.watched_dword(1 << 20), None);
    }

    use super::*;

    #[test]
    /// The device's private pages (devce.rs `PRIVATE_AT`) are no guest memory for BAR accesses:
    /// a guest PTE there is refused (write dropped, read as zeros, counted), a guest BAR table
    /// there is no table, and the BAR2 memfd never maps such a page.
    fn guest_bar_accesses_to_the_private_pages_are_refused() {
        use crate::bar2area::{Bar2Area, Config};
        let mut fb = FakeFb::new(1 << 20);
        fb.set_private(vec![(0xF_0000, 0x10_0000)]);
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64| ((a >> 12) << 8) | 1;
        let (root, pd2, pd1, pd0, pt) = (0x10000, 0x11000, 0x12000, 0x13000, 0x14000);
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0 + 8, vid(pt));
        // VA 0x1000 maps a guest page, VA 0x2000 a private page the device wrote itself.
        fb.write_u64(pt + 8, pte(0x20000));
        fb.write_u64(pt + 16, pte(0xF_1000));
        fb.write_u64(0xF_1000, 0x1234_5678);
        let mem = GuestMemory::new();
        let mut d = [0xAAu8; 8];
        assert_eq!(
            fb.bar_access(&mem, root, 0x2000, &mut d, true),
            Target::Fb(0xF_1000)
        );
        assert_eq!(fb.read_u64(0xF_1000), Some(0x1234_5678));
        let mut r = [0xFFu8; 8];
        fb.bar_access(&mem, root, 0x2000, &mut r, false);
        assert_eq!(r, [0; 8]);
        // A piece reaching into the private pages from below is refused as a whole.
        fb.write_u64(pt + 24, pte(0xE_F000));
        fb.bar_access(&mem, root, 0x3FFC, &mut d, true);
        assert_eq!(fb.private_refused(), 3);
        fb.bar_access(&mem, root, 0x1000, &mut d, true);
        assert_eq!(fb.read_u64(0x20000), Some(0xAAAA_AAAA_AAAA_AAAA));
        assert_eq!(fb.private_refused(), 3);
        // A guest BAR table in the private pages is no table.
        fb.write_u64(0xF_2000, vid(pd2));
        assert_eq!(
            fb.bar_translate(0xF_2000, 0x1000),
            Target::Unmapped { level: 0 }
        );
        fb.write_u64(pd1 + 8, vid(0xF_3000));
        fb.write_u64(0xF_3000 + 8, vid(pt));
        assert_eq!(fb.translate(root, (1 << 29) + 0x1000), Target::Fb(0x20000));
        assert_eq!(
            fb.bar_translate(root, (1 << 29) + 0x1000),
            Target::Unmapped { level: 0 }
        );
        // The BAR2 memfd maps the guest page and leaves the private one out.
        let cfg = Config {
            traps: vec![0x1f000],
            defer_flush: false,
            flush_page_memory: false,
        };
        fb.set_bar2_area(Bar2Area::create(0x20000, &cfg).unwrap())
            .unwrap();
        assert!(fb.bar2_sync(Some(root), None));
        assert_eq!(fb.backing(0x20000), Backing::Bar2Memfd(0x1000));
        assert_eq!(fb.backing(0xF_1000), Backing::Store);
    }

    /// The owned-GFXP slots (fb.rs `FbLayout::with_gfxp`): carved below the BAR1 pool, out of
    /// the usable FB (so the region table reports them reserved), and among the device's
    /// private pages with the top of the carve-out.
    #[test]
    fn gfxp_slots_sit_below_the_pool_and_are_private() {
        const MIB: u64 = 1 << 20;
        let (base, end) = (0x4000_0000u64, 0x8000_0000u64);
        let l = FbLayout::reserved(1 << 30, 8 << 30, base, end).unwrap();
        assert_eq!(l.gfxp_range(), None);
        let l = l.with_pool(4 * MIB).unwrap().with_gfxp(14 * MIB).unwrap();
        assert_eq!(l.pool_range(), Some((end - 6 * MIB, end - 2 * MIB)));
        assert_eq!(l.gfxp_range(), Some((end - 20 * MIB, end - 6 * MIB)));
        assert_eq!(l.usable(), Some((base, end - 20 * MIB)));
        assert_eq!(
            l.private_ranges(),
            vec![
                (end - 20 * MIB, end - 6 * MIB),
                (end - crate::devce::PRIVATE_AT, end)
            ]
        );
        assert!(l.with_gfxp(MIB).is_err(), "2 MiB units");
        assert!(l.with_gfxp(1 << 30).is_err(), "must fit the usable FB");
        // A guest BAR access through a PTE into a slot is refused like the top pages.
        let mut fb = FakeFb::new(1 << 20);
        fb.set_private(vec![(0x8_0000, 0x9_0000), (0xF_0000, 0x10_0000)]);
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64| ((a >> 12) << 8) | 1;
        let (root, pd2, pd1, pd0, pt) = (0x10000, 0x11000, 0x12000, 0x13000, 0x14000);
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0 + 8, vid(pt));
        fb.write_u64(pt + 8, pte(0x8_1000));
        fb.write_u64(0x8_1000, 0x77);
        let mem = GuestMemory::new();
        let mut d = [0xAAu8; 8];
        fb.bar_access(&mem, root, 0x1000, &mut d, true);
        assert_eq!(fb.read_u64(0x8_1000), Some(0x77));
        assert_eq!(fb.private_refused(), 1);
        assert!(fb.private_overlaps(0x7_F000, 0x2000) && !fb.private_overlaps(0x9_0000, 0x1000));
        // The software engines' accesses, at the edges of a slot and past the end of the FB.
        let mut b = [0u8; 8];
        for (pa, ok) in [(0x7_FFF8, true), (0x7_FFFC, false), (0x8_FFF8, false), (0x9_0000, true), (u64::MAX - 3, false)] {
            assert_eq!(fb.write_guest(pa, &b), ok, "{pa:#x}");
            assert_eq!(fb.read_guest(pa, &mut b), ok, "{pa:#x}");
        }
    }

    /// The carve-out with the BAR roots: the guest's BARs reach it, its engines do not.
    #[test]
    fn the_carve_out_is_open_to_the_bars_and_closed_to_the_engines() {
        const MIB: u64 = 1 << 20;
        let l = FbLayout::reserved(1 << 30, 8 << 30, 0x4000_0000, 0x8000_0000).unwrap();
        assert_eq!(l.carve_out(), Some((0x8000_0000 - 2 * MIB, 0x8000_0000)));
        assert_eq!(l.carve_out().unwrap().0, l.bar_roots().unwrap().0);
        assert_eq!(l.carve_out().unwrap().0, l.usable().unwrap().1);

        let mut fb = FakeFb::new(1 << 20);
        fb.set_private(vec![(0xF_0000, 0x10_0000)]);
        fb.set_carve_out(Some((0xE_0000, 0x10_0000)));
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64| ((a >> 12) << 8) | 1;
        // The BAR1 root and one more table lie in the carve-out, as the device places them.
        let (root, pd2, pd1, pd0, pt) = (0xE_1000, 0x11000, 0x12000, 0x13000, 0xE_2000);
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0 + 8, vid(pt));
        fb.write_u64(pt + 8, pte(0xE_1000));
        let mem = GuestMemory::new();
        let mut d = [0u8; 8];
        assert_eq!(fb.bar_access(&mem, root, 0x1000, &mut d, false), Target::Fb(0xE_1000));
        assert_eq!(u64::from_le_bytes(d), vid(pd2));
        fb.bar_access(&mem, root, 0x1008, &mut d, true);
        assert_eq!(fb.read_u64(0xE_1008), Some(vid(pd2)));
        assert_eq!(fb.private_refused(), 0);
        for (pa, ok) in [(0xD_FFF8, true), (0xD_FFFC, false), (0xE_0000, false), (0xE_FFF8, false), (0xF_0000, false)] {
            assert_eq!(fb.write_guest(pa, &[0; 8]), ok, "{pa:#x}");
            assert_eq!(fb.read_guest(pa, &mut d), ok, "{pa:#x}");
        }
        assert_eq!(fb.read_u64(root), Some(vid(pd2)));
    }

    /// The BAR2 memfd's drift check: a GPU engine's write to VRAM behind a mapped page (the
    /// store written directly) is found by the next sampled check and counted, a device
    /// write through the FB (memfd and VRAM) is not.
    #[test]
    fn the_bar2_memfd_counts_vram_changed_behind_it() {
        use crate::bar2area::{Bar2Area, Config, DRIFT_EVERY};
        let mut fb = FakeFb::new(1 << 20);
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64| ((a >> 12) << 8) | 1;
        let (root, pd2, pd1, pd0, pt) = (0x10000, 0x11000, 0x12000, 0x13000, 0x14000);
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0 + 8, vid(pt));
        fb.write_u64(pt + 8, pte(0x20000));
        let cfg = Config {
            traps: vec![0x1f000],
            defer_flush: false,
            flush_page_memory: false,
        };
        fb.set_bar2_area(Bar2Area::create(0x20000, &cfg).unwrap())
            .unwrap();
        assert!(fb.bar2_sync(Some(root), None));
        let drift = |fb: &FakeFb| {
            let s = fb.bar2_area().unwrap().stats();
            (s.drift_checked, s.drift_found)
        };
        assert_eq!(drift(&fb), (1, 0));
        // A device write reaches the memfd and VRAM: no drift.
        fb.write_u64(0x20008, 0x55);
        std::thread::sleep(DRIFT_EVERY + std::time::Duration::from_millis(10));
        fb.bar2_sync(Some(root), None);
        assert_eq!(drift(&fb), (2, 0));
        // An engine writes VRAM behind the memfd: found and counted, the guest's view stale.
        fb.store.write(0x20010, &[7, 7, 7, 7]);
        std::thread::sleep(DRIFT_EVERY + std::time::Duration::from_millis(10));
        fb.bar2_sync(Some(root), None);
        assert_eq!(drift(&fb), (3, 1));
        assert!(fb.bar2_area().unwrap().summary().contains("FB 0x20000"));
    }

    /// A page behind the BAR2 memfd that another writer changes in VRAM (the guest through
    /// the BAR1 pool, a host engine; vm10-boot8: nouveau clears a channel's USERD through
    /// BAR2 and writes GPPut through BAR1, and the device read the stale memfd copy): the
    /// device reads VRAM with the guest's unsynced BAR2 bytes over it, table reads keep the
    /// memfd, and the sync writes back only what the guest wrote through BAR2.
    #[test]
    fn a_page_behind_bar2_reads_what_other_writers_put_in_vram() {
        use crate::bar2area::{Bar2Area, Config};
        let mut fb = FakeFb::new(1 << 20);
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64| ((a >> 12) << 8) | 1;
        let (root, pd2, pd1, pd0, pt) = (0x10000, 0x11000, 0x12000, 0x13000, 0x14000);
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0 + 8, vid(pt));
        fb.write_u64(pt + 8, pte(0x20000));
        let cfg = Config {
            traps: vec![0x1f000],
            defer_flush: true,
            flush_page_memory: false,
        };
        let area = Bar2Area::create(0x20000, &cfg).unwrap();
        let guest = area.mem.map_again().unwrap();
        fb.set_bar2_area(area).unwrap();
        assert!(fb.bar2_sync(Some(root), None));
        assert_eq!(fb.backing(0x20000), Backing::Bar2Memfd(0x1000));
        // The guest clears the page through BAR2 (as nouveau's USERD clear), synced.
        guest.write(0x1000 + 0x80, &[0xEE; 16]);
        fb.bar2_sync(Some(root), None);
        assert_eq!(fb.read_u64(0x20088), Some(0xEEEE_EEEE_EEEE_EEEE));
        // GPPut (+0x8C) through BAR1 straight into VRAM, GPGet (+0x88) by the host PBDMA:
        // the device sees both, and a byte the guest writes through BAR2 before the next
        // sync (+0x80) as well.
        fb.store.write(0x2008C, &5u32.to_le_bytes());
        fb.store.write(0x20088, &3u32.to_le_bytes());
        guest.write(0x1000 + 0x80, &[0x11]);
        let mut u = [0u8; 16];
        assert!(fb.read(0x20080, &mut u));
        assert_eq!(u32::from_le_bytes(u[8..12].try_into().unwrap()), 3, "GPGet from VRAM");
        assert_eq!(u32::from_le_bytes(u[12..16].try_into().unwrap()), 5, "GPPut from VRAM");
        assert_eq!(u[0], 0x11, "the unsynced BAR2 byte");
        assert_eq!(u[1], 0xEE);
        // A table read of the page keeps the memfd (tables have no other writer).
        let mut t = [0u8; 4];
        assert!(fb.read_table(0x2008C, &mut t));
        assert_eq!(t, [0xEE; 4]);
        // The sync writes back the BAR2 byte only: GPPut and GPGet in VRAM stay.
        fb.bar2_sync(Some(root), None);
        let mut v = [0u8; 16];
        fb.read_raw(0x20080, &mut v);
        assert_eq!((v[0], v[1]), (0x11, 0xEE));
        assert_eq!(u32::from_le_bytes(v[8..12].try_into().unwrap()), 3);
        assert_eq!(u32::from_le_bytes(v[12..16].try_into().unwrap()), 5);
        // A page not behind BAR2 reads VRAM as before.
        fb.store.write(0x30000, &[9]);
        let mut w = [0u8; 1];
        assert!(fb.read(0x30000, &mut w) && w[0] == 9);
    }

    /// The range translation gives every page what the page-by-page walk gives it: small and
    /// big pages and their precedence, a sparse PTE, a 2 MiB page, a page table in guest
    /// sysmem, a missing directory; ranges that start and end inside pages and cross units.
    #[test]
    fn a_range_translates_as_its_pages_do() {
        use std::os::fd::FromRawFd;
        let mut fb = FakeFb::new(64 << 20);
        let (root, pd2, pd1, pd0, pt_small, pt_big) =
            (0x10000u64, 0x11000u64, 0x12000u64, 0x13000u64, 0x14000u64, 0x15000u64);
        let vid = |addr: u64| ((addr >> 12) << 8) | 0b010;
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        // Unit 0: big and small page tables.
        fb.write_u64(pd0, ((pt_big >> 8) << 4) | 0b010);
        fb.write_u64(pd0 + 8, vid(pt_small));
        fb.write_u64(pt_small + 8 * 3, ((0x20000u64 >> 12) << 8) | 1);
        fb.write_u64(pt_small + 8 * 4, 0x8);
        fb.write_u64(pt_small + 8 * 17, ((0x21000u64 >> 12) << 8) | 1);
        fb.write_u64(pt_big + 8, ((0x8000_0000u64 >> 12) << 8) | 0b101);
        // Unit 1: a 2 MiB page.
        fb.write_u64(pd0 + 16, ((0x40_0000u64 >> 12) << 8) | 1);
        // Unit 2: its small page table in guest sysmem at 0x3000.
        fb.write_u64(pd0 + 32 + 8, ((0x3000u64 >> 12) << 8) | 0b100);
        let name = std::ffi::CString::new("lvfio-fb-test").unwrap();
        // SAFETY: a plain syscall; the descriptor is checked and owned by the File.
        let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        // SAFETY: a fresh descriptor nothing else owns.
        let ram = unsafe { std::fs::File::from_raw_fd(fd) };
        ram.set_len(1 << 20).unwrap();
        let mut mem = GuestMemory::new();
        mem.map(0, 1 << 20, 0, &ram).unwrap();
        assert!(mem.write(0x3000 + 8, &(((0x50000u64 >> 12) << 8) | 1).to_le_bytes()));
        let by_page = |va: u64, len: u64| {
            let mut out = Vec::new();
            let mut done = 0u64;
            while done < len {
                let a = va + done;
                let n = (0x1000 - (a & 0xFFF)).min(len - done);
                out.push((fb.walk_in(Some(&mem), Target::Fb(root), a).0, n as usize));
                done += n;
            }
            out
        };
        // The pieces again page by page; FB pages in a row are one piece.
        let split = |va: u64, runs: Vec<(Target, usize)>| {
            let (mut out, mut a) = (Vec::new(), va);
            for w in runs.windows(2) {
                assert!(!matches!((w[0], w[1]), ((Target::Fb(a), l), (Target::Fb(b), _)) if a + l as u64 == b), "{w:x?}");
            }
            for (t, n) in runs {
                let end = a + n as u64;
                let start = a;
                while a < end {
                    let n = (0x1000 - (a & 0xFFF)).min(end - a);
                    out.push((offset(t, a - start), n as usize));
                    a += n;
                }
            }
            out
        };
        for (va, len) in [
            (0, 0x60_0000),
            (0x2FF0, 0x40),
            (0x1_0010, 0x2_0000),
            (0x1F_F800, 0x1000),
            (0x3F_F000, 0x3000),
            (0x40_0FFF, 2),
            (1 << 47, 0x3000),
            (0x3000, 0),
        ] {
            for what in ["walked", "maybe cached"] {
                assert_eq!(
                    split(va, fb.translate_pages(Some(&mem), Target::Fb(root), va, len)),
                    by_page(va, len),
                    "{va:#x}+{len:#x} {what}"
                );
            }
        }
        // A valid small PTE under a valid big one does not count.
        assert_eq!(by_page(0x1_1000, 0x1000), vec![(Target::Sys(0x8000_1000), 0x1000)]);
        // Without guest memory the sysmem table is unreadable, the same way.
        assert_eq!(
            fb.translate_pages(None, Target::Fb(root), 0x40_0000, 0x3000),
            vec![(Target::Unmapped { level: 0 }, 0x1000); 3]
        );
    }

    /// Whether a page is of a compressible kind: the walk and the executor TLB say the same, page
    /// by page, and a rewritten entry counts at once.
    #[test]
    fn compressible_pages_are_told_apart_walked_and_cached() {
        let mut fb = FakeFb::new(64 << 20);
        let root = 0x10000u64;
        let vid = |addr: u64| ((addr >> 12) << 8) | 0b010;
        let pte = |pa: u64, kind: u64| kind << 56 | ((pa >> 12) << 8) | 1;
        fb.write_u64(root, vid(0x11000));
        fb.write_u64(0x11000, vid(0x12000));
        fb.write_u64(0x12000, vid(0x13000));
        fb.write_u64(0x13000, pte(0x40_0000, 0x09)); // unit 0: one 2 MiB page
        fb.write_u64(0x13000 + 16 + 8, vid(0x14000)); // unit 1: 4 KiB pages, 64 KiB each kind
        for (i, kind) in [0x06u64, 0x08, 0x0E].into_iter().enumerate() {
            for k in 0..16 {
                let page = 16 * i as u64 + k;
                fb.write_u64(0x14000 + 8 * page, pte(0x60_0000 + (page << 12), kind));
            }
        }
        let r = Target::Fb(root);
        let at = |fb: &FakeFb| [0x0, 0x1F_FFFF, 0x20_0000, 0x21_0000, 0x21_FFFF, 0x22_0000, 0x23_0000].map(|va| fb.packed_at(None, r, va));
        let want = [true, true, false, true, true, false, false];
        assert_eq!(at(&fb), want, "walked");
        fb.translate_pages(None, r, 0, 0x23_0000);
        let misses = fb.exec_tlb_stats().1;
        assert_eq!(at(&fb), want, "cached");
        assert_eq!(fb.exec_tlb_stats().1, misses);
        fb.write_u64(0x14000 + 8 * 16, pte(0x61_0000, 0x06));
        assert!(!fb.packed_at(None, r, 0x21_0000), "after the write");
    }

    /// The executor TLB (`ExecTlb`, execution.md §9.7): a unit translated again reads no
    /// table; a write to one of its table pages, an MMU invalidate, and a `MEM_OP` invalidate
    /// flush it, and the translation after the write sees the new PTE; a walk through a
    /// sysmem table is never cached.
    #[test]
    fn the_executor_tlb_holds_until_a_table_write_or_an_invalidate() {
        use std::os::fd::FromRawFd;
        let mut fb = FakeFb::new(64 << 20);
        let (root, pd2, pd1, pd0, pt) = (0x10000u64, 0x11000u64, 0x12000u64, 0x13000u64, 0x14000u64);
        let vid = |addr: u64| ((addr >> 12) << 8) | 0b010;
        let pte = |pa: u64| ((pa >> 12) << 8) | 1;
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0 + 8, vid(pt));
        fb.write_u64(pt + 8 * 2, pte(0x20000));
        fb.write_u64(pt + 8 * 3, pte(0x21000));
        // Unit 1: its page table in guest sysmem.
        fb.write_u64(pd0 + 16 + 8, ((0x3000u64 >> 12) << 8) | 0b100);
        let name = std::ffi::CString::new("lvfio-tlb-test").unwrap();
        // SAFETY: a plain syscall; the descriptor is checked and owned by the File.
        let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        // SAFETY: a fresh descriptor nothing else owns.
        let ram = unsafe { std::fs::File::from_raw_fd(fd) };
        ram.set_len(1 << 20).unwrap();
        let mut mem = GuestMemory::new();
        mem.map(0, 1 << 20, 0, &ram).unwrap();
        assert!(mem.write(0x3000, &pte(0x30000).to_le_bytes()));
        let r = Target::Fb(root);
        let tr = |fb: &FakeFb, va: u64, len: u64| fb.translate_pages(Some(&mem), r, va, len);
        let want = vec![(Target::Fb(0x20010), 0x1010)];
        assert_eq!(tr(&fb, 0x2010, 0x1010), want);
        assert_eq!(fb.exec_tlb_stats(), (0, 1, 0));
        assert_eq!(tr(&fb, 0x2010, 0x1010), want, "from the TLB");
        assert_eq!(fb.exec_tlb_stats(), (2, 1, 0));
        // A write to its page table flushes it; the next walk sees the new PTE.
        fb.write_u64(pt + 8 * 3, pte(0x22000));
        assert_eq!(fb.exec_tlb_stats().2, 1);
        assert_eq!(tr(&fb, 0x3000, 0x1000), vec![(Target::Fb(0x22000), 0x1000)]);
        // An invalidate flushes it as well.
        assert_eq!(tr(&fb, 0x3000, 0x1000), vec![(Target::Fb(0x22000), 0x1000)]);
        let (h, m, f) = fb.exec_tlb_stats();
        fb.exec_tlb_invalidate(Some(Target::Fb(0x7000)));
        assert_eq!(fb.exec_tlb_stats(), (h, m, f), "another page directory's");
        fb.exec_tlb_invalidate(Some(r));
        assert_eq!(fb.exec_tlb_stats(), (h, m, f + 1));
        assert_eq!(tr(&fb, 0x3000, 0x1000), vec![(Target::Fb(0x22000), 0x1000)]);
        assert_eq!(fb.exec_tlb_stats().1, m + 1);
        // A walk through the sysmem page table is not cached: every call walks, and a sysmem
        // PTE change the device cannot see is followed.
        let (_, m, _) = fb.exec_tlb_stats();
        assert_eq!(tr(&fb, 0x20_0000, 0x1000), vec![(Target::Fb(0x30000), 0x1000)]);
        assert!(mem.write(0x3000, &pte(0x31000).to_le_bytes()));
        assert_eq!(tr(&fb, 0x20_0000, 0x1000), vec![(Target::Fb(0x31000), 0x1000)]);
        assert_eq!(fb.exec_tlb_stats().1, m + 2);
    }

    /// A 2 MiB page is one entry and one piece, a table page's write flushes only the roots that
    /// read it, and the counters of what the TLB holds stay right whatever comes in turn.
    #[test]
    fn the_executor_tlb_keeps_whole_pages_and_other_roots() {
        let mut fb = FakeFb::new(64 << 20);
        let vid = |addr: u64| ((addr >> 12) << 8) | 0b010;
        let pte = |pa: u64| ((pa >> 12) << 8) | 1;
        let mut roots = Vec::new();
        for i in 0..2u64 {
            let t = |n: u64| 0x10000 + (8 * i + n) * 0x1000;
            for n in 0..3 {
                fb.write_u64(t(n), vid(t(n + 1)));
            }
            // Two 2 MiB pages in a row, then a page table.
            fb.write_u64(t(3), pte(0x40_0000 + i * 0x80_0000));
            fb.write_u64(t(3) + 16, pte(0x60_0000 + i * 0x80_0000));
            fb.write_u64(t(3) + 32 + 8, vid(t(4)));
            fb.write_u64(t(4), pte(0x5000));
            roots.push((Target::Fb(t(0)), t(3), t(4), 0x40_0000 + i * 0x80_0000));
        }
        let held = |fb: &FakeFb| {
            let e = fb.exec_tlb.borrow();
            let sum: usize = e.roots.values().flat_map(|r| r.units.values()).map(TlbUnit::slots).sum();
            assert_eq!(e.slots, sum);
            sum
        };
        for &(r, _, _, pa) in &roots {
            for _ in 0..2 {
                assert_eq!(fb.translate_pages(None, r, 0x1010, 0x3F_0000), vec![(Target::Fb(pa + 0x1010), 0x3F_0000)]);
                assert_eq!(fb.translate_pages(None, r, 0x40_0000, 0x1000), vec![(Target::Fb(0x5000), 0x1000)]);
            }
        }
        assert_eq!((fb.exec_tlb_stats().1, held(&fb)), (6, 2 * 514));
        // The second root's page directory now names a 2 MiB page where the table was.
        let (r, pd0, _, _) = roots[1];
        fb.write_u64(pd0 + 32, pte(0x20_0000));
        assert_eq!((fb.exec_tlb_stats().2, held(&fb)), (1, 514));
        assert_eq!(fb.translate_pages(None, r, 0x40_0000, 0x3000), vec![(Target::Fb(0x20_0000), 0x3000)]);
        assert_eq!(held(&fb), 515);
        // A range a host engine wrote covers a table page of the first root.
        fb.note_range_changed(roots[0].2, 0x1000);
        assert_eq!((fb.exec_tlb_stats().2, held(&fb)), (2, 1));
        fb.exec_tlb_invalidate(None);
        assert_eq!((fb.exec_tlb_stats().2, held(&fb)), (3, 0));
    }

    #[test]
    fn pages_in_finds_the_same_both_ways() {
        let set: std::collections::BTreeSet<u64> = [1, 5, 6, 9, 40].into();
        for (first, last) in [(0, 0), (5, 6), (2, 4), (5, 9), (0, 100), (40, 40), (41, u64::MAX)] {
            let want: Vec<u64> = set.range(first..=last).copied().collect();
            for len in [0, 5, if last < 1000 { 1000 } else { 0 }] {
                assert_eq!(pages_in(first, last, len, |p| set.contains(&p), set.iter().copied()), want);
            }
        }
    }

    #[test]
    fn walk_small_and_big_pages() {
        let mut fb = FakeFb::new(64 << 20);
        let root = 0x10000;
        let pd2 = 0x11000;
        let pd1 = 0x12000;
        let pd0 = 0x13000;
        let pt_small = 0x14000;
        let pt_big = 0x15000;
        let vid = |addr: u64| ((addr >> 12) << 8) | 0b010;
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        // Dual PDE 0: big PT in the low qword (address << 8), small PT in the high qword.
        fb.write_u64(pd0, ((pt_big >> 8) << 4) | 0b010);
        fb.write_u64(pd0 + 8, vid(pt_small));
        // Small PTE for VA 0x3000 -> FB 0x20000 (valid, video).
        fb.write_u64(pt_small + 8 * 3, ((0x20000u64 >> 12) << 8) | 1);
        // Sparse PTE for VA 0x4000.
        fb.write_u64(pt_small + 8 * 4, 0x8);
        // Big PTE for VA 0x10000..0x1FFFF -> sysmem 0x8000_0000 (aperture 2).
        fb.write_u64(pt_big + 8, ((0x8000_0000u64 >> 12) << 8) | 0b101);
        assert_eq!(fb.translate(root, 0x3010), Target::Fb(0x20010));
        assert_eq!(fb.translate(root, 0x4000), Target::Sparse);
        assert_eq!(fb.translate(root, 0x5000), Target::Unmapped { level: 0 });
        assert_eq!(fb.translate(root, 0x10ABC), Target::Sys(0x8000_0ABC));
        assert_eq!(fb.translate(root, 0x20_0000), Target::Unmapped { level: 0 });
        assert_eq!(fb.translate(root, 1 << 47), Target::Unmapped { level: 3 });

        let mem = GuestMemory::new();
        let mut d = 0xABCD_ABCDu32.to_le_bytes();
        assert_eq!(
            fb.bar_access(&mem, root, 0x3010, &mut d, true),
            Target::Fb(0x20010)
        );
        let mut r = [0u8; 4];
        fb.read(0x20010, &mut r);
        assert_eq!(r, d);
        let mut z = [0xFFu8; 4];
        fb.bar_access(&mem, root, 0x4000, &mut z, false);
        assert_eq!(z, [0; 4]);
        assert!(!fb.read(64 << 20, &mut z));
        assert_eq!(fb.pages_touched(), 7);
        // The BAR TLB: a hit needs no walk; a write to a table page on the path flushes it.
        let (_, walks0, _) = fb.bar_tlb_stats.get();
        assert_eq!(fb.bar_translate(root, 0x3020), Target::Fb(0x20020));
        assert_eq!(fb.bar_tlb_stats.get().1, walks0);
        fb.write_u64(pt_small + 8 * 3, ((0x28000u64 >> 12) << 8) | 1);
        assert_eq!(fb.bar_translate(root, 0x3020), Target::Fb(0x28020));
        assert_eq!(fb.bar_tlb_stats.get().1, walks0 + 1);
    }

    #[test]
    fn enumerate_leaves_sees_every_page_size_once() {
        let mut fb = FakeFb::new(64 << 20);
        let (root, pd2, pd1, pd0) = (0x10000u64, 0x11000u64, 0x12000u64, 0x13000u64);
        let (pt_small, pt_big) = (0x14000u64, 0x15000u64);
        let vid = |addr: u64| ((addr >> 12) << 8) | 0b010;
        fb.write_u64(root, vid(pd2));
        fb.write_u64(pd2, vid(pd1));
        fb.write_u64(pd1, vid(pd0));
        fb.write_u64(pd0, ((pt_big >> 8) << 4) | 0b010);
        fb.write_u64(pd0 + 8, vid(pt_small));
        // Small PTEs at VA 0x3000 and at 0x11000 (the latter under a valid big PTE: hidden).
        fb.write_u64(pt_small + 8 * 3, ((0x20000u64 >> 12) << 8) | 1);
        fb.write_u64(pt_small + 8 * 0x11, ((0x30000u64 >> 12) << 8) | 1);
        fb.write_u64(pt_big + 8, ((0x8000_0000u64 >> 12) << 8) | 0b101);
        // A 2 MiB PTE in PD0 entry 1 (VA 0x20_0000), kind 0x06.
        fb.write_u64(pd0 + 16, ((0x40_0000u64 >> 12) << 8) | (0x06u64 << 56) | 1);
        let mem = GuestMemory::new();
        let l = fb.enumerate_leaves(Some(&mem), Target::Fb(root), 1 << 20);
        assert_eq!(
            l,
            vec![
                (0x1_0000, Target::Sys(0x8000_0000), 0x1_0000, 0),
                (0x3000, Target::Fb(0x20000), 0x1000, 0),
                (0x20_0000, Target::Fb(0x40_0000), 0x20_0000, 0x06),
            ]
        );
        // The cached walk: the same leaves, clean until a table page it read is written.
        assert!(fb.tables_dirty(Target::Fb(root)));
        let u = fb.walk_update(Some(&mem), Target::Fb(root), 1 << 20);
        assert!(u.full);
        let mut cached = fb.with_walk(Target::Fb(root), |c| c.all_leaves()).unwrap();
        cached.sort_by_key(|l| l.0);
        let mut walked = l.clone();
        walked.sort_by_key(|l| l.0);
        assert_eq!(cached, walked);
        assert!(!fb.tables_dirty(Target::Fb(root)));
        fb.write_u64(0x20000, 1); // data page, not a table
        assert!(!fb.tables_dirty(Target::Fb(root)));
        fb.write_u64(pt_small + 8 * 7, ((0x21000u64 >> 12) << 8) | 1);
        assert!(fb.tables_dirty(Target::Fb(root)));
        let u = fb.walk_update(Some(&mem), Target::Fb(root), 1 << 20);
        assert!(!u.full);
        assert_eq!(u.changed, vec![0]);
        assert!(!fb.tables_dirty(Target::Fb(root)));
        assert_eq!(fb.with_walk(Target::Fb(root), |c| c.leaf_count()), Some(4));
    }

    /// The BAR2 memfd end to end on the fake FB: the remap follows the guest's BAR2 tables
    /// (written through their own self-mapping in the memfd), the dirty scan feeds the
    /// shadow's walk cache, pages leaving BAR2 are back in the store, device writes reach
    /// the guest's view, and the trapped page is never mapped.
    #[test]
    fn bar2_memfd_follows_the_bar2_tables_and_feeds_the_walk_cache() {
        use crate::bar2area::{Bar2Area, Config};
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64| ((a >> 12) << 8) | (0x06 << 56) | 1;
        let mut fb = FakeFb::new(64 << 20);
        // BAR2 tables: root 0x10000 -> 0x11000 -> 0x12000 -> PD0 0x13000 -> PT 0x14000.
        let root = 0x10000;
        fb.write_u64(root, vid(0x11000));
        fb.write_u64(0x11000, vid(0x12000));
        fb.write_u64(0x12000, vid(0x13000));
        fb.write_u64(0x13008, vid(0x14000));
        let bar2_pte = |fb: &mut FakeFb, page: u64, pa: u64| fb.write_u64(0x14000 + 8 * page, pte(pa));
        // BAR2 page 1 maps the PT itself; pages 2..=6 a channel's tables at 0x30000..;
        // the trapped page 0x1f maps 0x70000.
        bar2_pte(&mut fb, 1, 0x14000);
        for i in 0..5 {
            bar2_pte(&mut fb, 2 + i, 0x30000 + i * 0x1000);
        }
        bar2_pte(&mut fb, 0x1f, 0x70000);
        // The channel's tree: 0x30000 -> 0x31000 -> 0x32000 -> 0x33000 -> PT 0x34000,
        // one leaf at VA 0x3000.
        fb.write_u64(0x30000, vid(0x31000));
        fb.write_u64(0x31000, vid(0x32000));
        fb.write_u64(0x32000, vid(0x33000));
        fb.write_u64(0x33008, vid(0x34000));
        fb.write_u64(0x34000 + 8 * 3, pte(0x50000));
        fb.write_u64(0x60008, 0x6060);

        let cfg = Config {
            traps: vec![0x1f000],
            defer_flush: false,
            flush_page_memory: false,
        };
        let area = Bar2Area::create(0x20000, &cfg).unwrap();
        let guest = area.mem.map_again().unwrap();
        fb.set_bar2_area(area).unwrap();
        assert!(fb.bar2_sync(Some(root), None));
        // Live: the PT at BAR2 page 1, the channel tables at 2..=6; not the trapped page.
        assert_eq!(fb.backing(0x14000), Backing::Bar2Memfd(0x1000));
        assert_eq!(fb.backing(0x34018), Backing::Bar2Memfd(0x6018));
        assert_eq!(fb.backing(0x70000), Backing::Store);
        assert_eq!(guest.load_word(6, 3), pte(0x50000));

        let croot = Target::Fb(0x30000);
        let u = fb.walk_update(None, croot, 1 << 20);
        assert!(u.full);
        assert_eq!(fb.with_walk(croot, |c| c.leaf_count()), Some(1));
        // The guest writes a PTE through BAR2: the device does not see it until a sync.
        guest.store_word(6, 5, pte(0x51000));
        assert!(!fb.tables_dirty(croot));
        fb.bar2_sync(Some(root), None);
        assert!(fb.tables_dirty(croot));
        let u = fb.walk_update(None, croot, 1 << 20);
        assert!(!u.full);
        assert_eq!(u.changed, vec![0]);
        assert_eq!(u.reads, 1); // the dirty page, read again from the memfd
        assert_eq!(fb.with_walk(croot, |c| c.leaf_count()), Some(2));

        // The guest re-points BAR2 page 6 at 0x60000 through the self-mapped PT.
        guest.store_word(1, 6, pte(0x60000));
        fb.bar2_sync(Some(root), None);
        assert_eq!(fb.backing(0x34000), Backing::Store);
        assert_eq!(fb.backing(0x60000), Backing::Bar2Memfd(0x6000));
        // 0x60000 was loaded into the memfd; 0x34000 is back in the store with the write.
        assert_eq!(guest.load_word(6, 1), 0x6060);
        assert_eq!(fb.read_u64(0x34000 + 8 * 5), Some(pte(0x51000)));
        // A device write (PRAMIN, an RPC) reaches the guest's BAR2 view and the store,
        // and is not taken for a guest write.
        fb.write_u64(0x60010, 0xABC);
        assert_eq!(guest.load_word(6, 2), 0xABC);
        let before = fb.bar2_area().unwrap().stats().dirty;
        fb.bar2_sync(Some(root), None);
        assert_eq!(fb.bar2_area().unwrap().stats().dirty, before);

        // A function-level reset carries the area over with nothing mapped; the next sync
        // maps again from the tables, which are in the store.
        let mut fresh = FakeFb::new(64 << 20);
        fb.carry_bar2_area(&mut fresh);
        assert!(fb.bar2_area().is_none());
        assert!(!fresh.bar2_area().unwrap().has_live());
        assert_eq!(fb.read_u64(0x14000 + 8 * 6), Some(pte(0x60000)));
    }

    /// The BAR2 victim cache (bar2area.rs `Victims`): a page table that leaves the BAR2
    /// mapping keeps its snapshot, which equals VRAM; reads and a re-entry are served from it
    /// without a VRAM read; a device write patches it; a write the device only learns of, or
    /// the last walk that reads the page stopping, invalidates it (another walk's dropped
    /// table does not); a page that is no table is not kept.
    #[test]
    fn page_tables_leaving_bar2_are_kept_and_served_without_vram_reads() {
        use crate::bar2area::{Bar2Area, Config};
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64| ((a >> 12) << 8) | (0x06 << 56) | 1;
        let mut fb = FakeFb::new(64 << 20);
        let root = 0x10000;
        fb.write_u64(root, vid(0x11000));
        fb.write_u64(0x11000, vid(0x12000));
        fb.write_u64(0x12000, vid(0x13000));
        fb.write_u64(0x13008, vid(0x14000));
        let bar2_pte = |fb: &mut FakeFb, page: u64, pa: u64| fb.write_u64(0x14000 + 8 * page, pte(pa));
        bar2_pte(&mut fb, 1, 0x14000);
        bar2_pte(&mut fb, 6, 0x34000);
        // A channel's tree 0x30000 -> 0x31000 -> 0x32000 -> 0x33000 -> PT 0x34000.
        fb.write_u64(0x30000, vid(0x31000));
        fb.write_u64(0x31000, vid(0x32000));
        fb.write_u64(0x32000, vid(0x33000));
        fb.write_u64(0x33008, vid(0x34000));
        fb.write_u64(0x34000 + 8 * 3, pte(0x50000));
        fb.write_u64(0x60008, 0x6060);
        let cfg = Config {
            traps: vec![0x1f000],
            defer_flush: false,
            flush_page_memory: false,
        };
        let area = Bar2Area::create(0x20000, &cfg).unwrap();
        let guest = area.mem.map_again().unwrap();
        fb.set_bar2_area(area).unwrap();
        assert!(fb.bar2_sync(Some(root), None));
        let croot = Target::Fb(0x30000);
        fb.walk_update(None, croot, 1 << 20);
        let stats = |fb: &FakeFb| fb.bar2_area().unwrap().victims.borrow().stats.clone();
        let repoint = |fb: &mut FakeFb, guest: &crate::bar2area::SharedView, pa: u64| {
            guest.store_word(1, 6, pte(pa));
            fb.bar2_sync(Some(root), None);
        };
        // The guest writes a PTE through BAR2, then maps another page at BAR2 page 6: the
        // page table leaves, written back and kept.
        guest.store_word(6, 5, pte(0x51000));
        repoint(&mut fb, &guest, 0x60000);
        assert_eq!(fb.backing(0x34000), Backing::Store);
        let mut v = [0u8; 8];
        fb.read_raw(0x34028, &mut v);
        assert_eq!(u64::from_le_bytes(v), pte(0x51000), "VRAM has it");
        assert_eq!((stats(&fb).kept, fb.bar2_area().unwrap().victims.borrow().len()), (1, 1));
        // Reads of it, as a table and as data, come from the snapshot.
        let mut t = [0u8; 8];
        assert!(fb.read_table(0x34028, &mut t));
        assert_eq!(u64::from_le_bytes(t), pte(0x51000));
        assert_eq!(fb.read_u64(0x34028), Some(pte(0x51000)));
        assert_eq!(stats(&fb).read_hits, 2);
        // A device write patches it (and reaches VRAM).
        fb.write_u64(0x34030, pte(0x52000));
        assert_eq!(fb.read_u64(0x34030), Some(pte(0x52000)));
        // It enters BAR2 again: loaded from the snapshot, not VRAM. 0x60000 (no table)
        // leaves and is not kept.
        repoint(&mut fb, &guest, 0x34000);
        let s = stats(&fb);
        assert_eq!((s.load_hits, s.kept), (1, 1));
        assert_eq!((guest.load_word(6, 5), guest.load_word(6, 6)), (pte(0x51000), pte(0x52000)));
        // A host engine writes it behind the device while it is out: dropped, the next
        // entry reads VRAM.
        repoint(&mut fb, &guest, 0x60000);
        assert_eq!(stats(&fb).kept, 2);
        fb.store.write(0x34038, &pte(0x53000).to_le_bytes());
        fb.note_range_changed(0x34038, 8);
        assert_eq!(stats(&fb).dropped, 1);
        let misses = stats(&fb).load_misses;
        repoint(&mut fb, &guest, 0x34000);
        assert_eq!(stats(&fb).load_misses, misses + 1);
        assert_eq!(guest.load_word(6, 7), pte(0x53000));
        repoint(&mut fb, &guest, 0x60000);
        assert_eq!(stats(&fb).kept, 3);
        // Another walk that stops reading one of its own tables leaves this snapshot alone
        // (before, any dropped table page moved a global epoch that made every snapshot stale).
        fb.write_u64(0x70000, vid(0x71000));
        fb.write_u64(0x71000, vid(0x72000));
        fb.write_u64(0x72000, vid(0x73000));
        fb.write_u64(0x73008, vid(0x74000));
        let other = Target::Fb(0x70000);
        fb.walk_update(None, other, 1 << 20);
        fb.write_u64(0x73008, 0);
        assert_eq!(fb.walk_update(None, other, 1 << 20).left, vec![0x74]);
        assert_eq!(fb.bar2_area().unwrap().victims.borrow().len(), 1, "0x34000 stays kept");
        // The walk that reads 0x34000 stops: its snapshot goes at once, the next entry reads VRAM.
        fb.unwatch_tables(croot);
        let s = stats(&fb);
        assert_eq!((s.unwalked, s.stale), (1, 0));
        let misses = s.load_misses;
        repoint(&mut fb, &guest, 0x34000);
        assert_eq!(stats(&fb).load_misses, misses + 1);
        assert_eq!(guest.load_word(6, 5), pte(0x51000));
        // Not walked any more: leaving again keeps nothing.
        repoint(&mut fb, &guest, 0x60000);
        assert_eq!(stats(&fb).kept, 3);
    }

    /// A root may cache what the others leave of the VM's leaves (limits.rs).
    #[test]
    fn the_roots_share_the_cached_leaves() {
        use crate::limits::MAX_CACHED_LEAVES;
        let vid = |pa: u64| ((pa >> 12) << 8) | 2;
        let mut fb = FakeFb::new(1 << 20);
        for (root, leaves) in [(0x10000u64, 3u64), (0x20000, 5)] {
            for i in 0..3 {
                fb.write_u64(root + i * 0x1000, vid(root + (i + 1) * 0x1000));
            }
            fb.write_u64(root + 0x3008, vid(root + 0x4000));
            for i in 0..leaves {
                fb.write_u64(root + 0x4000 + 8 * i, ((0x50000 + 0x1000 * i) >> 12) << 8 | 1);
            }
        }
        let (a, b) = (Target::Fb(0x10000), Target::Fb(0x20000));
        let limit = |fb: &FakeFb, r| fb.with_walk(r, |c| c.max_leaves).unwrap();
        fb.walk_update(None, a, usize::MAX);
        assert_eq!((fb.with_walk(a, |c| c.leaf_count()), limit(&fb, a)), (Some(3), MAX_CACHED_LEAVES));
        fb.walk_update(None, b, usize::MAX);
        assert_eq!((fb.with_walk(b, |c| c.leaf_count()), limit(&fb, b)), (Some(5), MAX_CACHED_LEAVES - 3));
        fb.walk_update(None, a, usize::MAX);
        assert_eq!(limit(&fb, a), MAX_CACHED_LEAVES - 5);
        fb.unwatch_tables(a);
        fb.walk_update(None, b, usize::MAX);
        assert_eq!(limit(&fb, b), MAX_CACHED_LEAVES, "a root that goes gives its leaves back");
        fb.walk_update(None, b, 1 << 20);
        assert_eq!(limit(&fb, b), 1 << 20, "a root's own limit stays");
    }

    /// The flush page as memory (intr-page.md §12.1): no
    /// page of BAR2 traps, no read marks a sync owed, and still no GPU use of a page-table
    /// update can come before its sync. The guest RM makes a PTE update usable only
    /// through an MMU invalidate (D17: kbusUpdateRmAperture_GM107 and every
    /// dmaUpdateVASpace path end in one), and the invalidate's flush point syncs before it
    /// walks; the owed flush stands again after every sync, for the doorbells and the flush
    /// clock (bar2area.rs `DeferredFlush::standing`).
    #[test]
    fn bar2_flush_page_as_memory_syncs_at_the_hand_overs() {
        use crate::bar2area::{Bar2Area, Config, Settle};
        let vid = |a: u64| ((a >> 12) << 8) | 0b010;
        let pte = |a: u64| ((a >> 12) << 8) | (0x06 << 56) | 1;
        let mut fb = FakeFb::new(64 << 20);
        let root = 0x10000;
        fb.write_u64(root, vid(0x11000));
        fb.write_u64(0x11000, vid(0x12000));
        fb.write_u64(0x12000, vid(0x13000));
        fb.write_u64(0x13008, vid(0x14000));
        fb.write_u64(0x14000 + 8, pte(0x14000));
        fb.write_u64(0x14000 + 16, pte(0x34000));
        let cfg = Config::default();
        assert!(cfg.traps.is_empty());
        let area = Bar2Area::create(0x20000, &cfg).unwrap();
        // The whole aperture is one sparse area: the flush page no longer traps.
        assert_eq!(area.sparse_areas(), vec![(0, 0x20000)]);
        let guest = area.mem.map_again().unwrap();
        fb.set_bar2_area(area).unwrap();
        assert!(fb.bar2_sync(Some(root), None));
        assert!(fb.bar2_flush_pending(), "owed from the start");
        let raw = |fb: &FakeFb, pa: u64| {
            let mut b = [0u8; 8];
            fb.store.read(pa, &mut b);
            u64::from_le_bytes(b)
        };
        // A PTE update, no flush read seen: VRAM does not have it yet.
        guest.store_word(2, 3, pte(0x51000));
        assert_eq!(raw(&fb, 0x34000 + 8 * 3), 0);
        // The MMU invalidate's flush point brings it before any walk.
        fb.bar2_sync(Some(root), None);
        fb.bar2_flush_settled(Settle::SyncPoint);
        assert_eq!(raw(&fb, 0x34000 + 8 * 3), pte(0x51000));
        // Owed again after the sync: the next write is not seen either.
        assert!(fb.bar2_flush_pending());
        // A doorbell settles it without any flush read before it.
        guest.store_word(2, 4, pte(0x52000));
        fb.bar2_sync(Some(root), None);
        fb.bar2_flush_settled(Settle::Doorbell);
        assert_eq!(raw(&fb, 0x34000 + 8 * 4), pte(0x52000));
        let st = fb.bar2_area().unwrap().stats();
        assert_eq!((st.deferred, st.settled_sync_point, st.settled_doorbell), (0, 1, 1));
    }

    #[test]
    fn reserved_layout_and_outside_accounting() {
        // The 4 GiB profile on the RTX 2070 host (llm/design/vfio/memory-model.md §1).
        let l = FbLayout::reserved(4 << 30, 8 << 30, 0xE900_0000, 0x1_E900_0000).unwrap();
        assert_eq!(l.bar_roots(), Some((0x1_E8E0_0000, 0x1_E8E0_1000)));
        assert_eq!(l.usable(), Some((0xE900_0000, 0x1_E8E0_0000)));
        assert_eq!(l.host_reservation, l.reservation);
        assert_eq!(
            l.reservation_offset(0xE900_1000, 0x1000),
            Some(0x1000)
        );
        assert_eq!(
            l.guest_range_to_host(0xE900_1000, 0x1000),
            Some(0xE900_1000)
        );
        assert!(l.inside(0xE900_0000, 8));
        assert!(!l.inside(0x1_E900_0000, 1));
        assert!(!l.inside(0xE8FF_FFFC, 8));
        assert!(FbLayout::reserved(4 << 30, 8 << 30, 0xE910_0000, 0x1_E900_0000).is_err());
        assert!(FbLayout::reserved(4 << 30, 4 << 30, 0xE900_0000, 0x1_E900_0000).is_err());
        let mut fb = FakeFb::for_layout(&l);
        assert!(fb.write_u64(0x1_E8E0_0000, 1));
        assert_eq!(fb.outside.writes.get(), 0);
        // The fake WPR above the reservation: still backed, but counted.
        assert!(fb.write_u64(0x1_FFF0_0000, 2));
        assert_eq!(fb.read_u64(0x1_FFF0_0000), Some(2));
        assert_eq!(fb.outside.writes.get(), 1);
        assert_eq!(fb.outside.reads.get(), 1);
        assert_eq!(FbLayout::plain(4 << 30).bar_roots(), None);
    }

    #[test]
    fn zero_based_layout_separates_guest_and_host_ranges() {
        let host = (0xE900_0000, 0x1_E900_0000);
        let l = FbLayout::reserved(4 << 30, 8 << 30, host.0, host.1)
            .unwrap()
            .with_pool(32 * MIB)
            .unwrap()
            .zero_based()
            .unwrap();
        let carve = (4 << 30) - CARVE_OUT;
        assert_eq!(l.addr_space, 8 << 30);
        assert_eq!(l.profile, 4 << 30);
        assert_eq!(l.reservation, Some((0, 4 << 30)));
        assert_eq!(l.host_reservation, Some(host));
        assert_eq!(l.usable(), Some((0, carve - 32 * MIB)));
        assert_eq!(l.pool_range(), Some((carve - 32 * MIB, carve)));
        assert_eq!(l.bar_roots(), Some((carve, carve + PAGE)));

        assert_eq!(l.reservation_offset(0, PAGE), Some(0));
        assert_eq!(l.guest_range_to_host(0, PAGE), Some(host.0));
        assert_eq!(
            l.reservation_offset((4 << 30) - PAGE, PAGE),
            Some((4 << 30) - PAGE)
        );
        assert_eq!(
            l.guest_range_to_host((4 << 30) - PAGE, PAGE),
            Some(host.1 - PAGE)
        );
        assert_eq!(l.reservation_offset(4 << 30, 1), None);
        assert_eq!(l.guest_range_to_host(4 << 30, 1), None);
        assert_eq!(l.reservation_offset(u64::MAX - 1, PAGE), None);

        let plain = FbLayout::plain(4 << 30);
        assert_eq!(plain.reservation_offset(PAGE, PAGE), Some(PAGE));
        assert_eq!(plain.guest_range_to_host(PAGE, PAGE), Some(PAGE));
        assert_eq!(plain.guest_range_to_host(4 << 30, 1), None);
        assert!(plain.zero_based().is_err());
    }

    /// A window source over host RAM that refuses windows above `max_len` and counts
    /// the mappings, standing in for the BAR1 windows of the reservation.
    struct RamWindows {
        max_len: usize,
        pages: std::sync::Arc<std::sync::Mutex<HostRamStore>>,
        maps: std::sync::Arc<std::sync::atomic::AtomicU64>,
    }

    struct RamWindow {
        offset: u64,
        len: usize,
        pages: std::sync::Arc<std::sync::Mutex<HostRamStore>>,
    }

    impl WindowBacking for RamWindow {
        fn offset(&self) -> u64 {
            self.offset
        }
        fn len(&self) -> usize {
            self.len
        }
        fn read(&self, off: u64, buf: &mut [u8]) {
            assert!(off >= self.offset && off + buf.len() as u64 <= self.offset + self.len as u64);
            self.pages.lock().unwrap().read(off, buf)
        }
        fn write(&self, off: u64, data: &[u8]) {
            assert!(off >= self.offset && off + data.len() as u64 <= self.offset + self.len as u64);
            self.pages.lock().unwrap().write(off, data)
        }
    }

    impl WindowSource for RamWindows {
        fn map(&mut self, offset: u64, len: usize) -> Result<Box<dyn WindowBacking>, u32> {
            if len > self.max_len {
                return Err(0x51);
            }
            self.maps.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(Box::new(RamWindow {
                offset,
                len,
                pages: self.pages.clone(),
            }))
        }
    }

    /// A window source whose windows count their flushes.
    struct CountingWindows {
        flushes: std::sync::Arc<std::sync::atomic::AtomicU64>,
        pages: std::sync::Arc<std::sync::Mutex<HostRamStore>>,
    }

    struct CountingWindow {
        inner: RamWindow,
        flushes: std::sync::Arc<std::sync::atomic::AtomicU64>,
    }

    impl WindowBacking for CountingWindow {
        fn offset(&self) -> u64 {
            self.inner.offset()
        }
        fn len(&self) -> usize {
            self.inner.len()
        }
        fn read(&self, off: u64, buf: &mut [u8]) {
            self.inner.read(off, buf)
        }
        fn write(&self, off: u64, data: &[u8]) {
            self.inner.write(off, data)
        }
        fn flush(&self) {
            self.flushes
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    impl WindowSource for CountingWindows {
        fn map(&mut self, offset: u64, len: usize) -> Result<Box<dyn WindowBacking>, u32> {
            Ok(Box::new(CountingWindow {
                inner: RamWindow {
                    offset,
                    len,
                    pages: self.pages.clone(),
                },
                flushes: self.flushes.clone(),
            }))
        }
    }

    /// The ordering rule of the fast ring path (launch.rs `FAST_ENV`): a store of the device
    /// through a window is always flushed before the next host doorbell; only a flush with
    /// nothing stored since the last one is skipped, and with the switch off every flush runs.
    #[test]
    fn fast_flush_never_skips_a_device_store() {
        use std::sync::atomic::Ordering::Relaxed;
        let (base, end) = (0xE900_0000u64, 0xE900_0000u64 + (64 << 20));
        let flushes = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let src = CountingWindows {
            flushes: flushes.clone(),
            pages: Default::default(),
        };
        let mut s = VramStore::with_budget(Box::new(src), base, end, 32 << 20, 2);
        crate::launch::set_fast_here(true);
        s.write(base + 0x1000, &1u32.to_le_bytes());
        s.write(base + (40 << 20), &2u32.to_le_bytes());
        s.flush();
        assert_eq!(flushes.load(Relaxed), 1, "one read behind the stores to both windows");
        s.flush();
        assert_eq!(flushes.load(Relaxed), 1, "nothing stored since: skipped");
        let mut b = [0u8; 4];
        s.read(base + 0x1000, &mut b);
        s.flush();
        assert_eq!(flushes.load(Relaxed), 1, "a read stores nothing");
        s.post(base + 0x2000, &3u32.to_le_bytes());
        s.flush();
        assert_eq!(flushes.load(Relaxed), 2, "a new store is drained again");
        // Ordered stores need no read-back of their own, but never cover an earlier store.
        assert!(!s.owes());
        s.post(base + 0x2000, &4u32.to_le_bytes());
        s.order(false);
        s.flush();
        assert_eq!(flushes.load(Relaxed), 2, "ordered: nothing left to wait for");
        s.write(base + 0x3000, &5u32.to_le_bytes());
        let owed = s.owes();
        s.post(base + 0x2000, &6u32.to_le_bytes());
        s.order(owed);
        s.flush();
        assert_eq!(flushes.load(Relaxed), 3, "the store before them is still drained");
        crate::launch::set_fast_here(false);
        s.flush();
        assert_eq!(flushes.load(Relaxed), 4, "switch off: every flush runs");
    }

    /// Words in two windows and outside the reservation: as if each had been read alone, with one
    /// read counted per window.
    #[test]
    fn words_of_one_window_are_read_together() {
        let (base, end) = (0xE900_0000u64, 0xE900_0000u64 + (64 << 20));
        let src = CountingWindows { flushes: Default::default(), pages: Default::default() };
        let mut s = VramStore::with_budget(Box::new(src), base, end, 32 << 20, 2);
        let at = [base + 0x1000, base + (40 << 20), base + 0x2008, 0x10_0000, base + (41 << 20), end - 4];
        for (i, pa) in at.into_iter().enumerate() {
            s.post(pa, &(i as u32 + 1).to_le_bytes());
        }
        let before = s.stats().reads;
        let mut got = [0; 6];
        s.read_dwords(&at, &mut got);
        assert_eq!(got, [1, 2, 3, 4, 5, 6]);
        assert_eq!(s.stats().reads - before, 3);
        s.read_dwords(&[], &mut []);
    }

    #[test]
    fn zero_based_vram_store_maps_descriptor_offsets_only() {
        let pages = std::sync::Arc::new(std::sync::Mutex::new(HostRamStore::default()));
        let maps = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let src = RamWindows {
            max_len: 2 << 20,
            pages: pages.clone(),
            maps: maps.clone(),
        };
        let mut store = VramStore::with_budget(Box::new(src), 0, 4 << 20, 2 << 20, 1);

        store.write(0x20_1000, &[0x5a]);
        assert_eq!(store.windows_held(), vec![(2 << 20, 2 << 20)]);
        let mut byte = [0];
        pages.lock().unwrap().read(0x20_1000, &mut byte);
        assert_eq!(byte, [0x5a]);
        let mapped = maps.load(std::sync::atomic::Ordering::Relaxed);

        // The fake WPR/outside backing stays separate. This must not map another piece
        // of the host reservation descriptor.
        store.write(0x40_1000, &[0xa5]);
        assert_eq!(maps.load(std::sync::atomic::Ordering::Relaxed), mapped);
        let mut outside = [0];
        store.read(0x40_1000, &mut outside);
        assert_eq!(outside, [0xa5]);
    }

    /// The first access itself can force 64 MiB down to 16 MiB. Its piece boundary must
    /// follow the window that was actually mapped, including when the access straddles it.
    /// Exercise fresh stores for both directions so neither path inherits an adapted size.
    #[test]
    fn an_adaptive_window_splits_each_first_access_at_its_actual_end() {
        let (base, end) = (0xE900_0000u64, 0x1_6900_0000u64);
        let make_store = |pages: std::sync::Arc<std::sync::Mutex<HostRamStore>>| {
            let src = RamWindows {
                max_len: 16 << 20,
                pages,
                maps: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            };
            VramStore::with_budget(Box::new(src), base, end, 64 << 20, 3)
        };
        let offset = (16 << 20) - 2;
        let straddle = base + offset;

        let read_pages = std::sync::Arc::new(std::sync::Mutex::new(HostRamStore::default()));
        read_pages.lock().unwrap().write(offset, &[5, 6, 7, 8]);
        let read_store = make_store(read_pages);
        let mut b = [0u8; 4];
        read_store.read(straddle, &mut b);
        assert_eq!(b, [5, 6, 7, 8]);
        assert_eq!(read_store.stats().map_failures, 2);
        assert_eq!(
            read_store.windows_held(),
            vec![(0, 16 << 20), (16 << 20, 16 << 20)]
        );

        let write_pages = std::sync::Arc::new(std::sync::Mutex::new(HostRamStore::default()));
        let mut write_store = make_store(write_pages);
        write_store.write(straddle, &[1, 2, 3, 4]);
        write_store.read(straddle, &mut b);

        assert_eq!(b, [1, 2, 3, 4]);
        assert_eq!(write_store.stats().map_failures, 2);
        assert_eq!(
            write_store.windows_held(),
            vec![(0, 16 << 20), (16 << 20, 16 << 20)]
        );
    }

    /// A refused map fails closed only up to the next pinned range. The following piece
    /// must advance into that mapping rather than stalling or filling its bytes with ones.
    #[test]
    fn a_failed_window_piece_advances_to_the_next_pinned_range() {
        let (base, end) = (0xE900_0000u64, 0x1_6900_0000u64);
        let pages = std::sync::Arc::new(std::sync::Mutex::new(HostRamStore::default()));
        let src = RamWindows {
            max_len: 0,
            pages: pages.clone(),
            maps: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        let mut s = VramStore::with_budget(Box::new(src), base, end, 2 << 20, 2);
        s.stall_limit.set(0);
        let pinned = 4 << 20;
        pages.lock().unwrap().write(pinned, &[7, 8]);
        assert!(s.pin_window(Box::new(RamWindow {
            offset: pinned,
            len: 2 << 20,
            pages,
        })));

        let mut b = [0u8; 4];
        s.read(base + pinned - 2, &mut b);

        assert_eq!(b, [0xFF, 0xFF, 7, 8]);
        let st = s.stats();
        assert_eq!((st.failed, st.map_failures, st.pinned), (1, 1, 1));
    }

    /// The BAR2 memfd's own windows: a BAR2 write-back maps a 2 MiB BAR2 window, the data
    /// accesses keep their window, and alternating between the two maps nothing more (with
    /// one data window, every switch used to remap). A data access inside a BAR2 window is
    /// served by it; a BAR2 access inside a data window by that one.
    #[test]
    fn bar2_accesses_map_their_own_windows_beside_the_data_window() {
        let (base, end) = (0xE900_0000u64, 0x1_6900_0000u64);
        let maps = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let src = RamWindows {
            max_len: usize::MAX,
            pages: std::sync::Arc::new(std::sync::Mutex::new(HostRamStore::default())),
            maps: maps.clone(),
        };
        let mut s = VramStore::with_budget(Box::new(src), base, end, 32 << 20, 1);
        let at = |mib: u64| base + (mib << 20);
        for _ in 0..3 {
            {
                let _why = ReadWhy::Bar2WriteBack.scope();
                s.write(at(100) + 0x10, &[0xAB]);
            }
            s.write(at(1), &[0xCD]);
        }
        let st = s.stats();
        assert_eq!((st.maps, st.bar2_maps, st.evictions), (1, 1, 0), "{st:?}");
        assert_eq!(maps.load(std::sync::atomic::Ordering::Relaxed), 2);
        // A data read inside the BAR2 window: served by it, no map.
        let mut b = [0u8; 1];
        s.read(at(100) + 0x10, &mut b);
        assert_eq!(b, [0xAB]);
        // A BAR2 load inside the data window: served by that one, no BAR2 window.
        {
            let _why = ReadWhy::Bar2Load.scope();
            s.read(at(1), &mut b);
        }
        assert_eq!(b, [0xCD]);
        let st = s.stats();
        assert_eq!((st.maps, st.bar2_maps, st.bar2_held), (1, 1, 1));
        // Five side regions with a budget of four: LRU among the side windows only. A
        // page-table read maps a side window too.
        for mib in [104, 108, 112, 116, 100] {
            let _why = ReadWhy::Bar2WriteBack.scope();
            s.write(at(mib), &[1]);
        }
        let st = s.stats();
        assert_eq!((st.maps, st.bar2_maps, st.bar2_evictions, st.bar2_held, st.held), (1, 6, 2, 4, 1));
        {
            let _why = ReadWhy::Tables.scope();
            s.read(at(200), &mut b);
        }
        let st = s.stats();
        assert_eq!((st.maps, st.bar2_maps, st.bar2_held, st.held), (1, 7, 4, 1), "a table read: a side window");
    }

    /// The host BAR1 floor refuses a BAR2 window: the BAR2 access takes the data window as
    /// before, and no BAR2 window is asked for in the back-off.
    #[test]
    fn a_refused_bar2_window_falls_back_to_the_data_window() {
        struct No2MiB(RamWindows);
        impl WindowSource for No2MiB {
            fn map(&mut self, offset: u64, len: usize) -> Result<Box<dyn WindowBacking>, u32> {
                if len == BAR2_WINDOW {
                    return Err(0x51);
                }
                self.0.map(offset, len)
            }
        }
        let (base, end) = (0xE900_0000u64, 0x1_6900_0000u64);
        let src = No2MiB(RamWindows {
            max_len: usize::MAX,
            pages: std::sync::Arc::new(std::sync::Mutex::new(HostRamStore::default())),
            maps: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        });
        let mut s = VramStore::with_budget(Box::new(src), base, end, 32 << 20, 1);
        for _ in 0..2 {
            let _why = ReadWhy::Bar2WriteBack.scope();
            s.write(base + (100 << 20), &[7]);
        }
        let mut b = [0u8; 1];
        s.read(base + (100 << 20), &mut b);
        assert_eq!(b, [7]);
        let st = s.stats();
        assert_eq!((st.bar2_maps, st.bar2_refused, st.maps, st.bar2_held), (0, 1, 1, 0), "{st:?}");
    }

    /// A window map counts for the tag of the access that needed it: a BAR2 write-back, a
    /// device data write (an untagged write), a page-table read; a hit maps nothing.
    #[test]
    fn window_maps_count_by_the_caller_that_needed_them() {
        let (base, end) = (0xE900_0000u64, 0x1_6900_0000u64);
        let src = RamWindows {
            max_len: usize::MAX,
            pages: std::sync::Arc::new(std::sync::Mutex::new(HostRamStore::default())),
            maps: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        let mut s = VramStore::with_budget(Box::new(src), base, end, 2 << 20, 1);
        let count = |name: &str| vram_maps_by_why().into_iter().find(|(n, _)| *n == name).unwrap().1;
        let (wb, data, tables) = (count("BAR2 write-backs"), count("device data writes"), count("page tables"));
        {
            let _why = ReadWhy::Bar2WriteBack.scope();
            s.write(base, &[1]);
            s.write(base + 8, &[2]);
        }
        {
            let _why = ReadWhy::DataWrite.scope_if_untagged();
            s.write(base + (8 << 20), &[3]);
        }
        {
            let _why = ReadWhy::Tables.scope();
            let _inner = ReadWhy::DataWrite.scope_if_untagged();
            let mut b = [0u8; 1];
            s.read(base + (16 << 20), &mut b);
        }
        // Other tests of this process may map windows too: at least, never fewer.
        assert!(count("BAR2 write-backs") > wb);
        assert!(count("device data writes") > data);
        assert!(count("page tables") > tables, "an inner untagged scope keeps the tag");
    }

    /// The BAR1 pool's own dma-buf mapping pinned in the VRAM store (bar1-pool.md §12):
    /// accesses inside it never map or evict an LRU window; an access that straddles its
    /// edge is split; the bytes are the same VRAM as through the windows.
    #[test]
    fn a_pinned_window_serves_its_range_without_the_lru_windows() {
        let (base, end) = (0xE900_0000u64, 0x1_E900_0000u64);
        let pages = std::sync::Arc::new(std::sync::Mutex::new(HostRamStore::default()));
        let maps = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let src = RamWindows {
            max_len: 32 << 20,
            pages: pages.clone(),
            maps: maps.clone(),
        };
        let mut s = VramStore::with_budget(Box::new(src), base, end, 32 << 20, 2);
        // The pool: 64 MiB at reservation offset 0x4000_0000 (two window sizes).
        let (poff, plen) = (0x4000_0000u64, 64usize << 20);
        assert!(s.pin_window(Box::new(RamWindow {
            offset: poff,
            len: plen,
            pages: pages.clone(),
        })));
        s.write(base + 0x1000, &[7; 8]);
        let m0 = maps.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(m0, 1);
        let mut b = [0u8; 8];
        for k in 0..64u64 {
            let a = base + poff + k * (1 << 20);
            s.write(a, &k.to_le_bytes());
            s.read(a, &mut b);
            assert_eq!(u64::from_le_bytes(b), k);
        }
        assert_eq!(maps.load(std::sync::atomic::Ordering::Relaxed), m0, "no window for the pool");
        assert_eq!(s.windows_held(), vec![(0, 32 << 20)]);
        assert_eq!(s.stats().pinned, 128);
        // A read across the pinned range's lower edge: one window piece, one pinned piece.
        let edge = base + poff - 4;
        s.write(edge, &[1, 2, 3, 4, 5, 6, 7, 8]);
        s.read(edge, &mut b);
        assert_eq!(b, [1, 2, 3, 4, 5, 6, 7, 8]);
        // The same VRAM: what the pinned window wrote is what a window reads.
        let mut q = [0u8; 8];
        pages.lock().unwrap().read(poff + (5 << 20), &mut q);
        assert_eq!(u64::from_le_bytes(q), 5);
        // The window below the pool never reaches into it.
        assert!(s.windows_held().iter().all(|(o, l)| o + *l as u64 <= poff || *o >= poff + plen as u64));
    }

    /// A masked write across several windows stores exactly the marked bytes, and counts
    /// as one write; over a private page or past the FB's end it writes nothing.
    #[test]
    fn a_masked_write_stores_the_marked_bytes_and_nothing_else() {
        let (base, end) = (0xE900_0000u64, 0x1_E900_0000u64);
        let src = RamWindows {
            max_len: 2 << 20,
            maps: Default::default(),
            pages: Default::default(),
        };
        let l = FbLayout::reserved(4 << 30, 8 << 30, base, end).unwrap();
        let mut fb = FakeFb::for_layout(&l).with_store(Box::new(VramStore::new(Box::new(src), base, end)));
        // 16-byte elements with their upper half NO_WRITE, over a window's end; then odd runs.
        for (pa, len, marked) in [
            (base + (2 << 20) - 0x1008, 0x2010usize, (|i: usize| i % 16 < 8) as fn(usize) -> bool),
            (base + 0x33, 0x1234, |i| i % 7 < 3 || i > 0x1230),
            (base + 0x5000, 0x40, |_| false),
            (base + 0x6000, 0x40, |_| true),
        ] {
            let old: Vec<u8> = (0..len).map(|i| (i * 31 + 7) as u8).collect();
            let new: Vec<u8> = (0..len).map(|i| (i * 13 + 5) as u8).collect();
            let mask: Vec<bool> = (0..len).map(marked).collect();
            assert!(fb.write(pa, &old));
            let writes = fb.vram_stats().unwrap().writes;
            assert!(fb.write_guest_masked(pa, &new, &mask));
            assert_eq!(fb.vram_stats().unwrap().writes, writes + 1);
            let mut got = vec![0u8; len];
            assert!(fb.read(pa, &mut got));
            for i in 0..len {
                assert_eq!(got[i], if mask[i] { new[i] } else { old[i] }, "byte {i} at {pa:#x}");
            }
        }
        assert!(!fb.write_guest_masked(fb.size() - 8, &[0; 16], &[true; 16]), "past the end of the FB");
        fb.set_private(vec![(base + 0x7000, base + 0x8000)]);
        assert!(!fb.write_guest_masked(base + 0x6ff8, &[1; 16], &[true; 16]), "over a private page");
        let mut below = [0u8; 8];
        assert!(fb.read(base + 0x6ff8, &mut below));
        assert_eq!(below, [0; 8], "nothing is written, not even below it");
        assert_eq!(marked_runs(&[]).count(), 0);
        assert_eq!(marked_runs(&[true, false, false, true, true]).collect::<Vec<_>>(), [(0, 1), (3, 5)]);
    }

    #[test]
    fn vram_store_windows_are_lru_and_size_adapts() {
        let (base, end) = (0xE900_0000u64, 0x1_E900_0000u64);
        let pages = std::sync::Arc::new(std::sync::Mutex::new(HostRamStore::default()));
        let maps = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        // The host grants at most 16 MiB per window: 64 and 32 are refused first.
        let src = RamWindows {
            max_len: 16 << 20,
            pages: pages.clone(),
            maps: maps.clone(),
        };
        let mut s = VramStore::with_budget(Box::new(src), base, end, 64 << 20, 3);
        s.write(base + 0x300000, &0xA5A5_1234u32.to_le_bytes());
        let mut b = [0u8; 4];
        s.read(base + 0x300000, &mut b);
        assert_eq!(u32::from_le_bytes(b), 0xA5A5_1234);
        assert_eq!(s.stats().map_failures, 2);
        assert_eq!(s.windows_held(), vec![(0, 16 << 20)]);
        // A write straddling two windows.
        let straddle = base + (16 << 20) - 2;
        s.write(straddle, &[1, 2, 3, 4]);
        s.read(straddle, &mut b);
        assert_eq!(b, [1, 2, 3, 4]);
        assert_eq!(s.windows_held().len(), 2);
        // Three more windows: the least recently used (window 0) goes first.
        for k in 2..5u64 {
            s.write(base + k * (16 << 20), &[k as u8]);
        }
        assert_eq!(s.windows_held().len(), 3);
        assert_eq!(s.stats().evictions, 2);
        assert!(!s.windows_held().iter().any(|(o, _)| *o == 0));
        // Window 0 comes back on demand with its data intact (it is the same VRAM).
        s.read(base + 0x300000, &mut b);
        assert_eq!(u32::from_le_bytes(b), 0xA5A5_1234);
        // Outside the reservation: host RAM, no window.
        s.write(0x1_FFF0_0000, &[9, 9]);
        s.read(0x1_FFF0_0000, &mut b[..2]);
        assert_eq!(&b[..2], &[9, 9]);
        assert_eq!(s.pages_touched(), 1);
        // The last byte of the reservation, and a range that crosses its end.
        s.write(end - 4, &[7, 7, 7, 7, 8, 8]);
        s.read(end - 4, &mut [0u8; 6][..]);
        let mut six = [0u8; 6];
        s.read(end - 4, &mut six);
        assert_eq!(six, [7, 7, 7, 7, 8, 8]);
        let st = s.stats();
        assert!(st.maps >= 5 && st.writes == 7 && st.reads == 6, "{st:?}");

        // Through FakeFb, with the filter hook seeing every write.
        struct Count(std::sync::Arc<std::sync::atomic::AtomicU64>);
        impl WriteFilter for Count {
            fn before_write(&mut self, _pa: u64, data: &[u8]) {
                self.0
                    .fetch_add(data.len() as u64, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let l = FbLayout::reserved(4 << 30, 8 << 30, base, end).unwrap();
        let mut fb = FakeFb::for_layout(&l).with_store(Box::new(s));
        fb.set_write_filter(Box::new(Count(seen.clone())));
        assert!(fb.write_u64(base + 0x1000, 0x1122_3344_5566_7788));
        assert_eq!(fb.read_u64(base + 0x1000), Some(0x1122_3344_5566_7788));
        assert_eq!(seen.load(std::sync::atomic::Ordering::Relaxed), 8);
        assert!(fb.vram_stats().is_some());
    }

    /// A host BAR1 with room for `room` windows at a time: a map beyond that is refused
    /// until a window is dropped (the shared-BAR1 case of P20).
    struct TightBar1 {
        live: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        room: usize,
        pages: std::sync::Arc<std::sync::Mutex<HostRamStore>>,
    }

    struct TightWindow {
        inner: RamWindow,
        live: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Drop for TightWindow {
        fn drop(&mut self) {
            self.live.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl WindowBacking for TightWindow {
        fn offset(&self) -> u64 {
            self.inner.offset()
        }
        fn len(&self) -> usize {
            self.inner.len()
        }
        fn read(&self, off: u64, buf: &mut [u8]) {
            self.inner.read(off, buf)
        }
        fn write(&self, off: u64, data: &[u8]) {
            self.inner.write(off, data)
        }
    }

    impl WindowSource for TightBar1 {
        fn map(&mut self, offset: u64, len: usize) -> Result<Box<dyn WindowBacking>, u32> {
            use std::sync::atomic::Ordering::SeqCst;
            if self.live.load(SeqCst) >= self.room {
                return Err(0x51);
            }
            self.live.fetch_add(1, SeqCst);
            Ok(Box::new(TightWindow {
                inner: RamWindow {
                    offset,
                    len,
                    pages: self.pages.clone(),
                },
                live: self.live.clone(),
            }))
        }
    }

    /// A device takes all its windows at start or is refused.
    #[test]
    fn a_store_holds_its_whole_share_or_says_so() {
        use std::sync::atomic::Ordering::SeqCst;
        for (mib, room, fits) in [(512u64, 4, true), (512, 3, false), (4096, 12, true), (4096, 11, false)] {
            let live = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let pages = std::sync::Arc::new(std::sync::Mutex::new(HostRamStore::default()));
            let src = TightBar1 { live: live.clone(), room, pages };
            let s = VramStore::new(Box::new(src), 1 << 32, (1 << 32) + (mib << 20));
            let mut fb = FakeFb::new(4 << 20).with_store(Box::new(s));
            assert_eq!(fb.hold_windows().is_ok(), fits, "{mib} MiB, room for {room}");
            if fits {
                let mut fresh = FakeFb::new(4 << 20);
                fb.carry_store(&mut fresh);
                drop(fb);
                assert_eq!(live.load(SeqCst), room, "a reset gives nothing back");
            }
        }
        assert_eq!((bar1_windows(512 << 20), bar1_windows(4 << 30)), (12 << 20, 40 << 20));
    }

    /// At the budget the store gives a window back before it maps the next one: a host
    /// with room for exactly the budget never refuses a switch (before, every switch
    /// asked for one window more than the budget for a moment).
    #[test]
    fn a_window_switch_never_holds_more_than_the_budget() {
        use std::sync::atomic::Ordering::SeqCst;
        let (base, end) = (0xE900_0000u64, 0x1_6900_0000u64);
        let live = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pages = std::sync::Arc::new(std::sync::Mutex::new(HostRamStore::default()));
        let src = TightBar1 {
            live: live.clone(),
            room: 2,
            pages,
        };
        let mut s = VramStore::with_budget(Box::new(src), base, end, 32 << 20, 2);
        for k in 0..20u64 {
            s.write(base + (k % 5) * (32 << 20), &[k as u8]);
            assert!(live.load(SeqCst) <= 2);
        }
        let st = s.stats();
        assert_eq!(st.map_failures, 0);
        assert_eq!(st.held, 2);
        assert_eq!(st.evictions, st.maps - 2);
    }

    #[test]
    fn shutdown_releases_lru_and_pinned_windows_once_and_keeps_counters() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        struct CountWindow {
            offset: u64,
            len: usize,
            live: std::sync::Arc<AtomicUsize>,
            flushes: std::sync::Arc<AtomicUsize>,
        }
        impl Drop for CountWindow {
            fn drop(&mut self) {
                self.live.fetch_sub(1, SeqCst);
            }
        }
        impl WindowBacking for CountWindow {
            fn offset(&self) -> u64 {
                self.offset
            }
            fn len(&self) -> usize {
                self.len
            }
            fn read(&self, _off: u64, buf: &mut [u8]) {
                buf.fill(0);
            }
            fn write(&self, _off: u64, _data: &[u8]) {}
            fn flush(&self) {
                self.flushes.fetch_add(1, SeqCst);
            }
        }
        struct CountSource {
            live: std::sync::Arc<AtomicUsize>,
            released: std::sync::Arc<AtomicUsize>,
            live_when_released: std::sync::Arc<std::sync::Mutex<Vec<usize>>>,
            flushes: std::sync::Arc<AtomicUsize>,
        }
        impl WindowSource for CountSource {
            fn map(&mut self, offset: u64, len: usize) -> Result<Box<dyn WindowBacking>, u32> {
                self.live.fetch_add(1, SeqCst);
                Ok(Box::new(CountWindow {
                    offset,
                    len,
                    live: self.live.clone(),
                    flushes: self.flushes.clone(),
                }))
            }
            fn released(&mut self, len: usize) {
                self.live_when_released
                    .lock()
                    .unwrap()
                    .push(self.live.load(SeqCst));
                self.released.fetch_add(len, SeqCst);
            }
        }

        let live = std::sync::Arc::new(AtomicUsize::new(0));
        let released = std::sync::Arc::new(AtomicUsize::new(0));
        let live_when_released = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let flushes = std::sync::Arc::new(AtomicUsize::new(0));
        let src = CountSource {
            live: live.clone(),
            released: released.clone(),
            live_when_released: live_when_released.clone(),
            flushes: flushes.clone(),
        };
        let mut fb = FakeFb::new(4 << 20).with_store(Box::new(VramStore::with_budget(
            Box::new(src), 0, 4 << 20, 2 << 20, 2,
        )));
        fb.write(0, &[1]);
        fb.write(2 << 20, &[2]);
        live.fetch_add(1, SeqCst);
        assert!(fb.pin_store_window(Box::new(CountWindow {
            offset: 0,
            len: 4096,
            live: live.clone(),
            flushes: flushes.clone(),
        })));
        let before = fb.vram_stats().unwrap();
        assert_eq!((before.maps, before.held, live.load(SeqCst)), (2, 2, 3));

        fb.shutdown();
        let after = fb.vram_stats().unwrap();
        assert_eq!(after.maps, before.maps);
        assert_eq!(after.held, 0);
        assert_eq!(live.load(SeqCst), 0);
        assert_eq!(released.load(SeqCst), 4 << 20);
        assert_eq!(*live_when_released.lock().unwrap(), vec![2, 1]);
        assert_eq!(flushes.load(SeqCst), 3);

        fb.shutdown();
        assert_eq!(live.load(SeqCst), 0);
        assert_eq!(released.load(SeqCst), 4 << 20);
        assert_eq!(flushes.load(SeqCst), 3);
    }

    #[test]
    fn a_refused_window_evicts_our_own_then_fails_closed_and_cools_down() {
        use std::sync::atomic::Ordering::SeqCst;
        let (base, end) = (0xE900_0000u64, 0x1_6900_0000u64);
        let live = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pages = std::sync::Arc::new(std::sync::Mutex::new(HostRamStore::default()));
        // Budget 3 windows, but the host has room for only 1 (the others' windows).
        let src = TightBar1 {
            live: live.clone(),
            room: 1,
            pages: pages.clone(),
        };
        let mut s = VramStore::with_budget(Box::new(src), base, end, 32 << 20, 3);
        for k in 0..6u64 {
            s.write(base + k * (32 << 20), &[k as u8 + 1]);
        }
        let mut b = [0u8; 1];
        for k in 0..6u64 {
            s.read(base + k * (32 << 20), &mut b);
            assert_eq!(b[0], k as u8 + 1, "window {k}");
        }
        // The window size never shrank and the store never held more than the host allows.
        assert_eq!(s.windows_held().len(), 1);
        assert_eq!(s.windows_held()[0].1, 32 << 20);
        assert!(live.load(SeqCst) <= 1);
        assert_eq!(s.stats().stalls, 0);
        // No room at all: the access stalls STALL_TRIES times, then fails closed (read:
        // all-ones), and within the cool-down no map reaches the host.
        let src = TightBar1 {
            live: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            room: 0,
            pages,
        };
        let mut s = VramStore::with_budget(Box::new(src), base, end, 2 << 20, 2);
        s.write(base, &[1]);
        let st = s.stats();
        assert_eq!((st.stalls, st.failed, st.map_failures), (STALL_TRIES, 1, STALL_TRIES + 1));
        for _ in 0..100 {
            s.read(base + 0x1000, &mut b);
            assert_eq!(b[0], 0xFF);
        }
        let st = s.stats();
        assert_eq!((st.failed, st.map_failures), (101, STALL_TRIES + 1), "no map in the cool-down");
    }
}
