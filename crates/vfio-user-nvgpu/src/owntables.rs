// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Page tables of the device's own for the shadow VA spaces (`LEA_OWN_TABLES=1`, off by
//! default; Turing).
//!
//! `RM_MAP_MEMORY_DMA` costs 32 us a call, and scattered guest pages need one call each. Here the
//! shadow writes the PTEs into VRAM itself and pays one TLB invalidate per sync: 16384 pages in
//! about 100 us (examples/own-tables-probe.rs, which proved it with a graphics channel on
//! 620.85.02). The host RM stays unmodified:
//!
//! - The VA space is `SHARED_MANAGEMENT`: the RM manages [`RM_VA`] to `+` [`RM_SIZE`] only and
//!   maps its context buffers there. `DMA_SET_PAGE_DIRECTORY` moves the root into memory of ours.
//! - The split is meant to be per root entry (128 TiB), but the guest and the context buffers both
//!   need root entry 0. So that entry points at a PD2 of ours, which holds a copy of the RM's only
//!   entry ([`RM_SLOT`], 256 GiB) next to ours. The RM keeps that entry while the VA space lives:
//!   the server RM's reservation lies under it. The PD1 there is the RM's; behind the entries of
//!   its own 8 GiB ours are added through a copy engine, as nothing maps that table for the CPU.
//!
//! The price: the RM no longer checks what is mapped. Every PTE comes from [`Host::backing`],
//! which takes a host object the filter resolved (shadow.rs `resolve_leaf`) and checks the range
//! against that object again. The tables lie outside the guest's VRAM, so no guest can map them.
//!
//! Sparse VA reads zero without a fault: an invalid entry with the volatile bit, at any level
//! (kern_gmmu_gm200.c).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nvrm_abi::nvgpu::nvos32_attr;
use nvrm_abi::sys;
use nvrm_client::mem::CpuMap;

use crate::compslice;
use crate::hostmem::{HostMemory, Window};

/// `LEA_OWN_TABLES=1`: shadow VA spaces on tables of ours.
pub const ENV: &str = "LEA_OWN_TABLES";

/// The RM's part of a VA space: the fourth PD2 entry, so below 2^40. The context's address loses
/// its upper bits: with it at 2^46 + 0xbe000 FECS read 0xbe000 (host Xid 44, 2026-12-23).
pub const RM_VA: u64 = (RM_SLOT as u64) << PD2_SHIFT;
pub const RM_SIZE: u64 = 8 << 30;
/// The PD2 entry the RM's part lies under. The RM's PD1 stays there: its first entries are the
/// RM's, ours go behind them (`Tables::rm_pd1`). CUDA allocates downwards from 896 GiB, so the
/// slot cannot be the RM's whole (host Xid 31 at 0xdf_fdfe_0000, 2026-12-23).
pub const RM_SLOT: usize = 3;
/// The VA no guest leaf can have here.
pub const RM_RANGE: (u64, u64) = (RM_VA, RM_VA + RM_SIZE);

const PD2_SHIFT: u32 = 38;
const PD1_SHIFT: u32 = 29;
const UNIT: u64 = 2 << 20;
const BIG: u64 = 64 << 10;
const PAGE: u64 = 4096;
/// The end of the VA under root entry 0.
const VA_END: u64 = 1 << 47;

const NO_MEMORY: u32 = 0x51;
const NOT_SUPPORTED: u32 = 0x56;
const INVALID_ADDRESS: u32 = 0x1E;
const INVALID_STATE: u32 = 0x40;

// Entries (dev_mmu.h, NV_MMU_VER2).
const VALID: u64 = 1;
const VOLATILE: u64 = 1 << 3;
/// An invalid entry with the volatile bit; of a dual PDE its low (big) half.
const SPARSE: u64 = VOLATILE;

/// A PDE of a table in VRAM. The big half of a dual PDE has the address in units of 256 bytes at
/// bit 4, every other PDE in units of 4 KiB at bit 8: the same bits.
fn pde(pa: u64) -> u64 {
    1 << 1 | pa >> 4
}

/// The VRAM table a PDE points at.
fn pde_target(e: u64) -> Option<u64> {
    ((e >> 1) & 3 == 1).then_some(((e >> 8) & 0x1FF_FFFF) << 12)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aperture {
    Video,
    SysCoherent,
    SysNonCoherent,
}

/// Where a mapping's bytes lie, as the GMMU addresses them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Backing {
    pub aperture: Aperture,
    pub pa: u64,
}

/// How a page is mapped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attr {
    pub kind: u8,
    /// System memory the card's L2 may keep.
    pub cached: bool,
    /// The access that faults (ptcache.rs `PROT_*`).
    pub prot: u8,
}

impl Attr {
    pub const fn of(kind: u8) -> Self {
        Attr { kind, cached: false, prot: 0 }
    }
}

/// The PTE of the page of `size` bytes at `b`. System memory is volatile unless `cached`, as the
/// RM maps it. A compressible kind in VRAM carries the comptag line of its own page
/// (compslice.rs, 1:1 mode).
fn pte(b: Backing, size: u64, a: Attr) -> u64 {
    let aperture = match b.aperture {
        Aperture::Video => 0,
        Aperture::SysCoherent => 2,
        Aperture::SysNonCoherent => 3,
    };
    let mut e = VALID | aperture << 1 | u64::from(a.prot & 3) << 6 | (b.pa >> 12) << 8 | u64::from(a.kind) << 56;
    if aperture != 0 {
        e |= if a.cached { 0 } else { VOLATILE };
    } else if compslice::compressible(a.kind) {
        e |= u64::from(compslice::comptag_line(b.pa & !(size.max(BIG) - 1))) << 36;
    }
    e
}

/// MEM_OP_A..D (clc46f.h) with TLB_INVALIDATE_REPLAY CANCEL_VA_GLOBAL for every access type.
fn cancel_push(pdb: u64, va: u64, veid: u16) -> [u32; 5] {
    let (page, pdb) = (va >> 12, pdb >> 12);
    [
        inc(0x28, 4),
        (page as u32) << 12 | 1 << 11 | (64 + u32::from(veid)) & 0x7F, // no SYSMEMBAR, MMU engine
        (page >> 20) as u32,
        (pdb as u32) << 12 | 7 << 7 | 5 << 2,
        0xA << 27 | (pdb >> 20) as u32 & 0x7FF_FFFF,
    ]
}

/// VRAM as the CPU writes it.
pub trait Store: Send {
    /// Posted stores; [`Store::flush`] orders them before what the GPU is told next.
    fn post(&self, off: u64, data: &[u8]) -> Result<(), String>;
    /// Drain the stores to the card and read the first qword back.
    fn flush(&self) -> u64;
}

impl Store for Window {
    fn post(&self, off: u64, data: &[u8]) -> Result<(), String> {
        Window::post(self, off, data);
        Ok(())
    }

    fn flush(&self) -> u64 {
        Window::flush(self);
        let mut b = [0; 8];
        self.read(self.offset, &mut b);
        u64::from_le_bytes(b)
    }
}

/// A piece of VRAM for tables, zeroed.
pub struct Chunk {
    pub handle: u32,
    pub pa: u64,
    pub len: u64,
    pub mem: Box<dyn Store>,
}

/// What the tables need from the host.
pub trait Host {
    /// Zeroed VRAM of at least `len` bytes.
    fn table_chunk(&mut self, _len: u64) -> Result<Chunk, u32> {
        Err(NOT_SUPPORTED)
    }
    /// Take the chunks of a VA space that is gone.
    fn return_chunks(&mut self, _chunks: Vec<Chunk>) {}
    /// Drop every TLB entry of the VA space rooted at `root`, and wait for it.
    fn invalidate_root(&self, _root: u64) -> Result<(), String> {
        Err("no page tables of our own on this host".into())
    }
    /// End the accesses that wait at `va` below the root as errors (uvmhost.rs).
    fn cancel_fault(&self, _root: u64, _va: u64, _veid: u16) -> Result<(), String> {
        Err("no page tables of our own on this host".into())
    }
    /// The bytes `[off, off + len)` of host object `h_mem`: `None` unless they lie in the guest's
    /// VRAM or in one registered piece of guest RAM.
    fn backing(&self, _h_mem: u32, _off: u64, _len: u64, _snoop: bool) -> Option<Backing> {
        None
    }
}

/// The level of a table, by what its entries cover.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    /// 32 PTEs of 64 KiB, 256 bytes.
    Big,
    /// 512 PTEs of 4 KiB.
    Small,
    /// 256 dual PDEs: qword `2 * i` the big half (or a 2 MiB PTE), `2 * i + 1` the small half.
    Pd0,
    Pd1,
    Pd2,
}

struct Table {
    level: Level,
    /// The index in [`Tables::chunks`], or [`RM_PD1`].
    chunk: usize,
    off: u64,
    pa: u64,
    /// What the CPU wrote or will write at the next commit: BAR1 reads are slow.
    e: Vec<u64>,
    /// The tables below, by qword; 0 for none (index 0 is the PD2).
    kids: Vec<u32>,
    used: u32,
    /// The qwords `[lo, hi)` not in VRAM yet.
    dirty: Option<(usize, usize)>,
    /// Below the context buffers' range: the card saves channels there whatever becomes of them.
    context: bool,
}

/// Counters for the summary.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub ptes: u64,
    pub commits: u64,
    pub commit_us: u64,
    pub invalidate_us: u64,
    /// Valid PTEs replaced by others without an unmap: the shadow never does that.
    pub replaced: u64,
    /// The RM wrote root entry 0 behind our back.
    pub root_rewritten: u64,
}

/// The [`Table::chunk`] of the RM's PD1.
const RM_PD1: usize = usize::MAX;

/// The tables of one VA space.
pub struct Tables {
    root: u64,
    /// The RM's PD1 under entry [`RM_SLOT`]. The RM writes the entries of its own part one by one
    /// and knows of no VA behind it, so the others are ours. `None`: a VA space without the RM's
    /// part ([`Tables::external`]).
    rm_pd1: Option<Box<dyn Store>>,
    /// The RM's own root entry 0, given back before the VA space goes.
    theirs: u64,
    chunks: Vec<Chunk>,
    tables: Vec<Table>,
    /// Zeroed tables no entry points at, of 4 KiB and of 256 bytes.
    free: Vec<u32>,
    free_big: Vec<u32>,
    /// Tables taken out since the last commit: the GMMU may still walk them.
    limbo: Vec<u32>,
    /// Pages never used yet: `(chunk, offset)`.
    pages: Vec<(usize, u64)>,
    dirty: Vec<u32>,
    /// The shadow's virtual objects by start: `(end, handle, sparse)`.
    objects: BTreeMap<u64, (u64, u32, bool)>,
    /// The context buffers in [`RM_RANGE`] of a VA space without the RM's part, start to end.
    contexts: BTreeMap<u64, u64>,
    /// [`Tables::flood`].
    flooded: bool,
    starts: std::collections::HashMap<u32, u64>,
    next: u32,
    pub stats: Stats,
}

/// The first chunk of a VA space. Later ones double up to [`CHUNK_MAX`].
const CHUNK: u64 = 256 << 10;
pub const CHUNK_MAX: u64 = 2 << 20;
/// Handles of the shadow's virtual objects; they never reach the RM.
const OBJECT_BASE: u32 = 0x0F00_0000;

impl Tables {
    /// Take over a VA space whose root the RM moved to the start of `first`: `theirs` is the root
    /// entry 0 the RM wrote, `rm_pd2` the table it points at, `rm_pd1` the one under that.
    /// Nothing walks the tables yet; the caller commits before a channel exists.
    pub fn new(first: Chunk, theirs: u64, rm_pd2: &[u64], rm_pd1: Box<dyn Store>) -> Result<Self, String> {
        let pa = rm_pd1_of(rm_pd2)?;
        let (mut t, pd2) = Self::rooted(first, theirs, Some(rm_pd1));
        t.set(pd2, RM_SLOT, rm_pd2[RM_SLOT]);
        t.tables.push(Table {
            level: Level::Pd1,
            chunk: RM_PD1,
            off: 0,
            pa,
            e: vec![0; 512],
            kids: vec![0; 512],
            // The RM's entries: the table is never empty, so it is never taken out.
            used: 1,
            dirty: None,
            context: false,
        });
        t.tables[pd2 as usize].kids[RM_SLOT] = t.tables.len() as u32 - 1;
        Ok(t)
    }

    /// The tables of a VA space the RM has no part in (`IS_EXTERNALLY_OWNED`). [`RM_RANGE`] stays
    /// closed to the guest: the context buffers go there ([`Tables::place_context`]).
    pub fn external(first: Chunk) -> Self {
        Self::rooted(first, 0, None).0
    }

    /// Tables with the root in the first page of `first`, and its PD2.
    fn rooted(first: Chunk, theirs: u64, rm_pd1: Option<Box<dyn Store>>) -> (Self, u32) {
        let mut t = Tables {
            root: first.pa,
            rm_pd1,
            theirs,
            // The root has the first page.
            pages: (1..first.len / PAGE).rev().map(|i| (0, i * PAGE)).collect(),
            chunks: vec![first],
            tables: Vec::new(),
            free: Vec::new(),
            free_big: Vec::new(),
            limbo: Vec::new(),
            dirty: Vec::new(),
            objects: BTreeMap::new(),
            contexts: BTreeMap::new(),
            flooded: false,
            starts: Default::default(),
            next: OBJECT_BASE,
            stats: Stats::default(),
        };
        let pd2 = t.carve(Level::Pd2);
        (t, pd2)
    }

    pub fn root(&self) -> u64 {
        self.root
    }

    /// Whether the card does not know the last changes yet.
    pub fn owed(&self) -> bool {
        !self.dirty.is_empty() || !self.limbo.is_empty()
    }

    /// `own tables: ...` for the summary.
    pub fn line(&self) -> String {
        let s = &self.stats;
        let free = self.free.len() + self.free_big.len() + self.limbo.len();
        format!(
            "own tables: {} table(s) in {} KiB of VRAM, {} PTEs written, {} commit(s) in {} us ({} us of them TLB invalidates), {} valid PTE(s) replaced, root entry rewritten by the RM {} time(s)",
            self.tables.len() - free,
            self.chunks.iter().map(|c| c.len).sum::<u64>() >> 10,
            s.ptes,
            s.commits,
            s.commit_us,
            s.invalidate_us,
            s.replaced,
            s.root_rewritten
        )
    }

    // ---- tables ----------------------------------------------------------------------

    fn push_table(&mut self, level: Level, chunk: usize, off: u64) -> u32 {
        let n = if level == Level::Big { 32 } else { 512 };
        self.tables.push(Table {
            level,
            chunk,
            off,
            pa: self.chunks[chunk].pa + off,
            e: vec![0; n],
            kids: Vec::new(),
            used: 0,
            dirty: None,
            context: false,
        });
        self.tables.len() as u32 - 1
    }

    /// A table of a page never used: the caller made sure there is one.
    fn carve(&mut self, level: Level) -> u32 {
        let (chunk, off) = self.pages.pop().expect("a free page");
        if level == Level::Big {
            for i in (1..16).rev() {
                let t = self.push_table(level, chunk, off + 256 * i);
                self.free_big.push(t);
            }
        }
        let t = self.push_table(level, chunk, off);
        self.revive(t, level);
        t
    }

    fn revive(&mut self, t: u32, level: Level) {
        let t = &mut self.tables[t as usize];
        t.level = level;
        t.context = false;
        t.kids = if level >= Level::Pd0 { vec![0; 512] } else { Vec::new() };
    }

    /// A table with every entry invalid, or all of it sparse.
    fn alloc<H: Host>(&mut self, h: &mut H, level: Level, sparse: bool) -> Result<u32, u32> {
        let reuse = if level == Level::Big { self.free_big.pop() } else { self.free.pop() };
        let t = match reuse {
            Some(t) => {
                self.revive(t, level);
                t
            }
            None => {
                if self.pages.is_empty() {
                    let have: u64 = self.chunks.iter().map(|c| c.len).sum();
                    let c = h.table_chunk(have.clamp(CHUNK, CHUNK_MAX))?;
                    let at = self.chunks.len();
                    self.pages.extend((0..c.len / PAGE).rev().map(|i| (at, i * PAGE)));
                    self.chunks.push(c);
                }
                self.carve(level)
            }
        };
        if sparse {
            let step = if level == Level::Pd0 { 2 } else { 1 };
            for i in (0..self.tables[t as usize].e.len()).step_by(step) {
                self.set(t, i, SPARSE);
            }
        }
        Ok(t)
    }

    fn get(&self, t: u32, i: usize) -> u64 {
        self.tables[t as usize].e[i]
    }

    fn kid(&self, t: u32, i: usize) -> Option<u32> {
        Some(self.tables[t as usize].kids[i]).filter(|k| *k != 0)
    }

    fn set(&mut self, t: u32, i: usize, v: u64) {
        let tb = &mut self.tables[t as usize];
        let old = std::mem::replace(&mut tb.e[i], v);
        if old == v {
            return;
        }
        tb.used = tb.used + u32::from(v != 0) - u32::from(old != 0);
        tb.dirty = match tb.dirty {
            Some((lo, hi)) => Some((lo.min(i), hi.max(i + 1))),
            None => {
                self.dirty.push(t);
                Some((i, i + 1))
            }
        };
    }

    /// Entry `i` of directory `t` becomes `v`, which points at no table: the one below goes.
    fn cut(&mut self, t: u32, i: usize, v: u64) {
        let kid = std::mem::take(&mut self.tables[t as usize].kids[i]);
        self.set(t, i, v);
        if kid != 0 {
            self.retire(kid);
        }
    }

    /// Clear table `t` and all below it. They are used again after the next invalidate.
    fn retire(&mut self, t: u32) {
        for k in std::mem::take(&mut self.tables[t as usize].kids) {
            if k != 0 {
                self.retire(k);
            }
        }
        for i in 0..self.tables[t as usize].e.len() {
            self.set(t, i, 0);
        }
        self.limbo.push(t);
    }

    fn hang<H: Host>(&mut self, h: &mut H, t: u32, i: usize, level: Level, sparse: bool) -> Result<u32, u32> {
        let k = self.alloc(h, level, sparse)?;
        self.tables[t as usize].kids[i] = k;
        let to = pde(self.tables[k as usize].pa);
        self.set(t, i, to);
        Ok(k)
    }

    /// The table below entry `i` of a PD2 or PD1, made when there is none.
    fn below<H: Host>(&mut self, h: &mut H, t: u32, i: usize) -> Result<u32, u32> {
        if let Some(k) = self.kid(t, i) {
            return Ok(k);
        }
        let level = if self.tables[t as usize].level == Level::Pd2 { Level::Pd1 } else { Level::Pd0 };
        self.hang(h, t, i, level, self.get(t, i) == SPARSE)
    }

    /// The table of 64 KiB (`big`) or 4 KiB PTEs below 2 MiB unit `s` of a PD0.
    fn below_unit<H: Host>(&mut self, h: &mut H, pd0: u32, s: usize, big: bool) -> Result<u32, u32> {
        let low = self.get(pd0, 2 * s);
        if low & VALID != 0 {
            return Err(INVALID_STATE); // a 2 MiB page
        }
        if low == SPARSE {
            // The 4 KiB entries carry the sparse state from now on: the GMMU takes a big PTE
            // only when it is valid.
            self.hang(h, pd0, 2 * s + 1, Level::Small, true)?;
            self.set(pd0, 2 * s, 0);
        }
        let (i, level) = if big { (2 * s, Level::Big) } else { (2 * s + 1, Level::Small) };
        match self.kid(pd0, i) {
            Some(k) => Ok(k),
            None => self.hang(h, pd0, i, level, false),
        }
    }

    // ---- ranges ----------------------------------------------------------------------

    fn allowed(lo: u64, hi: u64) -> bool {
        lo < hi && hi <= VA_END && !(lo < RM_RANGE.1 && hi > RM_RANGE.0)
    }

    /// Make `[lo, hi)` invalid, or sparse.
    fn fill<H: Host>(&mut self, h: &mut H, lo: u64, hi: u64, sparse: bool) -> Result<(), u32> {
        if !Self::allowed(lo, hi) || (lo | hi) % PAGE != 0 {
            return Err(INVALID_ADDRESS);
        }
        self.fill_dir(h, 0, PD2_SHIFT, lo, hi, sparse)
    }

    fn fill_dir<H: Host>(&mut self, h: &mut H, t: u32, shift: u32, lo: u64, hi: u64, sparse: bool) -> Result<(), u32> {
        let (size, mark) = (1u64 << shift, if sparse { SPARSE } else { 0 });
        let mut at = lo;
        while at < hi {
            let slot = at & !(size - 1);
            let (stop, i) = (hi.min(slot + size), (at >> shift & 0x1FF) as usize);
            let whole = at == slot && stop == slot + size;
            if whole {
                self.cut(t, i, mark);
            } else if self.get(t, i) != mark || self.kid(t, i).is_some() {
                let k = self.below(h, t, i)?;
                if shift == PD2_SHIFT {
                    self.fill_dir(h, k, PD1_SHIFT, at, stop, sparse)?;
                } else {
                    self.fill_units(h, k, at, stop, sparse)?;
                }
                if self.tables[k as usize].used == 0 {
                    self.cut(t, i, 0);
                }
            }
            at = stop;
        }
        Ok(())
    }

    fn fill_units<H: Host>(&mut self, h: &mut H, pd0: u32, lo: u64, hi: u64, sparse: bool) -> Result<(), u32> {
        let mark = if sparse { SPARSE } else { 0 };
        let mut at = lo;
        while at < hi {
            let unit = at & !(UNIT - 1);
            let (stop, s) = (hi.min(unit + UNIT), (at >> 21 & 0xFF) as usize);
            if at == unit && stop == unit + UNIT {
                self.cut(pd0, 2 * s + 1, 0);
                self.cut(pd0, 2 * s, mark);
            } else if sparse && self.get(pd0, 2 * s) == SPARSE {
                // The whole unit is sparse already.
            } else {
                if sparse || self.get(pd0, 2 * s) == SPARSE {
                    self.below_unit(h, pd0, s, false)?;
                } else if self.get(pd0, 2 * s) & VALID != 0 {
                    return Err(INVALID_STATE); // part of a 2 MiB page
                }
                let (first, last) = (at - unit, stop - unit);
                if let Some(big) = self.kid(pd0, 2 * s) {
                    for i in first / BIG..last.div_ceil(BIG) {
                        if self.get(big, i as usize) != 0 && (i * BIG < first || (i + 1) * BIG > last) {
                            return Err(INVALID_STATE); // part of a 64 KiB page
                        }
                        self.set(big, i as usize, 0);
                    }
                    if self.tables[big as usize].used == 0 {
                        self.cut(pd0, 2 * s, 0);
                    }
                }
                if let Some(small) = self.kid(pd0, 2 * s + 1) {
                    for i in first / PAGE..last / PAGE {
                        self.set(small, i as usize, mark);
                    }
                    if self.tables[small as usize].used == 0 {
                        self.cut(pd0, 2 * s + 1, 0);
                    }
                }
            }
            at = stop;
        }
        Ok(())
    }

    /// Whether `[lo, hi)` lies in a sparse object: what is unmapped there reads zero.
    fn in_sparse(&self, lo: u64, hi: u64) -> bool {
        self.objects.range(..=lo).next_back().is_some_and(|(_, (end, _, sparse))| *sparse && hi <= *end)
    }

    // ---- the calls of the shadow -------------------------------------------------------

    /// A virtual object at `[va, va + size)`; a sparse one reads zero where nothing is mapped.
    pub fn alloc_object<H: Host>(&mut self, h: &mut H, va: u64, size: u64, sparse: bool) -> Result<u32, u32> {
        let end = va.checked_add(size).ok_or(INVALID_ADDRESS)?;
        if !Self::allowed(va, end) || self.objects.range(..end).next_back().is_some_and(|(_, o)| o.0 > va) {
            return Err(INVALID_ADDRESS);
        }
        if sparse {
            if let Err(st) = self.fill(h, va, end, true) {
                let _ = self.fill(h, va, end, false);
                return Err(st);
            }
        }
        self.next += 1;
        self.objects.insert(va, (end, self.next, sparse));
        self.starts.insert(self.next, va);
        Ok(self.next)
    }

    /// Free a virtual object with what is mapped in it.
    pub fn free_object<H: Host>(&mut self, h: &mut H, handle: u32) -> Result<(), u32> {
        let va = self.starts.remove(&handle).ok_or(INVALID_STATE)?;
        let (end, ..) = self.objects.remove(&va).expect("both maps hold it");
        self.fill(h, va, end, false)
    }

    /// Map `[va, va + len)` in pages of `size` bytes to consecutive bytes from `b`.
    #[allow(clippy::too_many_arguments)]
    pub fn map<H: Host>(&mut self, h: &mut H, va: u64, len: u64, size: u64, b: Backing, a: Attr) -> Result<(), u32> {
        let end = va.checked_add(len).ok_or(INVALID_ADDRESS)?;
        let sized = [PAGE, BIG, UNIT].contains(&size);
        // The address fields hold 37 bits of VRAM and 47 bits of system memory at least.
        let limit = if b.aperture == Aperture::Video { 1 << 37 } else { 1 << 47 };
        if !sized || (va | len | b.pa) % size != 0 || !Self::allowed(va, end) || b.pa + len > limit {
            return Err(INVALID_ADDRESS);
        }
        let mut at = va;
        while at < end {
            let stop = end.min((at & !(UNIT - 1)) + UNIT);
            if let Err(st) = self.map_unit(h, at, stop, size, Backing { pa: b.pa + (at - va), ..b }, a) {
                if at > va {
                    let _ = self.unmap(h, va, at - va);
                }
                return Err(st);
            }
            at = stop;
        }
        self.stats.ptes += len / size;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn map_unit<H: Host>(&mut self, h: &mut H, lo: u64, hi: u64, size: u64, b: Backing, a: Attr) -> Result<(), u32> {
        let pd1 = self.below(h, 0, (lo >> PD2_SHIFT & 0x1FF) as usize)?;
        let pd0 = self.below(h, pd1, (lo >> PD1_SHIFT & 0x1FF) as usize)?;
        let s = (lo >> 21 & 0xFF) as usize;
        if size == UNIT {
            self.stats.replaced += u64::from(self.get(pd0, 2 * s) & VALID != 0);
            self.cut(pd0, 2 * s + 1, 0);
            self.cut(pd0, 2 * s, pte(b, size, a));
            return Ok(());
        }
        let t = self.below_unit(h, pd0, s, size == BIG)?;
        let first = ((lo & (UNIT - 1)) / size) as usize;
        for k in 0..(hi - lo) / size {
            let i = first + k as usize;
            self.stats.replaced += u64::from(self.get(t, i) & VALID != 0);
            self.set(t, i, pte(Backing { pa: b.pa + k * size, ..b }, size, a));
        }
        Ok(())
    }

    /// Unmap `[va, va + len)`.
    pub fn unmap<H: Host>(&mut self, h: &mut H, va: u64, len: u64) -> Result<(), u32> {
        let sparse = self.in_sparse(va, va + len);
        self.fill(h, va, va + len, sparse)
    }

    // ---- context buffers and scratch -------------------------------------------------

    /// Room for a context buffer of `size` bytes in [`RM_RANGE`], in whole 2 MiB units.
    pub fn place_context(&mut self, size: u64, align: u64) -> Option<u64> {
        let (size, align) = (size.max(1).next_multiple_of(UNIT), align.max(UNIT));
        if self.rm_pd1.is_some() || !align.is_power_of_two() {
            return None;
        }
        let mut at = RM_RANGE.0;
        for (lo, hi) in &self.contexts {
            if at + size <= *lo {
                break;
            }
            at = (*hi).next_multiple_of(align);
        }
        if at + size > RM_RANGE.1 {
            return None;
        }
        self.contexts.insert(at, at + size);
        Some(at)
    }

    /// Write the RM's own PTEs of a context buffer placed at `va`: those of its pages of `size`
    /// bytes from the page `first` on. A 2 MiB PTE is two qwords.
    pub fn map_context<H: Host>(&mut self, h: &mut H, va: u64, size: u64, first: u64, ptes: &[u64]) -> Result<u64, u32> {
        let end = *self.contexts.get(&va).ok_or(INVALID_ADDRESS)?;
        let words = if size == UNIT { 2 } else { 1 };
        let n = (ptes.len() / words) as u64;
        if ![PAGE, BIG, UNIT].contains(&size) || va + (first + n) * size > end {
            return Err(INVALID_ADDRESS);
        }
        for (k, e) in ptes.chunks_exact(words).enumerate() {
            let at = va + (first + k as u64) * size;
            let pd1 = self.below(h, 0, (at >> PD2_SHIFT & 0x1FF) as usize)?;
            let pd0 = self.below(h, pd1, (at >> PD1_SHIFT & 0x1FF) as usize)?;
            self.tables[pd0 as usize].context = true;
            let s = (at >> 21 & 0xFF) as usize;
            if size == UNIT {
                self.cut(pd0, 2 * s + 1, e[1]);
                self.cut(pd0, 2 * s, e[0]);
            } else {
                let t = self.below_unit(h, pd0, s, size == BIG)?;
                self.tables[t as usize].context = true;
                self.set(t, ((at & (UNIT - 1)) / size) as usize, e[0]);
            }
        }
        Ok(n)
    }

    /// Unmap the context buffer at `va`.
    pub fn free_context<H: Host>(&mut self, h: &mut H, va: u64) -> Result<(), u32> {
        let end = self.contexts.remove(&va).ok_or(INVALID_ADDRESS)?;
        self.fill_dir(h, 0, PD2_SHIFT, va, end, false)
    }

    /// The PTE the card uses for `va`, 0 without one.
    pub fn entry(&self, va: u64) -> u64 {
        if va >= VA_END {
            return 0;
        }
        let Some(pd1) = self.kid(0, (va >> PD2_SHIFT & 0x1FF) as usize) else { return 0 };
        let Some(pd0) = self.kid(pd1, (va >> PD1_SHIFT & 0x1FF) as usize) else { return 0 };
        let s = (va >> 21 & 0xFF) as usize;
        let low = self.get(pd0, 2 * s);
        if low & VALID != 0 {
            return low;
        }
        let big = self.kid(pd0, 2 * s).map_or(0, |t| self.get(t, ((va & (UNIT - 1)) / BIG) as usize));
        if big & VALID != 0 {
            return big;
        }
        self.kid(pd0, 2 * s + 1).map_or(0, |t| self.get(t, ((va & (UNIT - 1)) / PAGE) as usize))
    }

    /// Whether an access can still fault: with `on`, every VA without a page reads zero and drops
    /// writes, and so does a page the guest restricts, and maybe a 4 KiB page between 64 KiB ones.
    /// The context buffers stay. For channels that end while an access of
    /// theirs waits: the card cannot switch away from it, and takes seconds to give up. The
    /// tables here stay as they are, so without `on` all is as before.
    pub fn flood<H: Host>(&mut self, h: &H, on: bool) -> Result<(), String> {
        if self.flooded != on {
            self.flooded = on;
            for t in 0..self.tables.len() {
                let n = self.tables[t].e.len();
                if self.tables[t].chunk != RM_PD1 && (self.tables[t].used > 0 || t == 0) {
                    if self.tables[t].dirty.is_none() {
                        self.dirty.push(t as u32);
                    }
                    self.tables[t].dirty = Some((0, n));
                }
            }
            let rest = if on { SPARSE } else { 0 };
            for i in 1..4 {
                self.chunks[0].mem.post(8 * i, &rest.to_le_bytes())?;
            }
        }
        self.commit(h)
    }

    pub fn is_flooded(&self) -> bool {
        self.flooded
    }

    /// What the card gets for the qwords `[lo, hi)` of table `t` while it is flooded.
    fn flooded_image(&self, t: &Table, lo: usize, hi: usize) -> Vec<u64> {
        let open = |e: u64| e == 0 || e & VALID != 0 && t.level <= Level::Pd0 && e >> 6 & 3 != 0;
        (lo..hi)
            .map(|i| match t.level {
                // Of a dual PDE the low half says it, and only where there is no table below.
                Level::Pd0 if i % 2 == 1 => t.e[i],
                Level::Pd0 if t.e[i] == 0 && t.e[i + 1] != 0 => 0,
                Level::Pd0 if t.e[i] & VALID == 0 && t.e[i] != 0 => t.e[i],
                _ if open(t.e[i]) => SPARSE,
                _ => t.e[i],
            })
            .collect()
    }

    /// Write what changed to VRAM, every table before the entry that points at it, and drop the
    /// TLB. On an error the tables taken out stay out of use.
    pub fn commit<H: Host>(&mut self, h: &H) -> Result<(), String> {
        let t0 = Instant::now();
        let mut dirty = std::mem::take(&mut self.dirty);
        dirty.sort_unstable_by_key(|t| self.tables[*t as usize].level);
        let mut level = Level::Big;
        let mut failed = None;
        for i in dirty {
            let at = i as usize;
            if self.tables[at].level != level {
                fence();
                level = self.tables[at].level;
            }
            if let Some((lo, hi)) = self.tables[at].dirty.take() {
                let t = &self.tables[at];
                let mem = match &self.rm_pd1 {
                    Some(theirs) if t.chunk == RM_PD1 => theirs,
                    _ => &self.chunks[t.chunk].mem,
                };
                let r = if self.flooded && t.chunk != RM_PD1 && !t.context {
                    // Both halves of a dual PDE belong together.
                    let (lo, hi) = (lo & !1, hi.next_multiple_of(2));
                    mem.post(t.off + 8 * lo as u64, bytes_of(&self.flooded_image(t, lo, hi)))
                } else {
                    mem.post(t.off + 8 * lo as u64, bytes_of(&t.e[lo..hi]))
                };
                if let Err(e) = r {
                    self.tables[at].dirty = Some((lo, hi));
                    failed = Some(e);
                    self.dirty.push(i);
                }
            }
        }
        // One read pushes every posted write to the card ahead of it.
        let ours = pde(self.tables[0].pa);
        let now = self.chunks[0].mem.flush();
        if now != ours {
            self.stats.root_rewritten += u64::from(self.stats.commits > 0);
            self.chunks[0].mem.post(0, &ours.to_le_bytes())?;
            self.chunks[0].mem.flush();
        }
        let t1 = Instant::now();
        let r = failed.map_or_else(|| h.invalidate_root(self.root), Err);
        self.stats.commits += 1;
        self.stats.commit_us += t0.elapsed().as_micros() as u64;
        self.stats.invalidate_us += t1.elapsed().as_micros() as u64;
        if r.is_ok() {
            for t in std::mem::take(&mut self.limbo) {
                match self.tables[t as usize].level {
                    Level::Big => self.free_big.push(t),
                    _ => self.free.push(t),
                }
            }
        }
        r
    }

    /// Give the RM its root entry back: it copies the entry when the VA space goes. No channel
    /// of the VA space may exist any more.
    pub fn restore_root(&self) {
        let _ = self.chunks[0].mem.post(0, &self.theirs.to_le_bytes());
        self.chunks[0].mem.flush();
    }

    pub fn into_chunks(self) -> Vec<Chunk> {
        self.chunks
    }
}

/// The RM's PD1, by the only entry of its PD2.
fn rm_pd1_of(rm_pd2: &[u64]) -> Result<u64, String> {
    let used: Vec<usize> = (0..rm_pd2.len()).filter(|&i| rm_pd2[i] != 0).collect();
    if used != [RM_SLOT] {
        return Err(format!("the RM uses PD2 entries {used:?}, not only {RM_SLOT}"));
    }
    let e = rm_pd2[RM_SLOT];
    pde_target(e).ok_or_else(|| format!("the RM's PD2 entry {RM_SLOT} is {e:#x}, no table in VRAM"))
}

/// Order the write-combined stores so far before the next ones.
fn fence() {
    // SAFETY: SSE is part of x86-64, and sfence has no operands.
    #[allow(unused_unsafe)]
    unsafe {
        std::arch::x86_64::_mm_sfence()
    }
}

fn bytes_of(e: &[u64]) -> &[u8] {
    // SAFETY: any u64 is eight valid bytes; the slice covers exactly `e`.
    unsafe { std::slice::from_raw_parts(e.as_ptr().cast(), std::mem::size_of_val(e)) }
}

// ---- the host side -----------------------------------------------------------------------

const GPFIFO_CLASS: u32 = 0xC46F;
const COPY_CLASS: u32 = 0xC5B5;
/// Not COPY2: the device's own copy engine (devce.rs) fills freed memory there, 0.9 ms for 64 MiB,
/// and an invalidate would wait for it.
const ENGINE_COPY3: u32 = 0x0C;
const CMD_SET_PAGE_DIRECTORY: u32 = 0x0080_1813;
const CMD_GPFIFO_SCHEDULE: u32 = 0xA06F_0103;
const CMD_GET_WORK_SUBMIT_TOKEN: u32 = 0xC36F_0108;
const SETPD_ALL_CHANNELS: u32 = 1 << 3;
const VAS_SHARED_MANAGEMENT: u32 = 1 << 2;
const VAS_EXTERNALLY_OWNED: u32 = 1 << 3;
const VAS_ENABLE_PAGE_FAULTING: u32 = 1 << 6;
const DOORBELL: usize = 0x90;
const TIMEOUT: Duration = Duration::from_millis(200);

/// The helper's pages in its VRAM, and the VA of the four the card reads and writes.
mod at {
    pub const PD2: u64 = 0x1000;
    pub const PD1: u64 = 0x2000;
    pub const PD0: u64 = 0x3000;
    pub const PT: u64 = 0x4000;
    pub const GPFIFO: u64 = 0x5000;
    pub const PUSH: u64 = 0x6000;
    pub const SEMAPHORE: u64 = 0x7000;
    pub const OUT: u64 = 0x8000;
    pub const USERD: u64 = 0x9000;
    pub const LEN: u64 = 0x1_0000;
    pub const VA: u64 = 0x20_0000;
    /// The PT slot for a table of the RM's.
    pub const FOREIGN: u64 = 8;
}
const RING: u32 = 64;
const PUSH_SLOT: u64 = 256;

fn inc(method: u32, count: u32) -> u32 {
    1 << 29 | count << 16 | method >> 2
}

/// A privileged channel on a copy engine, on tables of its own: it invalidates TLBs, and it reads
/// and writes the tables of the RM's that have no CPU mapping.
struct Helper {
    /// Its host objects, in the order of their free.
    objects: Vec<u32>,
    pa: u64,
    w: Window,
    bell: CpuMap,
    token: u32,
    put: u32,
    seq: u32,
    /// The table of the RM's behind [`at::FOREIGN`].
    foreign: u64,
}

// SAFETY: the doorbell mapping is an MMIO pointer used only under the mutex of [`Machine`];
// nothing about it is tied to the thread that made it (devce.rs has the same).
unsafe impl Send for Helper {}

impl Helper {
    fn new(hm: &mut HostMemory) -> Result<Self, String> {
        let st = |what: &'static str| move |st: u32| format!("{what}: status {st:#x}");
        let (handle, pa) = hm.alloc_table_vram(at::LEN).map_err(st("VRAM"))?;
        let w = hm.map_object(handle, 0, at::LEN as usize).map_err(st("BAR1 window"))?;
        w.fill_zero(0, at::LEN as usize);
        let put = |off: u64, v: u64| w.post(off, &v.to_le_bytes());
        put(0, pde(pa + at::PD2));
        put(at::PD2, pde(pa + at::PD1));
        put(at::PD1, pde(pa + at::PD0));
        put(at::PD0 + 16 + 8, pde(pa + at::PT));
        for (i, page) in [at::GPFIFO, at::PUSH, at::SEMAPHORE, at::OUT].into_iter().enumerate() {
            put(at::PT + 8 * i as u64, vram_pte(pa + page));
        }
        w.flush();
        let vas = hm.table_vas("tables-vaspace", VAS_EXTERNALLY_OWNED, 0, 1 << 40).map_err(st("helper VA space"))?;
        hm.set_root(vas, pa, 1)?;
        let mut tp = crate::hostabi::current().tsg_params(vas, ENGINE_COPY3);
        let device = hm.device();
        let tsg = hm.alloc_object(device, sys::KEPLER_CHANNEL_GROUP_A, &mut tp, "tables-tsg").map_err(st("TSG"))?;
        let mut cp = crate::hostabi::ChannelAllocParams::default();
        cp.gpFifoOffset = at::VA;
        cp.gpFifoEntries = RING;
        cp.hUserdMemory[0] = handle;
        cp.userdOffset[0] = at::USERD;
        let channel = hm
            .alloc_object_admin(tsg, GPFIFO_CLASS, param_bytes(&mut cp), "tables-channel")
            .map_err(st("channel"))?;
        let mut ce = [0u8; 8];
        ce[0] = 1;
        ce[4] = ENGINE_COPY3 as u8;
        hm.alloc_object(channel, COPY_CLASS, &mut ce, "tables-ce").map_err(st("copy object"))?;
        match hm.control(channel, CMD_GPFIFO_SCHEDULE, &mut [1, 0, 0]) {
            sys::NV_OK => {}
            s => return Err(st("GPFIFO_SCHEDULE")(s)),
        }
        let mut token = [0; 4];
        match hm.control(channel, CMD_GET_WORK_SUBMIT_TOKEN, &mut token) {
            sys::NV_OK => {}
            s => return Err(st("GET_WORK_SUBMIT_TOKEN")(s)),
        }
        let (user, bell) = hm.map_doorbell().map_err(|e| format!("{e:#}"))?;
        let objects = vec![channel, tsg, vas, user, handle];
        Ok(Helper { objects, pa, w, bell, token: u32::from_le_bytes(token), put: 0, seq: 0, foreign: 0 })
    }

    /// Submit `words` and wait until the host has done them.
    fn run(&mut self, words: &[u32]) -> Result<(), String> {
        self.seq = self.seq.wrapping_add(1);
        let sem = at::VA + 2 * PAGE;
        let mut p = words.to_vec();
        p.extend([inc(0x5C, 5), sem as u32, (sem >> 32) as u32, self.seq, 0, 1]);
        assert!(p.len() as u64 * 4 <= PUSH_SLOT);
        let slot = u64::from(self.put) % (PAGE / PUSH_SLOT) * PUSH_SLOT;
        let bytes: Vec<u8> = p.iter().flat_map(|w| w.to_le_bytes()).collect();
        self.w.post(at::PUSH + slot, &bytes);
        let entry = (at::VA + PAGE + slot) | (p.len() as u64) << 42;
        self.w.post(at::GPFIFO + 8 * u64::from(self.put), &entry.to_le_bytes());
        self.put = (self.put + 1) % RING;
        fence();
        self.w.post(at::USERD + 0x8C, &self.put.to_le_bytes());
        // No read-back: the class is Turing's (devce.rs `in_order`).
        fence();
        self.bell.write_u32(DOORBELL, self.token);
        let t0 = Instant::now();
        loop {
            let mut b = [0; 4];
            self.w.read(at::SEMAPHORE, &mut b);
            if u32::from_le_bytes(b) == self.seq {
                return Ok(());
            }
            if t0.elapsed() > TIMEOUT {
                return Err(format!("push {} not done in {} ms", self.seq, TIMEOUT.as_millis()));
            }
            std::hint::spin_loop();
        }
    }

    /// Every TLB entry of the VA space rooted at `pdb`, acknowledged by all units
    /// (invalidate.rs).
    fn invalidate(&mut self, pdb: u64) -> Result<(), String> {
        let pdb = pdb >> 12;
        self.run(&[inc(0x28, 4), 1 << 11, 0, (pdb as u32) << 12 | 1 << 5, 9 << 27 | (pdb >> 20) as u32 & 0x7FF_FFFF])
            .map_err(|e| format!("TLB invalidate of root {:#x}: {e}", pdb << 12))
    }

    /// End the replayable accesses of the graphics engine's VEID `veid` that wait at the page of
    /// `va` below root `pdb` as errors (uvm_turing_host.c `uvm_hal_turing_cancel_faults_va`): the
    /// host RM then ends their channel, as for a program of the host.
    fn cancel(&mut self, pdb: u64, va: u64, veid: u16) -> Result<(), String> {
        self.run(&cancel_push(pdb, va, veid)).map_err(|e| format!("cancel at {va:#x} of root {pdb:#x}: {e}"))
    }

    /// Copy `len` bytes between the staging page and the table of the RM's at `pa`.
    fn copy(&mut self, pa: u64, off: u64, len: usize, write: bool) -> Result<(), String> {
        if self.foreign != pa {
            self.foreign = 0;
            self.w.post(at::PT + 8 * at::FOREIGN, &vram_pte(pa).to_le_bytes());
            self.w.flush();
            self.invalidate(self.pa)?;
            self.foreign = pa;
        }
        let (table, own) = (at::VA + at::FOREIGN * PAGE + off, at::VA + 3 * PAGE);
        let (src, dst) = if write { (own, table) } else { (table, own) };
        let copy = [
            inc(0, 1),
            COPY_CLASS,
            inc(0x400, 4),
            (src >> 32) as u32,
            src as u32,
            (dst >> 32) as u32,
            dst as u32,
            inc(0x418, 2),
            len as u32,
            1,
            inc(0x300, 1),
            2 | 1 << 2 | 1 << 7 | 1 << 8, // non-pipelined, flush, pitch to pitch, virtual
            inc(0x78, 1),
            1,
        ];
        self.run(&copy).map_err(|e| format!("copy {} the RM's table at {pa:#x}: {e}", if write { "to" } else { "of" }))
    }

    /// The table at `pa`, which is the RM's and has no CPU mapping.
    fn read_table(&mut self, pa: u64) -> Result<Vec<u64>, String> {
        self.copy(pa, 0, PAGE as usize, false)?;
        let mut b = vec![0u8; PAGE as usize];
        self.w.read(at::OUT, &mut b);
        Ok(b.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().expect("8 bytes"))).collect())
    }

    /// Write `data` at `off` of the table at `pa`.
    fn write_table(&mut self, pa: u64, off: u64, data: &[u8]) -> Result<(), String> {
        assert!(off + data.len() as u64 <= PAGE);
        self.w.post(at::OUT, data);
        self.copy(pa, off, data.len(), true)
    }
}

/// A table of the RM's, written through the helper.
struct Foreign {
    helper: Arc<Mutex<Helper>>,
    pa: u64,
}

impl Store for Foreign {
    fn post(&self, off: u64, data: &[u8]) -> Result<(), String> {
        self.helper.lock().unwrap().write_table(self.pa, off, data)
    }

    fn flush(&self) -> u64 {
        0
    }
}

fn vram_pte(pa: u64) -> u64 {
    pte(Backing { aperture: Aperture::Video, pa }, PAGE, Attr::of(6))
}

fn param_bytes<T>(p: &mut T) -> &mut [u8] {
    // SAFETY: plain-data RM parameter structs viewed as bytes for the raw escape.
    unsafe { std::slice::from_raw_parts_mut(p as *mut T as *mut u8, std::mem::size_of::<T>()) }
}

/// What the device keeps for the tables of all VA spaces.
pub struct Machine {
    helper: Arc<Mutex<Helper>>,
    /// Chunks of VA spaces that are gone.
    pool: Vec<Chunk>,
}

impl HostMemory {
    /// Build the helper channel. The caller falls back to the RM's tables on an error.
    pub fn enable_own_tables(&mut self, gpfifo_class: u32) -> Result<(), String> {
        if self.own_tables().is_some() {
            return Ok(());
        }
        if gpfifo_class != GPFIFO_CLASS {
            return Err(format!("the host's channel class is {gpfifo_class:#x}, only Turing ({GPFIFO_CLASS:#x}) is known"));
        }
        let mut helper = Helper::new(self)?;
        let pa = helper.pa;
        helper.invalidate(pa)?;
        *self.own_tables_slot() = Some(Machine { helper: Arc::new(Mutex::new(helper)), pool: Vec::new() });
        Ok(())
    }

    /// Free what is kept for the tables, once no VA space on them is left.
    pub fn close_own_tables(&mut self) -> Option<String> {
        let m = self.own_tables_slot().take()?;
        let Some(helper) = Arc::into_inner(m.helper) else {
            return Some("ERROR own page tables: closed with a VA space on them; the helper stays until the exit".into());
        };
        let helper = helper.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (mut objects, pushes) = (helper.objects, helper.seq);
        // The windows first: they map the objects.
        drop((helper.w, helper.bell));
        let pooled = m.pool.len();
        objects.extend(m.pool.into_iter().map(|c| c.handle));
        let failed: Vec<String> =
            objects.into_iter().filter_map(|h| self.free_object(h).err().map(|st| format!("{h:#x}: {st:#x}"))).collect();
        Some(format!(
            "own page tables: helper channel freed after {pushes} push(es), {pooled} chunk(s) of VRAM returned; {}",
            if failed.is_empty() { "all NV_OK".into() } else { failed.join(", ") }
        ))
    }

    fn table_vas(&mut self, what: &'static str, flags: u32, base: u64, size: u64) -> Result<u32, u32> {
        let mut vp = sys::NV_VASPACE_ALLOCATION_PARAMETERS::default();
        vp.flags = flags;
        vp.vaBase = base;
        vp.vaSize = size;
        vp.bigPageSize = BIG as u32;
        let device = self.device();
        let h = self.alloc_object(device, sys::FERMI_VASPACE_A, param_bytes(&mut vp), what)?;
        // A base of 0 is "the RM's own choice": it answers with the first page it hands out.
        if base != 0 && vp.vaBase != base {
            let _ = self.free_object(h);
            return Err(INVALID_ADDRESS);
        }
        Ok(h)
    }

    fn set_root(&self, vas: u32, pa: u64, entries: u32) -> Result<(), String> {
        let mut p = [0u8; 32];
        p[0..8].copy_from_slice(&pa.to_le_bytes());
        p[8..12].copy_from_slice(&entries.to_le_bytes());
        p[12..16].copy_from_slice(&SETPD_ALL_CHANNELS.to_le_bytes());
        p[16..20].copy_from_slice(&vas.to_le_bytes());
        p[24..28].copy_from_slice(&1u32.to_le_bytes());
        match self.control_admin(self.device(), CMD_SET_PAGE_DIRECTORY, &mut p) {
            Ok(sys::NV_OK) => Ok(()),
            Ok(st) => Err(format!("SET_PAGE_DIRECTORY: status {st:#x}")),
            Err(e) => Err(format!("SET_PAGE_DIRECTORY: {e:#}")),
        }
    }

    /// VRAM outside the guest's: `(handle, physical address)`. Freed after every other object:
    /// the GMMU walks it as long as a channel lives.
    fn alloc_table_vram(&mut self, len: u64) -> Result<(u32, u64), u32> {
        let mut p = sys::NV_MEMORY_ALLOCATION_PARAMS::default();
        p.owner = u32::from_le_bytes(*b"cara");
        p.type_ = sys::NVOS32_TYPE_IMAGE;
        p.attr = nvos32_attr::LOCATION.set(sys::NVOS32_ATTR_LOCATION_VIDMEM)
            | nvos32_attr::PHYSICALITY.set(sys::NVOS32_ATTR_PHYSICALITY_CONTIGUOUS)
            | nvos32_attr::PAGE_SIZE.set(sys::NVOS32_ATTR_PAGE_SIZE_BIG);
        p.size = len;
        let device = self.device();
        let h = self.alloc_object(device, crate::ver::common::NV01_MEMORY_LOCAL_USER, param_bytes(&mut p), crate::limits::TABLES)?;
        self.free_last(h);
        Ok((h, p.offset))
    }

    /// A VA space on tables of ours: `(its handle, the tables)`.
    pub fn open_own_vas(&mut self) -> Result<(u32, Tables), (u32, String)> {
        let st = |what: &'static str| move |st: u32| (st, format!("{what}: status {st:#x}"));
        let vas = self
            .table_vas("shadow-vaspace", VAS_SHARED_MANAGEMENT, RM_VA, RM_SIZE)
            .map_err(st("VA space"))?;
        let r = self.table_chunk(CHUNK).map_err(st("VRAM for the tables")).and_then(|first| {
            let handle = first.handle;
            self.take_root(vas, first).map_err(|e| {
                let _ = self.free_object(vas);
                let _ = self.free_object(handle);
                (INVALID_STATE, e)
            })
        });
        match r {
            Ok(t) => Ok((vas, t)),
            Err(e) => {
                let _ = self.free_object(vas);
                Err(e)
            }
        }
    }

    /// A VA space for the guest's nvidia-uvm: replayable faults, every table ours.
    pub fn open_uvm_vas(&mut self) -> Result<(u32, Tables), (u32, String)> {
        let st = |what: &'static str| move |st: u32| (st, format!("{what}: status {st:#x}"));
        let vas = self
            .table_vas("shadow-vaspace", VAS_EXTERNALLY_OWNED | VAS_ENABLE_PAGE_FAULTING, 0, 1 << 47)
            .map_err(st("VA space with replayable faults"))?;
        let first = match self.table_chunk(CHUNK) {
            Ok(c) => c,
            Err(s) => {
                let _ = self.free_object(vas);
                return Err(st("VRAM for the tables")(s));
            }
        };
        let handle = first.handle;
        let mut t = Tables::external(first);
        let r = t.commit(self).and_then(|()| self.set_root(vas, t.root(), 4));
        match r {
            Ok(()) => Ok((vas, t)),
            Err(e) => {
                let _ = self.free_object(vas);
                drop(t);
                let _ = self.free_object(handle);
                Err((INVALID_STATE, e))
            }
        }
    }

    /// Move the root of `vas` into `first` and put a PD2 of ours under it.
    fn take_root(&mut self, vas: u32, first: Chunk) -> Result<Tables, String> {
        self.set_root(vas, first.pa, 4)?;
        let theirs = first.mem.flush();
        let pd2 = pde_target(theirs).ok_or_else(|| format!("the RM's root entry 0 is {theirs:#x}, no table in VRAM"))?;
        let helper = self.own_tables().ok_or("own tables are not enabled")?.helper.clone();
        let entries = helper.lock().unwrap().read_table(pd2)?;
        let pa = rm_pd1_of(&entries)?;
        // Nothing but the RM's part may be in use there.
        let first_free = (RM_SIZE >> PD1_SHIFT) as usize;
        let pd1 = helper.lock().unwrap().read_table(pa)?;
        if let Some(i) = (first_free..pd1.len()).find(|i| pd1[*i] != 0) {
            return Err(format!("entry {i} of the RM's PD1 at {pa:#x} is {:#x}, not free", pd1[i]));
        }
        let mut t = Tables::new(first, theirs, &entries, Box::new(Foreign { helper, pa }))?;
        t.commit(self)?;
        Ok(t)
    }
}

impl Host for HostMemory {
    fn table_chunk(&mut self, len: u64) -> Result<Chunk, u32> {
        let pooled = self.own_tables_slot().as_mut().and_then(|m| {
            let i = m.pool.iter().position(|c| c.len >= len).or_else(|| m.pool.len().checked_sub(1))?;
            Some(m.pool.swap_remove(i))
        });
        if let Some(c) = pooled {
            for off in (0..c.len).step_by(PAGE as usize) {
                c.mem.post(off, &[0; PAGE as usize]).map_err(|_| INVALID_STATE)?;
            }
            c.mem.flush();
            return Ok(c);
        }
        self.admit_table_window(len)?;
        let (handle, pa) = self.alloc_table_vram(len)?;
        match self.map_object(handle, 0, len as usize) {
            Ok(w) => {
                w.fill_zero(0, len as usize);
                Ok(Chunk { handle, pa, len, mem: Box::new(w) })
            }
            Err(_) => {
                let _ = self.free_object(handle);
                Err(NO_MEMORY)
            }
        }
    }

    fn return_chunks(&mut self, chunks: Vec<Chunk>) {
        if let Some(m) = self.own_tables_slot() {
            m.pool.extend(chunks);
        }
    }

    fn invalidate_root(&self, root: u64) -> Result<(), String> {
        let m = self.own_tables().ok_or("own tables are not enabled")?;
        let r = m.helper.lock().unwrap().invalidate(root);
        r
    }

    fn cancel_fault(&self, root: u64, va: u64, veid: u16) -> Result<(), String> {
        let m = self.own_tables().ok_or("own tables are not enabled")?;
        let r = m.helper.lock().unwrap().cancel(root, va, veid);
        r
    }

    fn backing(&self, h_mem: u32, off: u64, len: u64, snoop: bool) -> Option<Backing> {
        let end = off.checked_add(len)?;
        if let Some(r) = self.reservation().filter(|r| r.handle == h_mem) {
            return (!snoop && end <= r.size).then_some(Backing { aperture: Aperture::Video, pa: r.base + off });
        }
        let d = self.descriptors().iter().find(|d| d.handle == h_mem)?;
        let aperture = if snoop { Aperture::SysCoherent } else { Aperture::SysNonCoherent };
        (end <= d.range.size).then_some(Backing { aperture, pa: d.range.iova + off })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The card's memory for tables, and its MMU.
    #[derive(Clone, Default)]
    pub(crate) struct Vram(Arc<Mutex<BTreeMap<u64, u64>>>);

    struct Piece(Vram, u64);

    impl Store for Piece {
        fn post(&self, off: u64, data: &[u8]) -> Result<(), String> {
            let mut v = self.0 .0.lock().unwrap();
            assert!(off % 8 == 0 && data.len() % 8 == 0);
            for (i, c) in data.chunks_exact(8).enumerate() {
                v.insert(self.1 + off + 8 * i as u64, u64::from_le_bytes(c.try_into().unwrap()));
            }
            Ok(())
        }
        fn flush(&self) -> u64 {
            self.0.at(self.1)
        }
    }

    /// What the MMU answers for a VA.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Hit {
        /// `(PTE, page size)`.
        Page(u64, u64),
        Sparse,
        Fault,
        Rm,
    }

    impl Vram {
        fn at(&self, pa: u64) -> u64 {
            self.0.lock().unwrap().get(&pa).copied().unwrap_or(0)
        }

        /// The walk of a VER2 GMMU from `root`.
        pub(crate) fn walk(&self, root: u64, va: u64) -> Hit {
            self.walk_from(root, va, true)
        }

        /// `rm`: the RM has its own part in these tables.
        fn walk_from(&self, root: u64, va: u64, rm: bool) -> Hit {
            let mut t = root;
            for (shift, mask) in [(47, 3), (38, 0x1FF), (29, 0x1FF)] {
                let i = va >> shift & mask;
                let e = self.at(t + 8 * i);
                if rm && (RM_RANGE.0..RM_RANGE.1).contains(&va) && shift == 29 {
                    assert_eq!(e, RM_ENTRY | i << 8, "the RM's own entry");
                    return Hit::Rm;
                }
                match pde_target(e) {
                    Some(n) => t = n,
                    None if e == SPARSE => return Hit::Sparse,
                    None => return Hit::Fault,
                }
            }
            let s = va >> 21 & 0xFF;
            let (low, high) = (self.at(t + 16 * s), self.at(t + 16 * s + 8));
            if low & VALID != 0 {
                return Hit::Page(low, UNIT);
            }
            if low >> 1 & 3 == 1 {
                // The big half: bits 32:4 hold the address over 256.
                let big = self.at((low >> 4 & 0x1FFF_FFFF) * 256 + 8 * (va >> 16 & 0x1F));
                if big & VALID != 0 {
                    return Hit::Page(big, BIG);
                }
                if big == SPARSE {
                    return Hit::Sparse;
                }
                assert_eq!(big, 0, "a big entry that is neither valid nor empty");
            } else if low == SPARSE {
                assert_eq!(high, 0);
                return Hit::Sparse;
            }
            let Some(small) = pde_target(high) else { return Hit::Fault };
            match self.at(small + 8 * (va >> 12 & 0x1FF)) {
                e if e & VALID != 0 => Hit::Page(e, PAGE),
                SPARSE => Hit::Sparse,
                0 => Hit::Fault,
                e => panic!("entry {e:#x}"),
            }
        }
    }

    /// A host that hands out VRAM from 256 MiB up.
    #[derive(Default)]
    pub(crate) struct Card {
        pub(crate) vram: Vram,
        pub(crate) chunks: usize,
        pub(crate) limit: Option<usize>,
        pub(crate) invalidates: std::cell::Cell<usize>,
        pub(crate) broken: bool,
        pub(crate) no_copy: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Host for Card {
        fn table_chunk(&mut self, len: u64) -> Result<Chunk, u32> {
            if self.limit.is_some_and(|l| self.chunks >= l) {
                return Err(NO_MEMORY);
            }
            self.chunks += 1;
            let pa = (256 << 20) + self.chunks as u64 * (4 << 20);
            Ok(Chunk { handle: self.chunks as u32, pa, len, mem: Box::new(Piece(self.vram.clone(), pa)) })
        }
        fn invalidate_root(&self, _root: u64) -> Result<(), String> {
            self.invalidates.set(self.invalidates.get() + 1);
            if self.broken { Err("no answer".into()) } else { Ok(()) }
        }
    }

    pub(crate) const RM_PD2: [u64; 512] = {
        let mut t = [0; 512];
        t[RM_SLOT] = 0x1234_5002;
        t
    };

    /// What the RM has in the entries of its part, plus the index.
    const RM_ENTRY: u64 = 0x77_0002;

    /// The RM's PD1, which refuses stores while the card is broken.
    struct RmPd1(Piece, Arc<std::sync::atomic::AtomicBool>);

    impl Store for RmPd1 {
        fn post(&self, off: u64, data: &[u8]) -> Result<(), String> {
            assert!(off >= 8 * (RM_SIZE >> PD1_SHIFT), "a store on the RM's own entries");
            if self.1.load(std::sync::atomic::Ordering::Relaxed) {
                return Err("no copy".into());
            }
            self.0.post(off, data)
        }
        fn flush(&self) -> u64 {
            unreachable!()
        }
    }

    pub(crate) fn tables(c: &mut Card) -> Tables {
        let first = c.table_chunk(CHUNK).unwrap();
        let theirs = pde(0x9_9000);
        first.mem.post(0, &theirs.to_le_bytes()).unwrap();
        // One card can hold several VA spaces; each has a PD1 of the RM's.
        let mut pd2 = RM_PD2;
        let pa = pde_target(pd2[RM_SLOT]).unwrap() + c.chunks as u64 * PAGE;
        pd2[RM_SLOT] = pde(pa);
        let pd1 = Piece(c.vram.clone(), pa);
        for i in 0..RM_SIZE >> PD1_SHIFT {
            pd1.post(8 * i, &(RM_ENTRY | i << 8).to_le_bytes()).unwrap();
        }
        let mut t = Tables::new(first, theirs, &pd2, Box::new(RmPd1(pd1, c.no_copy.clone()))).unwrap();
        t.commit(c).unwrap();
        t
    }

    fn video(pa: u64) -> Backing {
        Backing { aperture: Aperture::Video, pa }
    }

    fn page(pa: u64, size: u64) -> Hit {
        Hit::Page(pte(video(pa), size, Attr::of(6)), size)
    }

    #[test]
    fn entries_match_the_headers() {
        // dev_mmu.h: PDE aperture 2:1 (1 = video), address 32:8; dual PDE big address 32:4, over 256.
        assert_eq!(pde(0x1_E8FC_1000), 1 << 1 | 0x1E8FC1 << 8);
        assert_eq!(pde(0x1100) >> 4, 0x11);
        assert_eq!(pde_target(pde(0x1_E8FC_1000)), Some(0x1_E8FC_1000));
        assert_eq!(pde_target(SPARSE), None);
        assert_eq!(pte(video(0x1_E8FC_5000), PAGE, Attr::of(6)), 6 << 56 | 0x1E8FC5 << 8 | 1);
        let sys = Backing { aperture: Aperture::SysCoherent, pa: 0xFFF0_1234_5000 };
        assert_eq!(pte(sys, PAGE, Attr::of(6)), 6 << 56 | 0xF_FF01_2345 << 8 | 1 << 3 | 2 << 1 | 1);
        assert_eq!(pte(sys, PAGE, Attr { cached: true, ..Attr::of(6) }) & VOLATILE, 0);
        // A compressible kind: the line of the 64 KiB (or 2 MiB) page, never in system memory.
        let line = |e: u64| e >> 36 & 0xF_FFFF;
        assert_eq!(line(pte(video(0x12_3000), PAGE, Attr::of(8))), 1 + 0x12);
        assert_eq!(line(pte(video(0x120_0000), UNIT, Attr::of(8))), 1 + 0x120);
        assert_eq!(line(pte(video(0x12_3000), PAGE, Attr::of(6))), 0);
        assert_eq!(RM_RANGE, (0xC0_0000_0000, 0xC2_0000_0000));
        // The guest's decoder reads the cancel as nvidia-uvm's own.
        let p = cancel_push(0x1_E8FC_1000, 0x7F12_3456_7ABC, 3);
        assert_eq!(p[1] & 0xFFF, 1 << 11 | 67);
        assert_eq!(
            crate::uvm::fault_op(p[1], p[2], p[3], p[4]),
            Some(crate::uvm::FaultOp::CancelVa { pdb: Some(crate::fb::Target::Fb(0x1_E8FC_1000)), va: 0x7F12_3456_7000, writes: false })
        );
    }

    #[test]
    fn the_rm_keeps_its_entry_and_its_range() {
        let mut c = Card::default();
        let mut t = tables(&mut c);
        let pd2 = pde_target(c.vram.at(t.root())).unwrap();
        assert_eq!(pde_target(c.vram.at(pd2 + 8 * RM_SLOT as u64)), Some(t.tables[1].pa));
        for va in [RM_VA, RM_VA + RM_SIZE / 2, RM_RANGE.1 - UNIT] {
            assert_eq!(c.vram.walk(t.root(), va), Hit::Rm);
            assert_eq!(t.map(&mut c, va, UNIT, UNIT, video(0), Attr::of(6)), Err(INVALID_ADDRESS));
            assert_eq!(t.alloc_object(&mut c, va, UNIT, true), Err(INVALID_ADDRESS));
        }
        // A range over it, one past the end, and an unaligned one.
        assert!(t.alloc_object(&mut c, 0, 1 << 46, true).is_err());
        assert!(t.map(&mut c, VA_END, PAGE, PAGE, video(0), Attr::of(6)).is_err());
        assert!(t.map(&mut c, 0x1000, BIG, BIG, video(0), Attr::of(6)).is_err());
        assert!(t.map(&mut c, 0, BIG, BIG, video(0x1000), Attr::of(6)).is_err());
        assert!(t.map(&mut c, 0, PAGE, 0x2000, video(0), Attr::of(6)).is_err());
        t.restore_root();
        assert_eq!(c.vram.at(t.root()), pde(0x9_9000));
        // A host that uses another entry is refused.
        let mut two = RM_PD2;
        two[0] = 2;
        assert!(rm_pd1_of(&two).is_err());
        two[0] = 0;
        two[RM_SLOT] = 0x1234_5004;
        assert!(rm_pd1_of(&two).is_err(), "a PD1 in system memory");
    }

    /// The rest of the RM's 256 GiB slot is the guest's: CUDA allocates downwards from 896 GiB.
    #[test]
    fn the_guest_has_the_rest_of_the_rms_slot() {
        let mut c = Card::default();
        let mut t = tables(&mut c);
        let vas = [RM_RANGE.1, 0xDF_FDFE_0000, 0x100_0000_0000 - BIG];
        let o = t.alloc_object(&mut c, RM_RANGE.1 + (4 << 30), 6 << 30, true).unwrap();
        for (i, va) in vas.into_iter().enumerate() {
            t.map(&mut c, va, BIG, BIG, video((i as u64) << 20), Attr::of(6)).unwrap();
        }
        // A copy that fails: the change stays owed and reaches the card with the next commit.
        c.no_copy.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(t.commit(&c).is_err());
        assert!(t.owed());
        assert_eq!(c.vram.walk(t.root(), vas[1]), Hit::Fault);
        c.no_copy.store(false, std::sync::atomic::Ordering::Relaxed);
        t.commit(&c).unwrap();
        for (i, va) in vas.into_iter().enumerate() {
            assert_eq!(c.vram.walk(t.root(), va), page((i as u64) << 20, BIG));
            t.unmap(&mut c, va, BIG).unwrap();
        }
        assert_eq!(c.vram.walk(t.root(), RM_RANGE.1 + (5 << 30)), Hit::Sparse);
        assert_eq!(c.vram.walk(t.root(), RM_RANGE.1 + (10 << 30)), Hit::Fault);
        t.free_object(&mut c, o).unwrap();
        t.commit(&c).unwrap();
        // Empty again, the RM's PD1 stays with the RM's entries only.
        assert_eq!(c.vram.walk(t.root(), RM_VA), Hit::Rm);
        let pd1 = t.tables[1].pa;
        assert!((16..512).all(|i| c.vram.at(pd1 + 8 * i) == 0));
        assert_eq!(t.tables.len() - t.free.len() - t.free_big.len(), 2);
    }

    #[test]
    fn pages_of_every_size_side_by_side() {
        let mut c = Card::default();
        let mut t = tables(&mut c);
        let base = 0x7F00_0000_0000;
        t.map(&mut c, base, 3 * UNIT, UNIT, video(0x4000_0000), Attr::of(6)).unwrap();
        t.map(&mut c, base + 3 * UNIT, 4 * BIG, BIG, video(0x5000_0000), Attr::of(6)).unwrap();
        t.map(&mut c, base + 3 * UNIT + 4 * BIG, 0x3000, PAGE, video(0x6000_0000), Attr::of(6)).unwrap();
        // Nothing reaches the card before the commit.
        assert_eq!(c.vram.walk(t.root(), base), Hit::Fault);
        t.commit(&c).unwrap();
        assert_eq!(c.vram.walk(t.root(), base + 2 * UNIT + 5), page(0x4040_0000, UNIT));
        assert_eq!(c.vram.walk(t.root(), base + 3 * UNIT + 3 * BIG), page(0x5003_0000, BIG));
        assert_eq!(c.vram.walk(t.root(), base + 3 * UNIT + 4 * BIG + 0x2000), page(0x6000_2000, PAGE));
        assert_eq!(c.vram.walk(t.root(), base + 3 * UNIT + 4 * BIG + 0x3000), Hit::Fault);
        // Part of a page cannot go.
        assert_eq!(t.unmap(&mut c, base, PAGE), Err(INVALID_STATE));
        assert_eq!(t.unmap(&mut c, base + 3 * UNIT, PAGE), Err(INVALID_STATE));
        // The last leaf of a table takes the table with it.
        t.unmap(&mut c, base, 3 * UNIT + 4 * BIG + 0x3000).unwrap();
        t.commit(&c).unwrap();
        assert_eq!(c.vram.walk(t.root(), base), Hit::Fault);
        let pd2 = pde_target(c.vram.at(t.root())).unwrap();
        assert_eq!(c.vram.at(pd2 + 8 * 0x1FC), 0, "an empty PD1 is taken out");
        assert_eq!(t.stats.replaced, 0);
    }

    #[test]
    fn a_table_taken_out_is_used_again_only_after_the_invalidate() {
        let mut c = Card::default();
        let mut t = tables(&mut c);
        t.map(&mut c, 0, PAGE, PAGE, video(0), Attr::of(6)).unwrap();
        t.commit(&c).unwrap();
        t.unmap(&mut c, 0, PAGE).unwrap();
        assert_eq!((t.limbo.len(), t.free.len()), (3, 0));
        c.broken = true;
        assert!(t.commit(&c).is_err());
        assert_eq!((t.limbo.len(), t.free.len()), (3, 0));
        assert!(t.owed());
        c.broken = false;
        t.commit(&c).unwrap();
        assert_eq!((t.limbo.len(), t.free.len()), (0, 3));
        assert!(!t.owed());
        // Every table is zero on the card when it goes back.
        for i in &t.free {
            let tb = &t.tables[*i as usize];
            assert!((0..512).all(|q| c.vram.at(tb.pa + 8 * q) == 0));
        }
        let before = t.tables.len();
        t.map(&mut c, UNIT, PAGE, PAGE, video(0), Attr::of(6)).unwrap();
        assert_eq!(t.tables.len(), before);
    }

    #[test]
    fn sparse_ranges_read_zero_around_what_is_mapped() {
        let mut c = Card::default();
        let mut t = tables(&mut c);
        // From inside one 512 MiB slot over a whole one into a third.
        let (lo, hi) = (0x1000_0000, 0x1000_0000 + (1 << 30));
        let o = t.alloc_object(&mut c, lo, hi - lo, true).unwrap();
        t.commit(&c).unwrap();
        for va in [lo, lo + 0x1234_5678, 0x2000_0000, hi - 1] {
            assert_eq!(c.vram.walk(t.root(), va), Hit::Sparse, "{va:#x}");
        }
        assert_eq!(c.vram.walk(t.root(), lo - 1), Hit::Fault);
        assert_eq!(c.vram.walk(t.root(), hi), Hit::Fault);
        // One page of each size in it, one of them in the slot that is sparse as a whole.
        t.map(&mut c, 0x2000_0000 + BIG, BIG, BIG, video(0x100_0000), Attr::of(6)).unwrap();
        t.map(&mut c, 0x2000_0000 + 5 * BIG, PAGE, PAGE, video(0x200_0000), Attr::of(6)).unwrap();
        t.map(&mut c, lo, UNIT, UNIT, video(0x300_0000 & !(UNIT - 1)), Attr::of(6)).unwrap();
        t.commit(&c).unwrap();
        assert_eq!(c.vram.walk(t.root(), 0x2000_0000 + BIG), page(0x100_0000, BIG));
        assert_eq!(c.vram.walk(t.root(), 0x2000_0000 + 5 * BIG), page(0x200_0000, PAGE));
        assert_eq!(c.vram.walk(t.root(), lo), page(0x300_0000 & !(UNIT - 1), UNIT));
        for va in [0x2000_0000, 0x2000_0000 + 2 * BIG, 0x2000_0000 + 5 * BIG + PAGE, 0x2000_0000 + UNIT, lo + UNIT] {
            assert_eq!(c.vram.walk(t.root(), va), Hit::Sparse, "{va:#x}");
        }
        // What is unmapped in it is sparse again; the object takes all with it.
        t.unmap(&mut c, 0x2000_0000 + BIG, BIG).unwrap();
        t.unmap(&mut c, lo, UNIT).unwrap();
        t.commit(&c).unwrap();
        assert_eq!(c.vram.walk(t.root(), 0x2000_0000 + BIG), Hit::Sparse);
        assert_eq!(c.vram.walk(t.root(), lo), Hit::Sparse);
        t.free_object(&mut c, o).unwrap();
        t.commit(&c).unwrap();
        for va in [lo, 0x2000_0000 + 5 * BIG, hi - 1] {
            assert_eq!(c.vram.walk(t.root(), va), Hit::Fault, "{va:#x}");
        }
        assert_eq!(t.free_object(&mut c, o), Err(INVALID_STATE));
    }

    /// The tables of a VA space with page faults have no part of the RM; the context buffers get
    /// the RM's own PTEs in the range that is the RM's elsewhere.
    #[test]
    fn context_buffers_in_tables_that_are_all_ours() {
        let mut c = Card::default();
        let first = c.table_chunk(CHUNK).unwrap();
        let mut t = Tables::external(first);
        let walk = |c: &Card, t: &Tables, va| c.vram.walk_from(t.root(), va, false);
        let a = t.place_context(0x5000, BIG).unwrap();
        let b = t.place_context(3 * UNIT + 1, UNIT).unwrap();
        assert_eq!((a, b), (RM_RANGE.0, RM_RANGE.0 + UNIT));
        assert_eq!(t.place_context(RM_RANGE.1 - RM_RANGE.0, PAGE), None);
        let small: Vec<u64> = (0..5).map(|i| pte(video(0x7000 + i * PAGE), PAGE, Attr::of(0))).collect();
        assert_eq!(t.map_context(&mut c, a, PAGE, 0, &small[..3]), Ok(3));
        assert_eq!(t.map_context(&mut c, a, PAGE, 3, &small[3..]), Ok(2));
        // A PTE of 2 MiB is two qwords, and the pages end with the buffer.
        let big = pte(video(0x40_0000), UNIT, Attr::of(0));
        assert_eq!(t.map_context(&mut c, b, UNIT, 2, &[big, 0]), Ok(1));
        assert_eq!(t.map_context(&mut c, b, UNIT, 4, &[big, 0]), Err(INVALID_ADDRESS));
        t.map(&mut c, 0x20_0000, PAGE, PAGE, video(0x9000), Attr::of(6)).unwrap();
        t.commit(&c).unwrap();
        for i in 0..5 {
            assert_eq!(walk(&c, &t, a + i * PAGE), Hit::Page(small[i as usize], PAGE));
            assert_eq!(t.entry(a + i * PAGE), small[i as usize]);
        }
        assert_eq!(walk(&c, &t, a + 5 * PAGE), Hit::Fault);
        assert_eq!(walk(&c, &t, b + 2 * UNIT), Hit::Page(big, UNIT));
        assert_eq!(walk(&c, &t, 0x20_0000), page(0x9000, PAGE));
        t.free_context(&mut c, a).unwrap();
        t.commit(&c).unwrap();
        assert_eq!(walk(&c, &t, a), Hit::Fault);
        assert_eq!(walk(&c, &t, b + 2 * UNIT), Hit::Page(big, UNIT));
        assert_eq!(t.place_context(PAGE, PAGE), Some(a));
    }

    /// While flooded no access faults, but for one below the context buffers; then all is as before.
    #[test]
    fn a_flood_leaves_no_fault_and_goes_without_a_trace() {
        let mut c = Card::default();
        let first = c.table_chunk(CHUNK).unwrap();
        let mut t = Tables::external(first);
        let (base, ro) = (0x7F00_0000_0000, Attr { prot: 1, ..Attr::of(6) });
        let ctx = t.place_context(UNIT, UNIT).unwrap();
        let saved = pte(video(0x7000), PAGE, Attr { prot: 1, ..Attr::of(0) });
        t.map_context(&mut c, ctx, PAGE, 0, &[saved]).unwrap();
        t.map(&mut c, base, UNIT, UNIT, video(0x4000_0000), Attr::of(6)).unwrap();
        t.map(&mut c, base + UNIT, UNIT, UNIT, video(0x4020_0000), ro).unwrap();
        t.map(&mut c, base + 2 * UNIT + BIG, BIG, BIG, video(0x5000_0000), Attr::of(6)).unwrap();
        t.map(&mut c, base + 3 * UNIT + PAGE, PAGE, PAGE, video(0x6000_0000), Attr::of(6)).unwrap();
        t.map(&mut c, base + 3 * UNIT + 2 * PAGE, PAGE, PAGE, video(0x6000_1000), ro).unwrap();
        t.commit(&c).unwrap();
        let before = c.vram.0.lock().unwrap().clone();
        let walk = |c: &Card, va| c.vram.walk_from(t.root(), va, false);
        let holes = [0, PAGE, base - 1, base + 2 * UNIT, base + 3 * UNIT, base + 4 * UNIT, base + (1 << 40), VA_END - 1, (1 << 48) + 1];
        assert!(holes.iter().all(|va| walk(&c, *va) == Hit::Fault));
        assert_eq!(walk(&c, base + UNIT), Hit::Page(pte(video(0x4020_0000), UNIT, ro), UNIT));

        t.flood(&c, true).unwrap();
        let walk = |c: &Card, t: &Tables, va| c.vram.walk_from(t.root(), va, false);
        for va in holes.into_iter().chain([base + UNIT, base + 3 * UNIT + 2 * PAGE]) {
            assert_eq!(walk(&c, &t, va), Hit::Sparse, "{va:#x}");
        }
        assert_eq!(walk(&c, &t, base), page(0x4000_0000, UNIT));
        assert_eq!(walk(&c, &t, base + 2 * UNIT + BIG), page(0x5000_0000, BIG));
        assert_eq!(walk(&c, &t, base + 3 * UNIT + PAGE), page(0x6000_0000, PAGE));
        assert_eq!(walk(&c, &t, ctx), Hit::Page(saved, PAGE));
        // What the guest changes meanwhile leaves no hole either.
        t.unmap(&mut c, base, UNIT).unwrap();
        t.commit(&c).unwrap();
        assert_eq!(walk(&c, &t, base), Hit::Sparse);
        t.map(&mut c, base, UNIT, UNIT, video(0x4000_0000), Attr::of(6)).unwrap();

        t.flood(&c, false).unwrap();
        assert!(!t.is_flooded());
        let after = c.vram.0.lock().unwrap().clone();
        assert!(before.iter().all(|(pa, e)| after[pa] == *e));
        assert!(after.iter().all(|(pa, e)| *e == before.get(pa).copied().unwrap_or(0)));
    }

    #[test]
    fn a_map_without_room_for_its_tables_leaves_nothing() {
        let mut c = Card { limit: Some(1), ..Default::default() };
        let mut t = tables(&mut c);
        // 63 tables fit in the first chunk, 100 are needed.
        assert_eq!(t.map(&mut c, 0x4000_0000, 100 * UNIT, PAGE, video(0), Attr::of(6)), Err(NO_MEMORY));
        t.commit(&c).unwrap();
        for i in 0..100 {
            assert_eq!(c.vram.walk(t.root(), 0x4000_0000 + i * UNIT), Hit::Fault);
        }
        assert!(t.map(&mut c, 0x4000_0000, 10 * UNIT, PAGE, video(0), Attr::of(6)).is_ok());
    }

    /// Random maps, unmaps and objects against a model of what every page must be.
    #[test]
    fn random_changes_match_a_page_by_page_model() {
        let mut c = Card::default();
        let mut t = tables(&mut c);
        let base = 0x3FF0_0000_u64; // the units lie on both sides of a 512 MiB boundary
        const UNITS: u64 = 16;
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Want {
            None,
            Sparse,
            At(u64, u64),
        }
        let n = (UNITS * UNIT / PAGE) as usize;
        let mut want = vec![Want::None; n];
        let mut objects: Vec<(u32, u64, u64, bool)> = Vec::new();
        let mut maps: Vec<(u64, u64)> = Vec::new();
        let mut x = 0x9E37_79B9_7F4A_7C15_u64;
        let mut rnd = |m: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % m
        };
        let base = base & !(UNIT - 1);
        for step in 0..3000u64 {
            let at = |va: u64| ((va - base) / PAGE) as usize;
            match rnd(4) {
                0 => {
                    let (lo, len) = if rnd(2) == 0 {
                        (base + rnd(UNITS) * UNIT, (1 + rnd(3)) * UNIT)
                    } else {
                        (base + rnd(UNITS) * UNIT + rnd(16) * BIG, (1 + rnd(16)) * BIG)
                    };
                    let sparse = rnd(2) == 0;
                    let hi = lo + len;
                    if hi > base + UNITS * UNIT || objects.iter().any(|o| lo < o.2 && hi > o.1) {
                        continue;
                    }
                    let o = t.alloc_object(&mut c, lo, len, sparse).unwrap();
                    objects.push((o, lo, hi, sparse));
                    if sparse {
                        want[at(lo)..at(hi)].fill(Want::Sparse);
                    }
                }
                1 if !objects.is_empty() => {
                    let (o, lo, hi, _) = objects.swap_remove(rnd(objects.len() as u64) as usize);
                    t.free_object(&mut c, o).unwrap();
                    want[at(lo)..at(hi)].fill(Want::None);
                    maps.retain(|(a, _)| *a < lo || *a >= hi);
                }
                2 if !maps.is_empty() => {
                    let (lo, len) = maps.swap_remove(rnd(maps.len() as u64) as usize);
                    t.unmap(&mut c, lo, len).unwrap();
                    let sparse = objects.iter().any(|o| o.3 && lo >= o.1 && lo + len <= o.2);
                    want[at(lo)..at(lo + len)].fill(if sparse { Want::Sparse } else { Want::None });
                }
                _ if !objects.is_empty() => {
                    let (_, lo, hi, _) = objects[rnd(objects.len() as u64) as usize];
                    let size = [PAGE, BIG, UNIT][rnd(3) as usize];
                    let a = (lo + rnd((hi - lo) / PAGE) * PAGE).next_multiple_of(size);
                    let len = (1 + rnd(4)) * size;
                    let free = a + len <= hi && !maps.iter().any(|(m, l)| {
                        // The shadow never has a 2 MiB page and smaller ones in one unit, nor
                        // pages of both small sizes in one 64 KiB.
                        let g = if size == UNIT || *l % UNIT == 0 { UNIT } else { BIG };
                        a & !(g - 1) < (m + l).next_multiple_of(g) && a + len > m & !(g - 1)
                    });
                    if !free {
                        continue;
                    }
                    let pa = (step + 1) * (16 << 20);
                    t.map(&mut c, a, len, size, video(pa), Attr::of(6)).unwrap();
                    for i in 0..len / PAGE {
                        want[at(a) + i as usize] = Want::At(pa + i * PAGE, size);
                    }
                    maps.push((a, len));
                }
                _ => continue,
            }
            if step % 7 != 0 {
                continue;
            }
            t.commit(&c).unwrap();
            for (i, w) in want.iter().enumerate().step_by(if step % 49 == 0 { 1 } else { 13 }) {
                let va = base + i as u64 * PAGE;
                let got = match c.vram.walk(t.root(), va) {
                    Hit::Fault => Want::None,
                    Hit::Sparse => Want::Sparse,
                    Hit::Page(e, size) => Want::At(((e >> 8 & 0x1FF_FFFF) << 12) + (va & (size - 1)), size),
                    Hit::Rm => unreachable!(),
                };
                assert_eq!(got, *w, "step {step}, va {va:#x}");
            }
        }
        assert_eq!(t.stats.replaced, 0);
        for (o, ..) in objects {
            t.free_object(&mut c, o).unwrap();
        }
        t.commit(&c).unwrap();
        assert_eq!(t.tables.len() - t.free.len() - t.free_big.len(), 2, "only the PD2 and the RM's PD1 are left");
    }
}
