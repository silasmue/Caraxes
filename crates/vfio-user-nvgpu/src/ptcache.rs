// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Incremental walk of one guest GMMU tree (docs/caraxes/mapping.md §1).
//!
//! The shadow VA space (shadow.rs) mirrors the leaves of a guest root. Before this module
//! every mapping change re-walked the whole tree through uncached BAR1 reads (about 30 ms
//! for a CUDA context, 0.5 s for half a million leaves). The cache keeps, per root, a copy
//! of every directory table it read, the leaves of every 2 MiB unit (one PD0 entry), and
//! for every table page in VRAM the nodes that read it. The FB store sees every guest write
//! to VRAM (BAR1/BAR2/PRAMIN are trapped), so `FakeFb::note_write` marks the written table
//! pages dirty, and [`WalkCache::update`] re-reads only those: a changed directory entry
//! drops the old subtree and walks the new one, a changed page table recomputes its unit.
//! The result is the set of units whose leaves may have changed, so the mirror diffs only
//! those. A table in guest sysmem cannot be watched (its writes never reach the device); a
//! tree with one is re-walked in full every time, as before.
//!
//! Geometry (Turing GMMU v2, 49-bit VA, fb-model.md §1.5): PD3 (the root, 4 entries, VA
//! 48:47) -> PD2 (512, 46:38) -> PD1 (512, 37:29) -> PD0 (256 dual entries of 16 bytes,
//! 28:21) -> a 64 KiB big-page table (32 entries, 20:16, 256 bytes) and a 4 KiB small-page
//! table (512 entries, 20:12). A valid PD0 low qword is a 2 MiB PTE.
//!
//! Entries no driver writes are malformed: a PD3/PD2/PD1 entry with bit 0 set (v2 has no
//! PTE above PD0), a PTE of kind 0x07 (NV_MMU_PTE_KIND_INVALID) or above 0x0f, and a 64 KiB
//! or 2 MiB PTE off its alignment. They are neither followed nor turned into leaves, and
//! [`WalkCache::malformed`] counts them: a walk from a wrong root reads data words as
//! entries (P17: a PD1 installed as the root, 2 MiB "leaves" of kind 0xff), so a count well
//! above zero says the root is wrong.

use std::collections::{BTreeMap, BTreeSet};

use crate::fb::Target;
use crate::pagemap::{PageMap, PageSet};

/// One present leaf: `(va, target, size, kind)`.
pub type Leaf = (u64, Target, u64, u8);

/// A table page's copy, line by line: a table of 64 KiB pages has four of the 64 lines, and
/// nvidia-uvm links and unlinks one whenever a 2 MiB block is split or whole again.
struct TablePage {
    words: Box<[u64; 512]>,
    /// The lines of eight words that were read.
    have: u64,
}

impl TablePage {
    fn empty() -> Self {
        TablePage { words: Box::new([0; 512]), have: 0 }
    }

    /// The lines that hold words `[off, off + n)`; `n` is at least one.
    fn lines(off: usize, n: usize) -> u64 {
        let (first, last) = (off / 8, (off + n - 1) / 8);
        (u64::MAX >> (63 - (last - first))) << first
    }

    /// The words to read before `[off, off + n)` is known: the first and how many.
    fn missing(&self, off: usize, n: usize) -> Option<(usize, usize)> {
        Self::span(Self::lines(off, n) & !self.have)
    }

    /// The words from the first of `lines` to the last.
    fn span(lines: u64) -> Option<(usize, usize)> {
        (lines != 0).then(|| {
            let (first, last) = (lines.trailing_zeros() as usize, 63 - lines.leading_zeros() as usize);
            (8 * first, 8 * (last - first + 1))
        })
    }

    /// `words` were read from word `first` on; a line that was there stays as it is.
    fn fill(&mut self, first: usize, words: &[u64]) {
        for (i, line) in words.chunks_exact(8).enumerate().map(|(i, l)| (first / 8 + i, l)) {
            if self.have & 1 << i == 0 {
                self.words[8 * i..8 * i + 8].copy_from_slice(line);
                self.have |= 1 << i;
            }
        }
    }

    fn get(&self, off: usize, n: usize) -> Option<&[u64]> {
        self.missing(off, n).is_none().then(|| &self.words[off..off + n])
    }
}

/// A 2 MiB unit: one PD0 entry.
pub const UNIT: u64 = 2 << 20;

/// So long a unit's lost leaves are remembered at least, in ns ([`WalkCache::lost_at`]).
const LOST_FOR: u64 = 1_000_000_000;

/// A generation stamp unique in the process: a cache keyed by stamps from several sources
/// (the walks, the registry, mirror.rs `SetBStamp`) never mistakes a new source for an old
/// one, even across a dropped walk or a replaced registry.
pub fn fresh_generation() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// [`WalkCache::observable`]: memory as `(start, bytes)`, and table page numbers.
pub type Observable = (Vec<(Target, u64)>, Vec<u64>);

/// The bit that marks a guest-RAM page in a page key (FB page number, or guest-RAM page
/// number with this bit; bar2area.rs keys its live pages the same way).
pub const SYS_KEY: u64 = 1 << 63;

/// The page keys `[lo, hi)` that `n` bytes at `t` touch (empty for other targets).
fn key_range(t: Target, n: u64) -> (u64, u64) {
    match t {
        _ if n == 0 => (0, 0),
        Target::Fb(pa) => (pa >> 12, (pa.saturating_add(n - 1) >> 12) + 1),
        Target::Sys(pa) => ((pa >> 12) | SYS_KEY, ((pa.saturating_add(n - 1) >> 12) + 1) | SYS_KEY),
        _ => (0, 0),
    }
}

/// The keys among `keys` (ascending) in `[lo, hi)`.
fn keys_between(keys: &[u64], lo: u64, hi: u64) -> &[u64] {
    let i = keys.partition_point(|k| *k < lo);
    let j = i + keys[i..].partition_point(|k| *k < hi);
    &keys[i..j]
}

/// The keys among `keys` (ascending page keys, [`SYS_KEY`] for guest RAM) that the memory
/// `pieces` (`(start, bytes)`) touches, ascending.
pub fn keys_in(pieces: &[(Target, u64)], keys: &[u64]) -> Vec<u64> {
    let mut out = Vec::new();
    for &(t, n) in pieces {
        let (lo, hi) = key_range(t, n);
        out.extend_from_slice(keys_between(keys, lo, hi));
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// VA ranges `[lo, hi)` sorted and merged, so that their ends ascend as well.
fn merged_exclusions(exclude: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut ex: Vec<(u64, u64)> = exclude.iter().copied().filter(|(lo, hi)| lo < hi).collect();
    ex.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ex.len());
    for (lo, hi) in ex {
        match merged.last_mut() {
            Some(last) if lo <= last.1 => last.1 = last.1.max(hi),
            _ => merged.push((lo, hi)),
        }
    }
    merged
}

/// The memory of leaf `(va, t, size)` outside every range of `ex` ([`merged_exclusions`]):
/// `f(start, bytes)` per piece.
fn leaf_pieces(ex: &[(u64, u64)], &(va, t, size, _): &Leaf, mut f: impl FnMut(Target, u64)) {
    let (lo, hi) = (va, va + size);
    let mut at = lo;
    let first = ex.partition_point(|(_, xhi)| *xhi <= lo);
    for &(xlo, xhi) in &ex[first..] {
        if xlo >= hi {
            break;
        }
        if xlo > at {
            f(offset(t, at - lo), xlo - at);
        }
        at = at.max(xhi);
        if at >= hi {
            break;
        }
    }
    if at < hi {
        f(offset(t, at - lo), hi - at);
    }
}

/// The page-key spans `[lo, hi)` of a unit's FB and guest-RAM leaves (empty: `lo >= hi`).
fn leaf_spans(leaves: &[Leaf]) -> [(u64, u64); 2] {
    let mut spans = [(u64::MAX, 0), (u64::MAX, 0)];
    for &(_, t, size, _) in leaves {
        let (lo, hi) = key_range(t, size);
        let s = &mut spans[usize::from(matches!(t, Target::Sys(_)))];
        if lo < hi {
            s.0 = s.0.min(lo);
            s.1 = s.1.max(hi);
        }
    }
    spans
}

/// `t` moved on by `by` bytes.
fn offset(t: Target, by: u64) -> Target {
    match t {
        Target::Fb(pa) => Target::Fb(pa + by),
        Target::Sys(pa) => Target::Sys(pa + by),
        t => t,
    }
}

/// Reads `n` consecutive qwords of a page table.
pub trait TableReader {
    fn block(&self, table: Target, n: usize) -> Option<Vec<u64>>;
}

/// Who read a table page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Use {
    /// A directory table of `level` (3 = root .. 0 = PD0) covering VAs from `va`.
    Dir(u8, u64),
    /// The page tables of the 2 MiB unit at `va`.
    Unit(u64),
}

struct Dir {
    at: Target,
    entries: Vec<u64>,
    /// Its malformed entries.
    bad: usize,
    /// Its sparse entries ([`sparse_entries`]).
    sparse: usize,
}

struct Unit {
    /// The PD0 dual entry the unit was built from.
    lo: u64,
    hi: u64,
    /// The FB pages of its big and small page tables (for the use map).
    pages: Vec<u64>,
    leaves: Vec<Leaf>,
    /// The page-key spans of its FB and guest-RAM leaves ([`leaf_spans`]).
    spans: [(u64, u64); 2],
    /// Its malformed PTEs.
    bad: usize,
    /// Its sparse PTEs of 2 MiB, 64 KiB and 4 KiB, and the lowest VA of one (`u64::MAX`: none).
    sparse: [u32; 3],
    sparse_low: u64,
    /// The VA ranges its PTEs make sparse, merged and ascending ([`unit_sparse_runs`]).
    sparse_runs: Vec<(u64, u64)>,
    /// Its leaves by census slot ([`Census`]).
    census: [u16; Census::SLOTS],
    /// The VAs of its system-memory leaves whose PTE is not volatile, ascending
    /// ([`WalkCache::unit_cached_sys`]).
    cached_sys: Vec<u64>,
    /// The leaves the guest restricts, ascending by VA ([`WalkCache::unit_protected`]).
    protected: Vec<(u64, u8)>,
}

/// Qwords of a directory table of `level`.
fn entries_of(level: u8) -> usize {
    if level == 3 {
        4
    } else {
        512
    }
}

/// VA span of one entry of a directory table of `level` (PD0: one dual entry).
fn entry_span(level: u8) -> u64 {
    match level {
        3 => 1 << 47,
        2 => 1 << 38,
        1 => 1 << 29,
        _ => UNIT,
    }
}

/// VA span of a whole directory table of `level`.
fn table_span(level: u8) -> u64 {
    match level {
        3 => 1 << 49,
        0 => UNIT * 256,
        l => entry_span(l) * 512,
    }
}

/// Follow a PDE (PD3/PD2/PD1 entry or the small-table half of a dual PDE).
pub fn next_table(entry: u64) -> Option<Target> {
    match (entry >> 1) & 3 {
        1 => Some(Target::Fb(((entry >> 8) & 0x1FF_FFFF) << 12)),
        2 | 3 => Some(Target::Sys(((entry >> 8) & 0x3FFF_FFFF_FFFF) << 12)),
        _ => None,
    }
}

/// The big-page table of a dual PDE's low qword.
pub fn big_table(lo: u64) -> Option<Target> {
    match (lo >> 1) & 3 {
        1 => Some(Target::Fb(((lo >> 4) & 0x1FFF_FFFF) << 8)),
        2 | 3 => Some(Target::Sys(((lo >> 4) & 0x3_FFFF_FFFF_FFFF) << 8)),
        _ => None,
    }
}

/// A valid PTE as a leaf (invalid and sparse entries have nothing physical to mirror).
fn leaf(pte: u64, va: u64, size: u64) -> Option<Leaf> {
    if pte & 1 == 0 {
        return None;
    }
    let kind = (pte >> 56) as u8;
    let t = match (pte >> 1) & 3 {
        0 => Target::Fb(((pte >> 8) & 0x1FF_FFFF) << 12),
        2 | 3 => Target::Sys(((pte >> 8) & 0x3FFF_FFFF_FFFF) << 12),
        _ => return None,
    };
    Some((va, t, size, kind))
}

/// A sparse PTE: invalid with the volatile bit (NV_MMU_VER2_PTE_VALID 0:0, _VOL 3:3). The
/// card reads it as zero and drops a write, without a fault (kern_gmmu_gm200.c
/// `kgmmuFmtFamiliesInit_GM200`); the shadow mirrors its VA as a sparse host object
/// (shadow.rs, "Sparse ranges").
fn sparse_pte(pte: u64) -> bool {
    pte & 0x9 == 0x8
}

/// A sparse directory entry or dual-PDE half: no aperture (2:1) and the volatile bit (3:3).
fn sparse_pde(entry: u64) -> bool {
    entry & 0xF == 0x8
}

/// A sparse dual PDE as the RM writes it (`sparsePdeMulti`, kern_gmmu_gm200.c:57-70): no
/// aperture in either half and the big half's volatile bit. A volatile bit beside a table
/// in the other half is no state of the RM's; what the card makes of it is not known, so
/// it is counted ([`sparse_entries`]) and not mirrored.
fn sparse_dual(lo: u64, hi: u64) -> bool {
    sparse_pde(lo) && hi & 0x6 == 0
}

/// Append `[lo, hi)` to ascending ranges, merging it with an adjacent last one.
fn push_range(out: &mut Vec<(u64, u64)>, lo: u64, hi: u64) {
    match out.last_mut() {
        Some(last) if last.1 == lo => last.1 = hi,
        _ => out.push((lo, hi)),
    }
}

/// The VA ranges of the 2 MiB unit at `va` that its page tables make sparse, merged and
/// ascending. `big` is the 64 KiB table (32 PTEs), `small` the 4 KiB one (512 PTEs), as far
/// as the dual PDE names them. The rules are the states the RM writes (mmu_walk.c
/// `_mmuWalkResolveSubLevelConflicts`: of the two tables at most one holds a VA):
/// - a valid 64 KiB PTE is a page; nothing below it counts;
/// - a sparse 64 KiB PTE makes its 64 KiB sparse. A valid 4 KiB PTE below it is a state the
///   RM never leaves; the walk takes it as a leaf ([`leaf`]), so its 4 KiB are left out;
/// - under an invalid 64 KiB PTE (or without a big table) each sparse 4 KiB PTE makes its
///   4 KiB sparse.
fn unit_sparse_runs(va: u64, big: Option<&[u64]>, small: Option<&[u64]>) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for i in 0..32usize {
        let b = big.map_or(0, |b| b[i]);
        if b & 1 == 1 {
            continue;
        }
        let at = va | ((i as u64) << 16);
        match small {
            None if sparse_pte(b) => push_range(&mut out, at, at + 0x1_0000),
            None => {}
            Some(s) => {
                for (j, pte) in s[i * 16..i * 16 + 16].iter().enumerate() {
                    let sparse = if sparse_pte(b) { pte & 1 == 0 } else { sparse_pte(*pte) };
                    if sparse {
                        let p = at | ((j as u64) << 12);
                        push_range(&mut out, p, p + 0x1000);
                    }
                }
            }
        }
    }
    out
}

/// The sparse entries of a directory table of `level` (PD0: both halves of each dual entry).
fn sparse_entries(level: u8, entries: &[u64]) -> usize {
    if level > 0 {
        return entries.iter().filter(|e| sparse_pde(**e)).count();
    }
    entries
        .chunks_exact(2)
        .filter(|d| d[0] & 1 == 0)
        .map(|d| sparse_pde(d[0]) as usize + (d[1] & 0xE == 0x8) as usize)
        .sum()
}

/// The sparse entries of a cached tree: directory entries (dual-PDE halves counted each)
/// and PTEs of 2 MiB (none in v2), 64 KiB and 4 KiB.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sparse {
    pub dirs: usize,
    pub ptes: [usize; 3],
}

impl Sparse {
    pub fn total(&self) -> usize {
        self.dirs + self.ptes.iter().sum::<usize>()
    }
}

/// Diagnostic census of a cached tree's leaves: counts by page size (2 MiB, 64 KiB, 4 KiB),
/// aperture (NV_MMU_VER2_PTE_APERTURE 2:1: video memory 0, system memory coherent 2 and
/// non-coherent 3) and the guest's volatile (_VOL 3:3) and read-only (_READ_ONLY 6:6) bits.
/// The card reads and writes a volatile page's memory on every access (gmmu_fmt.h
/// `fldVolatile`); a page without the bit may be held in the card's L2 cache. The shadow
/// keeps neither bit: a guest-RAM leaf is mapped with the host allocation's cache attribute
/// and read-write (hostmem.rs `os_descriptor`, `map_dma_fixed`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Census {
    n: [u64; Census::SLOTS],
}

impl Default for Census {
    fn default() -> Self {
        Census { n: [0; Census::SLOTS] }
    }
}

impl Census {
    const SLOTS: usize = 36;
    /// The page sizes, in slot order.
    pub const SIZES: [(u64, &'static str); 3] = [(UNIT, "2M"), (0x1_0000, "64K"), (0x1000, "4K")];
    /// The apertures, in slot order.
    pub const APERTURES: [&'static str; 3] = ["vid", "sys-coh", "sys-ncoh"];

    fn slot(size: usize, aperture: usize, vol: bool, ro: bool) -> usize {
        ((size * 3 + aperture) * 2 + vol as usize) * 2 + ro as usize
    }

    /// The slot of valid PTE `pte` of `size` bytes (a peer PTE is never a leaf).
    fn slot_of(pte: u64, size: u64) -> usize {
        let size = Self::SIZES.iter().position(|(s, _)| *s == size).unwrap_or(2);
        let aperture = ((pte >> 1) & 3).saturating_sub(1) as usize;
        Self::slot(size, aperture, pte & 0x8 != 0, pte & 0x40 != 0)
    }

    fn add(&mut self, unit: &[u16; Self::SLOTS]) {
        for (t, n) in self.n.iter_mut().zip(unit) {
            *t += *n as u64;
        }
    }

    fn sub(&mut self, unit: &[u16; Self::SLOTS]) {
        for (t, n) in self.n.iter_mut().zip(unit) {
            *t -= *n as u64;
        }
    }

    /// Leaves of page size `size` and `aperture` (slot indices) with those bits.
    pub fn leaves(&self, size: usize, aperture: usize, vol: bool, ro: bool) -> u64 {
        self.n[Self::slot(size, aperture, vol, ro)]
    }

    /// Bytes of the video-memory (`sys` false) or system-memory leaves (both coherencies)
    /// with volatile bit `vol`, every page size and access.
    pub fn bytes(&self, sys: bool, vol: bool) -> u64 {
        let mut total = 0;
        for (size, (bytes, _)) in Self::SIZES.iter().enumerate() {
            for aperture in 0..3 {
                if (aperture > 0) == sys {
                    total += bytes * (self.leaves(size, aperture, vol, false) + self.leaves(size, aperture, vol, true));
                }
            }
        }
        total
    }

    /// Bytes of every leaf.
    pub fn total_bytes(&self) -> u64 {
        self.bytes(false, false) + self.bytes(false, true) + self.bytes(true, false) + self.bytes(true, true)
    }

    /// The four byte totals of [`Self::bytes`]: video cached, video volatile, system
    /// cached, system volatile.
    fn classes(&self) -> [u64; 4] {
        [self.bytes(false, false), self.bytes(false, true), self.bytes(true, false), self.bytes(true, true)]
    }

    /// Whether a class of `Self::classes` appeared, vanished, doubled or halved against `noted`.
    pub fn moved(&self, noted: &Census) -> bool {
        self.classes()
            .iter()
            .zip(noted.classes())
            .any(|(&now, before)| (now == 0) != (before == 0) || (now != 0 && (now >= 2 * before || 2 * now <= before)))
    }

    /// One line: per aperture and page size with a leaf, the leaves as cached read-write,
    /// cached read-only, volatile read-write and volatile read-only; then the byte totals.
    pub fn describe(&self) -> String {
        let mut out = Vec::new();
        for (aperture, name) in Self::APERTURES.iter().enumerate() {
            for (size, (_, label)) in Self::SIZES.iter().enumerate() {
                let n = [(false, false), (false, true), (true, false), (true, true)]
                    .map(|(vol, ro)| self.leaves(size, aperture, vol, ro));
                if n.iter().any(|n| *n != 0) {
                    out.push(format!("{name} {label} c/rw {} c/ro {} v/rw {} v/ro {}", n[0], n[1], n[2], n[3]));
                }
            }
        }
        let [vc, vv, sc, sv] = self.classes();
        format!(
            "leaves [{}]; bytes: vid cached {vc:#x} volatile {vv:#x}, sys cached {sc:#x} volatile {sv:#x}",
            out.join("; ")
        )
    }
}

/// Whether a directory entry of `level` is malformed: bit 0 set above PD0.
fn malformed_pde(level: u8, entry: u64) -> bool {
    level > 0 && entry & 1 == 1
}

/// Whether a leaf is malformed: an invalid kind or a big or huge page off its alignment.
fn malformed_leaf(&(_, t, size, kind): &Leaf) -> bool {
    let (Target::Fb(pa) | Target::Sys(pa)) = t else {
        return true;
    };
    kind == 0x07 || kind > 0x0f || pa & (size - 1) != 0
}

/// The first malformed PTEs of the process in the device log: what the guest had there.
fn note_malformed(pte: u64, va: u64, size: u64) {
    static LEFT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(16);
    use std::sync::atomic::Ordering::Relaxed;
    if LEFT.fetch_update(Relaxed, Relaxed, |n| n.checked_sub(1)).is_ok() {
        crate::guest_log!("page tables: malformed PTE {pte:#x} for va {va:#x}, page size {size:#x}: not mapped");
    }
}

/// A write to the page faults (NV_MMU_VER2_PTE_READ_ONLY 6:6).
pub const PROT_READ_ONLY: u8 = 1;
/// An atomic access to the page faults (NV_MMU_VER2_PTE_ATOMIC_DISABLE 7:7).
pub const PROT_NO_ATOMICS: u8 = 2;

/// The access a PTE takes away.
fn prot_of(pte: u64) -> u8 {
    (pte >> 6 & 3) as u8
}

/// Add the leaf of `pte` to `leaves` and to `census`, or count it in `bad` when it is
/// malformed; a system-memory leaf without the volatile bit is noted in `cached_sys`, one with
/// restricted access in `protected`.
#[allow(clippy::too_many_arguments)]
fn take_leaf(
    pte: u64,
    va: u64,
    size: u64,
    leaves: &mut Vec<Leaf>,
    bad: &mut usize,
    census: &mut [u16; Census::SLOTS],
    cached_sys: &mut Vec<u64>,
    protected: &mut Vec<(u64, u8)>,
) {
    match leaf(pte, va, size) {
        Some(l) if malformed_leaf(&l) => {
            *bad += 1;
            note_malformed(pte, va, size);
        }
        Some(l) => {
            census[Census::slot_of(pte, size)] += 1;
            if matches!(l.1, Target::Sys(_)) && pte & 0x8 == 0 {
                cached_sys.push(va);
            }
            if prot_of(pte) != 0 {
                protected.push((va, prot_of(pte)));
            }
            leaves.push(l)
        }
        None => {}
    }
}

/// The 4096 bytes of a table page copy (little-endian qwords on x86).
fn bytemuck_bytes(a: &mut [u64; 512]) -> &mut [u8; 4096] {
    // SAFETY: [u64; 512] and [u8; 4096] have the same size, u8 has no alignment
    // requirement, and the borrow is carried over.
    unsafe { &mut *(a as *mut [u64; 512] as *mut [u8; 4096]) }
}

/// [`WalkCache::va_words`]: no table there, no copy of it, a table in guest sysmem. No entry
/// the hardware takes has these values.
pub const NO_TABLE: u64 = u64::MAX;
pub const NO_COPY: u64 = u64::MAX - 1;
pub const SYS_TABLE: u64 = u64::MAX - 2;

/// Leaves a unit lost: `[lo, hi)` covers them, the last went at `at` ns (CLOCK_MONOTONIC).
#[derive(Debug, Clone, Copy)]
struct Lost {
    at: u64,
    lo: u64,
    hi: u64,
}

/// The leaves of `old` that begin where `new` maps nothing, as `(first VA, end)`.
fn lost_leaves(old: &[Leaf], new: &[Leaf]) -> Option<(u64, u64)> {
    if old == new {
        return None;
    }
    // A unit has its big pages before its small ones.
    let mut new: Vec<(u64, u64)> = new.iter().map(|l| (l.0, l.0 + l.2)).collect();
    if !new.is_sorted() {
        new.sort_unstable();
    }
    // How many of `new` begin at or before the leaf asked about; it only goes back where the
    // small pages of `old` begin.
    let mut n = 0;
    let mut maps = |va| {
        if n > 0 && new[n - 1].0 > va {
            n = 0;
        }
        while new.get(n).is_some_and(|l| l.0 <= va) {
            n += 1;
        }
        n > 0 && va < new[n - 1].1
    };
    old.iter().filter(|l| !maps(l.0)).map(|l| (l.0, l.0 + l.2)).reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
}

/// What an update did.
#[derive(Debug, Default, Clone)]
pub struct Update {
    /// The whole tree was (re)walked.
    pub full: bool,
    /// Units whose leaves may have changed (ascending).
    pub changed: Vec<u64>,
    /// Table blocks read from the store in this update.
    pub reads: usize,
    /// Dirty table pages the update started from.
    pub dirty_pages: usize,
    /// Table pages (4 KiB page numbers) the cache watches after this update and did not
    /// before it (every page after a full walk): the BAR1 pool checks only these against
    /// its remaps (bar1pool.rs `Bar1Pool::note_new_table_pages`).
    pub added: Vec<u64>,
    /// Those of `added` it had not watched at all before (fb.rs `FakeFb::uncompared`).
    pub new: Vec<u64>,
    /// Whether the cache stopped watching a table page in this update.
    pub dropped: bool,
    /// FB ranges `[start, end)` of the leaves this update removed that no changed unit
    /// maps any more, sorted and merged. The walk no longer shows them, but the host
    /// shadow keeps them until the plan made from this update is applied: the BAR1 pool
    /// waits for that plan only when a page it moves lies in one (bar1-pool.md §14).
    pub removed: Vec<(u64, u64)>,
    /// The table pages (4 KiB page numbers) it stopped watching in this update, sorted: the
    /// victim cache drops their snapshots once no walk reads them (fb.rs `forget_victims`).
    pub left: Vec<u64>,
    /// Nodes whose table lives in guest sysmem, re-read in this update (they cannot be
    /// watched; `WalkCache::sys_uses`).
    pub sys_nodes: usize,
}

/// The cached walk of one guest root.
pub struct WalkCache {
    root: Target,
    dirs: BTreeMap<(u8, u64), Dir>,
    units: BTreeMap<u64, Unit>,
    /// FB table page (4 KiB page number) -> the nodes that read it.
    uses: PageMap<BTreeSet<Use>>,
    dirty: BTreeSet<u64>,
    built: bool,
    /// A table of this tree lives in guest sysmem: it cannot be watched.
    pub sys_tables: bool,
    /// The nodes whose table lives in guest sysmem: every update re-reads them (and follows
    /// what changed below them), as it re-reads a dirty VRAM table page's nodes. Before
    /// 2026-09-29 one such table made every update a full walk that re-read every VRAM table
    /// page too (SotTR under VRAM pressure: 3328 full walks, 6.5 M table reads through the
    /// BAR1 windows, the loading screen for 20 minutes).
    sys_uses: BTreeSet<Use>,
    leaves: usize,
    /// The units' sparse runs, for the cap.
    runs: usize,
    /// Malformed entries in the cached tree (the module docs).
    malformed: usize,
    /// Sparse entries in the cached tree ([`Sparse`]).
    sparse: Sparse,
    /// A fresh stamp whenever the sparse ranges may have changed ([`Self::sparse_generation`]),
    /// and whether the running update met such a change.
    sparse_generation: u64,
    sparse_touched: bool,
    /// The cached leaves by size, aperture and the guest's volatile and read-only bits
    /// ([`Census`]).
    census: Census,
    /// Leaves cached at most (a guest cannot make the device hold unbounded state), sparse
    /// runs counted with them; units past the cap are not cached and `truncated` is set. The
    /// units and directories have caps of their own (`Self::max_units`, `Self::max_dirs`):
    /// tables that name each other in a loop reach 2^28 units without a single leaf.
    pub max_leaves: usize,
    pub truncated: bool,
    reads: usize,
    /// Write-through copies of the watched VRAM table pages: filled by the first read of a
    /// line and patched with every guest write to it (`note_write`), so an update reads the
    /// store (over the bus, about 0.4 us a line) only for what it has not seen.
    /// `CARAXES_SHADOW_REREAD=1` drops a dirty page's copy instead (re-read from VRAM).
    raw: PageMap<TablePage>,
    pub reread: bool,
    /// Pages that entered `uses` and whether one left it, during the running update.
    added: Vec<u64>,
    dropped: bool,
    /// FB `(start, end)` of every leaf dropped during the running update ([`Update::removed`]).
    /// The leaves of the units dropped in the running update.
    gone: Vec<(u64, Vec<Leaf>)>,
    /// Where units lost leaves lately ([`Self::lost_at`]).
    lost: BTreeMap<u64, Lost>,
    removed: Vec<(u64, u64)>,
    /// The pages that left `uses` during the running update ([`Update::left`]).
    left: Vec<u64>,
    /// A fresh stamp ([`fresh_generation`]) at creation and at every update that changed a
    /// unit's leaves: equal generations, equal leaves ([`Self::generation`]).
    generation: u64,
    /// The same for the set of table pages ([`Self::tables_generation`]).
    tables_generation: u64,
    /// The XOR of [`page_mix`] over the table pages: equal sets, equal values (an update
    /// that drops and re-adds a unit's pages leaves it as it was).
    uses_hash: u64,
}

/// A 64-bit mix of a page number (splitmix64's finaliser) for [`WalkCache::uses_hash`].
fn page_mix(p: u64) -> u64 {
    let mut z = p.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The FB range `[start, end)` of a leaf, `None` for a sysmem or peer leaf.
fn fb_range(l: &Leaf) -> Option<(u64, u64)> {
    match l.1 {
        Target::Fb(pa) => Some((pa, pa.saturating_add(l.2))),
        _ => None,
    }
}

/// Sort `[start, end)` ranges and merge the overlapping and adjacent ones.
pub fn merge_ranges(mut v: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    v.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(v.len());
    for (s, e) in v {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

/// The FB ranges of the leaves of `old` that `new` does not map at the same place. Both are in
/// the order of [`WalkCache::build_unit`]: the big pages, then the small ones, by VA.
fn removed_leaves(old: &[Leaf], new: &[Leaf], out: &mut Vec<(u64, u64)>) {
    let key = |l: &Leaf| (std::cmp::Reverse(l.2), l.0);
    let mut n = 0;
    for l in old {
        while new.get(n).is_some_and(|m| key(m) < key(l)) {
            n += 1;
        }
        if new.get(n).is_none_or(|m| key(m) != key(l) || m.1 != l.1) {
            out.extend(fb_range(l));
        }
    }
}

impl WalkCache {
    pub fn new(root: Target, max_leaves: usize) -> Self {
        WalkCache {
            root,
            dirs: BTreeMap::new(),
            units: BTreeMap::new(),
            uses: PageMap::default(),
            dirty: BTreeSet::new(),
            built: false,
            sys_tables: false,
            sys_uses: BTreeSet::new(),
            leaves: 0,
            runs: 0,
            malformed: 0,
            sparse: Sparse::default(),
            sparse_generation: fresh_generation(),
            sparse_touched: false,
            census: Census::default(),
            max_leaves,
            truncated: false,
            reads: 0,
            raw: PageMap::default(),
            reread: false,
            added: Vec::new(),
            gone: Vec::new(),
            lost: BTreeMap::new(),
            removed: Vec::new(),
            left: Vec::new(),
            dropped: false,
            generation: fresh_generation(),
            tables_generation: fresh_generation(),
            uses_hash: 0,
        }
    }

    /// The generation of the cached leaves: it changes whenever a unit's leaves do (an
    /// update's `changed`, a full walk), so what is derived from the leaves (mirror.rs: the
    /// clip of a global buffer's set-B exclusion) is reused while it stands.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The generation of the set of table pages: it changes whenever the set does (a
    /// directory entry that now names another table), even when no leaf changed.
    pub fn tables_generation(&self) -> u64 {
        self.tables_generation
    }

    /// A guest write of `data` at FB address `pa` (inside watched page `page`): patch the
    /// page's copy and mark it dirty.
    pub fn note_write(&mut self, page: u64, pa: u64, data: &[u8]) {
        self.dirty.insert(page);
        if self.reread {
            self.raw.remove(&page);
            return;
        }
        if let Some(r) = self.raw.get_mut(&page) {
            let base = page << 12;
            let bytes: &mut [u8; 4096] = bytemuck_bytes(&mut r.words);
            let lo = pa.max(base);
            let hi = (pa + data.len() as u64).min(base + 4096);
            if lo < hi {
                let src = &data[(lo - pa) as usize..(hi - pa) as usize];
                bytes[(lo - base) as usize..(hi - base) as usize].copy_from_slice(src);
            }
        }
    }

    /// Whether `page` (4 KiB page number) is a table page this cache watches.
    pub fn watches(&self, page: u64) -> bool {
        self.uses.contains_key(&page)
    }

    /// A write of unknown content reached table page `page`: re-read it at the next update.
    pub fn mark_dirty(&mut self, page: u64) {
        self.dirty.insert(page);
        self.raw.remove(&page);
    }

    /// [`Self::mark_dirty`] for every table page in `[first, last]`.
    pub fn mark_range_dirty(&mut self, first: u64, last: u64) {
        let u = &self.uses;
        for p in crate::fb::pages_in(first, last, u.len(), |p| u.contains_key(&p), u.keys().copied()) {
            self.mark_dirty(p);
        }
    }

    /// Whether the next update has work (never built, a dirty page, unwatchable, or a cut tree
    /// with room again).
    pub fn is_dirty(&self) -> bool {
        !self.built || self.sys_tables || !self.dirty.is_empty() || self.wants_rewalk()
    }

    /// Whether a tree that was cut at a cap has room again: nothing watches the tables of the
    /// parts left out, so only a full walk finds them. Half of every cap must be free: a walk
    /// that is cut leaves one of them nearly full, so it does not ask for the next one.
    fn wants_rewalk(&self) -> bool {
        self.truncated
            && self.leaves + self.runs < self.max_leaves / 2
            && self.units.len() < self.max_units() / 2
            && self.dirs.len() < self.max_dirs() / 2
    }

    /// 2 MiB units cached at most: 512 GiB of VA with the shadow's leaf cap.
    fn max_units(&self) -> usize {
        self.max_leaves / 16
    }

    /// Directory tables cached at most (4 KiB each): 8 TiB of VA with the shadow's leaf cap.
    fn max_dirs(&self) -> usize {
        self.max_leaves / 256
    }

    pub fn leaf_count(&self) -> usize {
        self.leaves
    }

    /// Malformed entries met in the cached tree (not followed, not leaves).
    pub fn malformed(&self) -> usize {
        self.malformed
    }

    /// Sparse entries in the cached tree (the census; [`Self::sparse_ranges`] is what the
    /// shadow mirrors).
    pub fn sparse(&self) -> Sparse {
        self.sparse
    }

    /// The generation of the sparse ranges: it changes whenever [`Self::sparse_ranges`]
    /// may answer differently, so the shadow lists them again only then.
    pub fn sparse_generation(&self) -> u64 {
        self.sparse_generation
    }

    /// The VA ranges `[lo, hi)` the card reads as zero without a fault, merged and
    /// ascending: the span of every sparse directory entry (a dual PDE as `sparse_dual`)
    /// and the sparse PTEs of every unit (`unit_sparse_runs`). A leaf never lies in one.
    pub fn sparse_ranges(&self) -> Vec<(u64, u64)> {
        let mut v: Vec<(u64, u64)> = Vec::new();
        for ((level, va), d) in self.dirs.iter().filter(|(_, d)| d.sparse > 0) {
            let span = entry_span(*level);
            if *level > 0 {
                let hit = d.entries.iter().enumerate().filter(|(_, e)| sparse_pde(**e));
                v.extend(hit.map(|(i, _)| (va + i as u64 * span, va + (i as u64 + 1) * span)));
            } else {
                let hit = d.entries.chunks_exact(2).enumerate().filter(|(_, e)| sparse_dual(e[0], e[1]));
                v.extend(hit.map(|(i, _)| (va + i as u64 * span, va + (i as u64 + 1) * span)));
            }
        }
        for u in self.units.values() {
            v.extend_from_slice(&u.sparse_runs);
        }
        merge_ranges(v)
    }

    /// The census of the cached leaves (diagnostic).
    pub fn census(&self) -> Census {
        self.census
    }

    /// Where the system-memory leaves with volatile bit `vol` lie (diagnostic): the units
    /// holding one, and the first and the last such unit's VA.
    pub fn census_sys_span(&self, vol: bool) -> Option<(usize, u64, u64)> {
        let holds = |u: &Unit| {
            (0..3).any(|size| {
                (1..3).any(|ap| (0..2).any(|ro| u.census[Census::slot(size, ap, vol, ro == 1)] != 0))
            })
        };
        let mut units = self.units.iter().filter(|(_, u)| holds(u)).map(|(va, _)| *va);
        let first = units.next()?;
        let (n, last) = units.fold((1, first), |(n, _), va| (n + 1, va));
        Some((n, first, last))
    }

    /// The lowest VA a sparse entry covers, `None` without one.
    pub fn sparse_lowest(&self) -> Option<u64> {
        let dir = self.dirs.iter().filter(|(_, d)| d.sparse > 0).filter_map(|((level, va), d)| {
            let i = if *level > 0 {
                d.entries.iter().position(|e| sparse_pde(*e))?
            } else {
                d.entries
                    .chunks_exact(2)
                    .position(|e| e[0] & 1 == 0 && (sparse_pde(e[0]) || e[1] & 0xE == 0x8))?
            };
            Some(va + i as u64 * entry_span(*level))
        });
        let unit = self.units.values().map(|u| u.sparse_low).filter(|va| *va != u64::MAX);
        dir.chain(unit).min()
    }

    /// The raw cached entries along `va`: `PD3`, `PD2`, `PD1`, the two halves of `PD0`, the
    /// 64 KiB and the 4 KiB PTE; [`NO_TABLE`], [`NO_COPY`] and [`SYS_TABLE`] where there is none.
    pub fn va_words(&self, va: u64) -> [u64; 7] {
        let mut out = [NO_TABLE; 7];
        for level in (0..=3u8).rev() {
            let base = if level == 3 { 0 } else { va & !(table_span(level) - 1) };
            let Some(d) = self.dirs.get(&(level, base)) else {
                return out;
            };
            let i = ((va - base) / entry_span(level)) as usize;
            if level > 0 {
                out[3 - level as usize] = d.entries[i];
            } else {
                (out[3], out[4]) = (d.entries[2 * i], d.entries[2 * i + 1]);
            }
        }
        let word = |t: Option<Target>, i: u64| match t {
            Some(Target::Fb(pa)) => {
                let page = self.raw.get(&(pa >> 12));
                page.and_then(|p| p.get(((pa & 0xFFF) / 8 + i) as usize, 1)).map_or(NO_COPY, |w| w[0])
            }
            Some(_) => SYS_TABLE,
            None => NO_TABLE,
        };
        if out[3] & 1 == 0 {
            out[5] = word(big_table(out[3]), (va >> 16) & 31);
            out[6] = word(next_table(out[4]), (va >> 12) & 511);
        }
        out
    }

    /// [`Self::va_words`] as text (diagnostic): `PD3[i]=..` down to the dual PD0 entry and
    /// the PTEs; a question mark where the cache holds no copy.
    pub fn describe_va(&self, va: u64) -> String {
        let w = self.va_words(va);
        let mut out = Vec::new();
        for level in (0..=3u8).rev() {
            let i = va % table_span(level) / entry_span(level);
            match (level, w[3 - level as usize]) {
                (_, NO_TABLE) => {
                    out.push(format!("PD{level}: no table"));
                    return out.join(" ");
                }
                (0, lo) => out.push(format!("PD0[{i}]={lo:#x}/{:#x}", w[4])),
                (_, e) => out.push(format!("PD{level}[{i}]={e:#x}")),
            }
        }
        let word = |w| match w {
            NO_TABLE => "no table".to_string(),
            NO_COPY => "?".into(),
            SYS_TABLE => "? (sysmem table)".into(),
            w => format!("{w:#x}"),
        };
        if w[3] & 1 == 0 {
            out.push(format!("PTE64K={} PTE4K={}", word(w[5]), word(w[6])));
        }
        out.join(" ")
    }

    pub fn table_pages(&self) -> usize {
        self.uses.len()
    }

    /// Every table page (4 KiB page number) the cache watches.
    pub fn watched_pages(&self) -> impl Iterator<Item = u64> + '_ {
        self.uses.keys().copied()
    }

    /// The cached leaves of the unit at `va` (2 MiB aligned).
    pub fn unit_leaves(&self, va: u64) -> &[Leaf] {
        self.units.get(&va).map_or(&[], |u| &u.leaves)
    }

    /// The VAs of the unit's system-memory leaves whose guest PTE is not volatile
    /// (NV_MMU_VER2_PTE_VOL 3:3 clear), ascending: the pages the guest lets the card's L2
    /// cache hold (shadow.rs `Leaf::cached`).
    pub fn unit_cached_sys(&self, va: u64) -> &[u64] {
        self.units.get(&va).map_or(&[], |u| &u.cached_sys)
    }

    /// The unit's leaves the guest restricts, `(VA, bits)` ascending: [`PROT_READ_ONLY`],
    /// [`PROT_NO_ATOMICS`].
    pub fn unit_protected(&self, va: u64) -> &[(u64, u8)] {
        self.units.get(&va).map_or(&[], |u| &u.protected)
    }

    /// Every unit with at least one leaf.
    pub fn units_with_leaves(&self) -> Vec<u64> {
        self.units
            .iter()
            .filter(|(_, u)| !u.leaves.is_empty())
            .map(|(va, _)| *va)
            .collect()
    }

    fn read(&mut self, r: &dyn TableReader, t: Target, n: usize) -> Option<Vec<u64>> {
        match t {
            Target::Fb(pa) => {
                let page = pa >> 12;
                let off = ((pa & 0xFFF) / 8) as usize;
                if off + n > 512 {
                    self.reads += 1;
                    return r.block(t, n);
                }
                let missing = self.raw.get(&page).map_or(TablePage::span(TablePage::lines(off, n)), |c| c.missing(off, n));
                if let Some((first, words)) = missing {
                    self.reads += 1;
                    let b = r.block(Target::Fb((page << 12) + 8 * first as u64), words)?;
                    self.raw.entry(page).or_insert_with(TablePage::empty).fill(first, &b);
                }
                self.raw.get(&page)?.get(off, n).map(<[u64]>::to_vec)
            }
            Target::Sys(_) => {
                self.reads += 1;
                self.sys_tables = true;
                r.block(t, n)
            }
            _ => None,
        }
    }

    fn add_use(&mut self, t: Target, u: Use) {
        if let Target::Sys(_) = t {
            self.sys_uses.insert(u);
        }
        if let Target::Fb(pa) = t {
            let s = self.uses.entry(pa >> 12).or_default();
            if s.is_empty() {
                self.uses_hash ^= page_mix(pa >> 12);
                self.added.push(pa >> 12);
            }
            s.insert(u);
        }
    }

    fn drop_use(&mut self, page: u64, u: Use) {
        if let Some(s) = self.uses.get_mut(&page) {
            s.remove(&u);
            if s.is_empty() {
                self.uses.remove(&page);
                self.uses_hash ^= page_mix(page);
                self.dropped = true;
                self.left.push(page);
            }
        }
    }

    /// Bring the cache up to date: a full walk when it was never built, when a table is in
    /// sysmem or when `full` is asked for (the always-resync reference), otherwise only the
    /// dirty table pages. Returns the units whose leaves may have changed.
    pub fn update(&mut self, r: &dyn TableReader, full: bool) -> Update {
        let tables_before = self.uses_hash;
        self.reads = 0;
        self.added.clear();
        self.dropped = false;
        self.removed.clear();
        self.left.clear();
        let dirty_pages = self.dirty.len();
        // Put in order at the end; the walk names most of them in order.
        let mut changed = Vec::new();
        let full = full || !self.built || self.wants_rewalk();
        let sys_nodes = if full { 0 } else { self.sys_uses.len() };
        self.sparse_touched = false;
        if full {
            // The walk below meets every sparse entry that is there now.
            self.sparse_touched = self.sparse.total() > 0;
            changed.extend(self.units.keys().copied());
            let old: Vec<(u64, u64)> = self
                .units
                .values()
                .flat_map(|u| u.leaves.iter().filter_map(fb_range))
                .collect();
            self.removed.extend(old);
            self.dirs.clear();
            self.gone.extend(std::mem::take(&mut self.units).into_iter().map(|(va, u)| (va, u.leaves)));
            self.dropped |= !self.uses.is_empty();
            self.left.extend(self.uses.keys().copied());
            self.uses.clear();
            self.uses_hash = 0;
            self.dirty.clear();
            self.raw.clear();
            self.leaves = 0;
            self.runs = 0;
            self.malformed = 0;
            self.sparse = Sparse::default();
            self.census = Census::default();
            self.truncated = false;
            self.sys_tables = false;
            self.sys_uses.clear();
            let root = self.root;
            self.walk_dir(r, 3, 0, root, &mut changed);
            self.built = true;
        } else {
            let pages = std::mem::take(&mut self.dirty);
            let mut work: BTreeSet<Use> = BTreeSet::new();
            for p in &pages {
                if let Some(s) = self.uses.get(p) {
                    work.extend(s.iter().copied());
                }
            }
            // The nodes whose table lives in sysmem: unwatchable, so always re-read.
            work.extend(self.sys_uses.iter().copied());
            // Directories top-down (level 3 first), then the page tables of units.
            let mut dirs: Vec<(u8, u64)> = work
                .iter()
                .filter_map(|u| match u {
                    Use::Dir(l, va) => Some((*l, *va)),
                    Use::Unit(_) => None,
                })
                .collect();
            dirs.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            let mut rebuilt = Vec::new();
            for (level, va) in dirs {
                self.refresh_dir(r, level, va, &mut changed, &mut rebuilt);
            }
            rebuilt.sort_unstable();
            for u in work {
                if let Use::Unit(va) = u {
                    if rebuilt.binary_search(&va).is_ok() {
                        continue;
                    }
                    if let Some(unit) = self.units.get(&va) {
                        let (lo, hi) = (unit.lo, unit.hi);
                        self.rebuild_unit(r, va, lo, hi, &mut changed);
                    }
                }
            }
        }
        changed.sort_unstable();
        changed.dedup();
        self.note_lost();
        self.sys_tables = !self.sys_uses.is_empty();
        if full || !changed.is_empty() {
            self.generation = fresh_generation();
        }
        if self.uses_hash != tables_before {
            self.tables_generation = fresh_generation();
        }
        if self.sparse_touched {
            self.sparse_generation = fresh_generation();
        }
        let uses = &self.uses;
        let mut added = std::mem::take(&mut self.added);
        added.sort_unstable();
        added.dedup();
        added.retain(|p| uses.contains_key(p));
        // A page dropped and added again in this update was watched before.
        let mut new = Vec::new();
        if !added.is_empty() {
            let was: PageSet = self.left.iter().copied().collect();
            new.extend(added.iter().copied().filter(|p| !was.contains(p)));
        }
        // A dropped leaf that a changed unit maps again (a re-walked directory) is still in the
        // walk: only the rest is gone from it.
        let mut removed = std::mem::take(&mut self.removed);
        if !removed.is_empty() {
            removed.sort_unstable();
            removed.dedup();
            let mut kept = vec![false; removed.len()];
            for r in changed.iter().flat_map(|va| self.unit_leaves(*va)).filter_map(fb_range) {
                if let Ok(i) = removed.binary_search(&r) {
                    kept[i] = true;
                }
            }
            let mut kept = kept.into_iter();
            removed.retain(|_| kept.next() == Some(false));
        }
        let mut left = std::mem::take(&mut self.left);
        left.retain(|p| !uses.contains_key(p));
        left.sort_unstable();
        left.dedup();
        for p in &left {
            self.raw.remove(p);
        }
        debug_assert!(self.raw.keys().all(|p| uses.contains_key(p)));
        Update {
            full,
            changed,
            reads: self.reads,
            dirty_pages,
            added,
            new,
            dropped: self.dropped,
            removed: merge_ranges(removed),
            left,
            sys_nodes,
        }
    }

    /// Walk the directory table of `level` at `at` covering VAs from `va`, and below it.
    fn walk_dir(
        &mut self,
        r: &dyn TableReader,
        level: u8,
        va: u64,
        at: Target,
        changed: &mut Vec<u64>,
    ) {
        if self.dirs.len() >= self.max_dirs() {
            self.truncated = true;
            return;
        }
        let Some(entries) = self.read(r, at, entries_of(level)) else {
            return;
        };
        self.add_use(at, Use::Dir(level, va));
        let bad = entries.iter().filter(|e| malformed_pde(level, **e)).count();
        self.malformed += bad;
        let sparse = sparse_entries(level, &entries);
        self.sparse.dirs += sparse;
        self.sparse_touched |= sparse > 0;
        self.dirs.insert(
            (level, va),
            Dir {
                at,
                entries: entries.clone(),
                bad,
                sparse,
            },
        );
        self.walk_children(r, level, va, &entries, None, changed);
    }

    /// The children of directory `(level, va)`, all of them or only entry `only`.
    fn walk_children(
        &mut self,
        r: &dyn TableReader,
        level: u8,
        va: u64,
        entries: &[u64],
        only: Option<usize>,
        changed: &mut Vec<u64>,
    ) {
        if level == 0 {
            for i in 0..256usize {
                if only.is_some_and(|o| o != i) {
                    continue;
                }
                let uva = va + i as u64 * UNIT;
                let (lo, hi) = (entries[2 * i], entries[2 * i + 1]);
                if self.build_unit(r, uva, lo, hi) {
                    changed.push(uva);
                }
            }
            return;
        }
        for (i, e) in entries.iter().enumerate() {
            if only.is_some_and(|o| o != i) || malformed_pde(level, *e) {
                continue;
            }
            if let Some(t) = next_table(*e) {
                let cva = va + i as u64 * entry_span(level);
                self.walk_dir(r, level - 1, cva, t, changed);
            }
        }
    }

    /// Build the unit at `va` from its PD0 dual entry. Answers whether it has leaves.
    fn build_unit(&mut self, r: &dyn TableReader, va: u64, lo: u64, hi: u64) -> bool {
        if self.units.len() >= self.max_units() {
            self.truncated |= lo & 1 == 1 || big_table(lo).is_some() || next_table(hi).is_some();
            return false;
        }
        let mut leaves = Vec::new();
        let mut pages = Vec::new();
        let mut bad = 0;
        let mut sparse = [0u32; 3];
        let mut sparse_low = u64::MAX;
        let mut sparse_runs = Vec::new();
        let mut census = [0u16; Census::SLOTS];
        let mut cached_sys = Vec::new();
        let mut protected = Vec::new();
        if lo & 1 == 1 {
            // A 2 MiB page: the low qword is a PTE.
            take_leaf(lo, va, UNIT, &mut leaves, &mut bad, &mut census, &mut cached_sys, &mut protected);
        } else {
            let bt = big_table(lo);
            let st = next_table(hi);
            if bt.is_none() && st.is_none() {
                return false;
            }
            let mut small = None;
            let big = bt.and_then(|t| {
                match t {
                    Target::Fb(pa) => pages.push(pa >> 12),
                    Target::Sys(_) => {
                        self.sys_uses.insert(Use::Unit(va));
                    }
                    _ => {}
                }
                self.read(r, t, 32)
            });
            if let Some(b) = &big {
                for (i, pte) in b.iter().enumerate() {
                    take_leaf(*pte, va | ((i as u64) << 16), 0x1_0000, &mut leaves, &mut bad, &mut census, &mut cached_sys, &mut protected);
                    if sparse_pte(*pte) {
                        sparse[1] += 1;
                        sparse_low = sparse_low.min(va | ((i as u64) << 16));
                    }
                }
            }
            if let Some(t) = st {
                match t {
                    Target::Fb(pa) => pages.push(pa >> 12),
                    Target::Sys(_) => {
                        self.sys_uses.insert(Use::Unit(va));
                    }
                    _ => {}
                }
                small = self.read(r, t, 512);
                if let Some(s) = &small {
                    leaves.reserve_exact(s.iter().filter(|pte| *pte & 1 == 1).count());
                    for (i, pte) in s.iter().enumerate() {
                        if *pte == 0 {
                            continue;
                        }
                        // A 4 KiB slot under a valid 64 KiB big PTE is hidden.
                        if big.as_ref().is_some_and(|b| b[i >> 4] & 1 == 1) {
                            continue;
                        }
                        take_leaf(*pte, va | ((i as u64) << 12), 0x1000, &mut leaves, &mut bad, &mut census, &mut cached_sys, &mut protected);
                        if sparse_pte(*pte) {
                            sparse[2] += 1;
                            sparse_low = sparse_low.min(va | ((i as u64) << 12));
                        }
                    }
                }
            }
            // What makes a range sparse was counted above.
            if sparse != [0; 3] {
                sparse_runs = unit_sparse_runs(va, big.as_deref(), small.as_deref());
            }
            debug_assert_eq!(sparse_runs, unit_sparse_runs(va, big.as_deref(), small.as_deref()));
        }
        if self.leaves + self.runs + leaves.len() + sparse_runs.len() > self.max_leaves {
            self.truncated = true;
            leaves.clear();
            census = [0; Census::SLOTS];
            cached_sys.clear();
            protected.clear();
            sparse_runs.clear();
        }
        cached_sys.sort_unstable();
        protected.sort_unstable();
        pages.sort_unstable();
        pages.dedup();
        for p in &pages {
            let s = self.uses.entry(*p).or_default();
            if s.is_empty() {
                self.uses_hash ^= page_mix(*p);
                self.added.push(*p);
            }
            s.insert(Use::Unit(va));
        }
        let mapped = !leaves.is_empty();
        self.leaves += leaves.len();
        self.runs += sparse_runs.len();
        self.malformed += bad;
        for (total, n) in self.sparse.ptes.iter_mut().zip(sparse) {
            *total += n as usize;
        }
        self.sparse_touched |= !sparse_runs.is_empty();
        self.census.add(&census);
        let replaced = self.units.insert(
            va,
            Unit {
                lo,
                hi,
                pages,
                spans: leaf_spans(&leaves),
                leaves,
                bad,
                sparse,
                sparse_low,
                sparse_runs,
                census,
                cached_sys,
                protected,
            },
        );
        // Every caller drops the unit first; a replaced one still counts as removed.
        if let Some(u) = replaced {
            self.sparse_touched |= !u.sparse_runs.is_empty();
            self.removed.extend(u.leaves.iter().filter_map(fb_range));
            for (total, n) in self.sparse.ptes.iter_mut().zip(u.sparse) {
                *total -= n as usize;
            }
            self.census.sub(&u.census);
        }
        mapped
    }

    /// Take the unit at `va` out of the tree and of every count.
    fn take_unit(&mut self, va: u64) -> Option<Unit> {
        self.sys_uses.remove(&Use::Unit(va));
        let u = self.units.remove(&va)?;
        for p in &u.pages {
            self.drop_use(*p, Use::Unit(va));
        }
        self.leaves -= u.leaves.len();
        self.runs -= u.sparse_runs.len();
        self.malformed -= u.bad;
        for (total, n) in self.sparse.ptes.iter_mut().zip(u.sparse) {
            *total -= n as usize;
        }
        self.sparse_touched |= !u.sparse_runs.is_empty();
        self.census.sub(&u.census);
        Some(u)
    }

    fn drop_unit(&mut self, va: u64, changed: &mut Vec<u64>) {
        if let Some(u) = self.take_unit(va).filter(|u| !u.leaves.is_empty()) {
            self.removed.extend(u.leaves.iter().filter_map(fb_range));
            changed.push(va);
            self.gone.push((va, u.leaves));
        }
    }

    /// Note which of the units dropped in this update came back without a leaf they had.
    fn note_lost(&mut self) {
        if self.gone.is_empty() {
            return;
        }
        let now = crate::uvmhost::now_ns();
        for (va, old) in std::mem::take(&mut self.gone) {
            let Some((mut lo, mut hi)) = lost_leaves(&old, self.unit_leaves(va)) else { continue };
            if let Some(l) = self.lost.get(&va).filter(|l| now - l.at < LOST_FOR) {
                (lo, hi) = (lo.min(l.lo), hi.max(l.hi));
            }
            self.lost.insert(va, Lost { at: now, lo, hi });
        }
        if self.lost.len() > 4096 {
            self.lost.retain(|_, l| now - l.at < LOST_FOR);
        }
    }

    /// When the walk last lost a leaf at `va` or around it in its unit, in ns of
    /// CLOCK_MONOTONIC: an access older than that says nothing about the page now.
    pub fn lost_at(&self, va: u64) -> Option<u64> {
        self.lost.get(&(va & !(UNIT - 1))).filter(|l| (l.lo..l.hi).contains(&va)).map(|l| l.at)
    }

    fn rebuild_unit(
        &mut self,
        r: &dyn TableReader,
        va: u64,
        lo: u64,
        hi: u64,
        changed: &mut Vec<u64>,
    ) {
        let touched = self.sparse_touched;
        let old = self.take_unit(va);
        self.build_unit(r, va, lo, hi);
        let new = self.units.get(&va);
        // The same sparse runs as before: nothing for the shadow to list again.
        if old.as_ref().map_or(&[][..], |u| &u.sparse_runs) == new.map_or(&[][..], |u| &u.sparse_runs) {
            self.sparse_touched = touched;
        }
        let Some(old) = old else {
            if new.is_some_and(|u| !u.leaves.is_empty()) {
                changed.push(va);
            }
            return;
        };
        let leaves = new.map_or(&[][..], |u| &u.leaves);
        if leaves != old.leaves.as_slice() {
            removed_leaves(&old.leaves, leaves, &mut self.removed);
            self.gone.push((va, old.leaves));
            changed.push(va);
        } else if new.map_or(&[][..], |u| &u.cached_sys) != old.cached_sys.as_slice()
            || new.map_or(&[][..], |u| &u.protected) != old.protected.as_slice()
        {
            changed.push(va);
        }
    }

    /// Drop the directory `(level, va)` and everything under it.
    fn drop_subtree(&mut self, level: u8, va: u64, changed: &mut Vec<u64>) {
        let end = va.saturating_add(table_span(level));
        for l in (0..=level).rev() {
            let keys: Vec<(u8, u64)> = self
                .dirs
                .range((l, va)..(l, end))
                .map(|(k, _)| *k)
                .collect();
            for k in keys {
                if let Some(d) = self.dirs.remove(&k) {
                    self.malformed -= d.bad;
                    self.sparse.dirs -= d.sparse;
                    self.sparse_touched |= d.sparse > 0;
                    match d.at {
                        Target::Fb(pa) => self.drop_use(pa >> 12, Use::Dir(k.0, k.1)),
                        Target::Sys(_) => {
                            self.sys_uses.remove(&Use::Dir(k.0, k.1));
                        }
                        _ => {}
                    }
                }
            }
        }
        let units: Vec<u64> = self.units.range(va..end).map(|(k, _)| *k).collect();
        for u in units {
            self.drop_unit(u, changed);
        }
    }

    /// Re-read directory `(level, va)` and follow every entry that changed.
    fn refresh_dir(
        &mut self,
        r: &dyn TableReader,
        level: u8,
        va: u64,
        changed: &mut Vec<u64>,
        rebuilt: &mut Vec<u64>,
    ) {
        let Some(d) = self.dirs.get(&(level, va)) else {
            return; // dropped with a parent that changed
        };
        let at = d.at;
        let Some(new) = self.read(r, at, entries_of(level)) else {
            return;
        };
        let Some(d) = self.dirs.get_mut(&(level, va)).filter(|d| d.entries != new) else {
            return;
        };
        let bad = new.iter().filter(|e| malformed_pde(level, **e)).count();
        let sparse = sparse_entries(level, &new);
        self.malformed = self.malformed - d.bad + bad;
        self.sparse.dirs = self.sparse.dirs - d.sparse + sparse;
        self.sparse_touched |= d.sparse > 0 || sparse > 0;
        d.bad = bad;
        d.sparse = sparse;
        let old = std::mem::replace(&mut d.entries, new.clone());
        if level == 0 {
            for i in 0..256usize {
                if new[2 * i] == old[2 * i] && new[2 * i + 1] == old[2 * i + 1] {
                    continue;
                }
                let uva = va + i as u64 * UNIT;
                self.rebuild_unit(r, uva, new[2 * i], new[2 * i + 1], changed);
                rebuilt.push(uva);
            }
            return;
        }
        for i in 0..new.len() {
            if new[i] == old[i] {
                continue;
            }
            let cva = va + i as u64 * entry_span(level);
            self.drop_subtree(level - 1, cva, changed);
            self.walk_children(r, level, va, &new, Some(i), changed);
        }
    }

    /// What an engine running in this tree could read (the BAR2 memfd's doorbell rule,
    /// docs/caraxes/bar2-memfd.md §3): every leaf's memory outside the VA ranges `exclude`
    /// (sorted or not), as `(start, bytes)`, and every table page (4 KiB page number) the
    /// MMU reads by physical address (NV_RAMIN_PAGE_DIR_BASE and the directory entries,
    /// gm107/dev_ram.h:58-66). `None` when the cache cannot say: never built, or truncated
    /// at `max_leaves`. A table in sysmem is no reason: it is re-read at every update like a
    /// dirty VRAM page (`sys_uses`), so the leaves are as current as the last update, which
    /// is what the rule takes for any table (bar2-memfd.md §3 rule 2). Sysmem tables are not
    /// among the table pages (they are not behind BAR2).
    pub fn observable(&self, exclude: &[(u64, u64)]) -> Option<Observable> {
        if !self.built || self.truncated {
            return None;
        }
        let ex = merged_exclusions(exclude);
        let mut pieces = Vec::new();
        for l in self.units.values().flat_map(|u| u.leaves.iter()) {
            leaf_pieces(&ex, l, |t, n| pieces.push((t, n)));
        }
        let mut tables: Vec<u64> = self.uses.keys().copied().collect();
        tables.sort_unstable();
        Some((pieces, tables))
    }

    /// The keys among `keys` (ascending page keys, [`SYS_KEY`] for guest RAM) that this
    /// walk's leaves less the VA ranges `exclude` touch, ascending: [`keys_in`] of
    /// [`Self::observable`]'s pieces, without listing every leaf. A unit whose leaves'
    /// spans hold none of the keys is skipped (SotTR run F: a doorbell's set, made again
    /// after every walk change, listed every leaf of the VAS, about 1 ms). `None` as for
    /// `observable`.
    pub fn observed_keys(&self, exclude: &[(u64, u64)], keys: &[u64]) -> Option<Vec<u64>> {
        if !self.built || self.truncated {
            return None;
        }
        let mut out = Vec::new();
        if keys.is_empty() {
            return Some(out);
        }
        let ex = merged_exclusions(exclude);
        // FB keys, then guest-RAM keys: most units lie outside the range of their kind's
        // keys (two compares, no search).
        let split = keys.partition_point(|k| *k < SYS_KEY);
        let any = |ks: &[u64], (lo, hi): (u64, u64)| match (ks.first(), ks.last()) {
            (Some(&kmin), Some(&kmax)) => {
                lo < hi && lo <= kmax && hi > kmin && !keys_between(ks, lo, hi).is_empty()
            }
            _ => false,
        };
        for u in self.units.values() {
            if !any(&keys[..split], u.spans[0]) && !any(&keys[split..], u.spans[1]) {
                continue;
            }
            for l in &u.leaves {
                leaf_pieces(&ex, l, |t, n| {
                    let (lo, hi) = key_range(t, n);
                    out.extend_from_slice(keys_between(keys, lo, hi));
                });
            }
        }
        out.sort_unstable();
        out.dedup();
        Some(out)
    }

    /// Every cached leaf, ascending by unit, without a copy.
    pub fn leaves(&self) -> impl Iterator<Item = &Leaf> + '_ {
        self.units.values().flat_map(|u| u.leaves.iter())
    }

    /// Every cached leaf, ascending by unit (tests and the full-walk comparison).
    pub fn all_leaves(&self) -> Vec<Leaf> {
        self.units.values().flat_map(|u| u.leaves.iter().copied()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A sparse qword store standing in for VRAM.
    struct Mem(RefCell<BTreeMap<u64, u64>>);

    impl Mem {
        fn new() -> Self {
            Mem(RefCell::new(BTreeMap::new()))
        }
        fn w(&self, pa: u64, v: u64) {
            self.0.borrow_mut().insert(pa, v);
        }
    }

    /// Guest sysmem in [`Mem`]: its addresses carry this bit.
    const SYS: u64 = 1 << 62;

    impl TableReader for Mem {
        fn block(&self, t: Target, n: usize) -> Option<Vec<u64>> {
            let pa = match t {
                Target::Fb(pa) => pa,
                Target::Sys(pa) => pa | SYS,
                _ => return None,
            };
            let m = self.0.borrow();
            Some((0..n as u64).map(|i| *m.get(&(pa + 8 * i)).unwrap_or(&0)).collect())
        }
    }

    /// A directory entry naming a table in guest sysmem (aperture 2).
    fn sys(addr: u64) -> u64 {
        ((addr >> 12) << 8) | 0b100
    }

    fn vid(addr: u64) -> u64 {
        ((addr >> 12) << 8) | 0b010
    }
    fn pte(pa: u64) -> u64 {
        ((pa >> 12) << 8) | (0x06 << 56) | 1
    }

    /// root 0x10000 -> PD2 0x11000 -> PD1 0x12000 -> PD0 0x13000; unit 0 has a small PT
    /// at 0x14000 and a big PT at 0x15000.
    fn tree() -> Mem {
        let m = Mem::new();
        m.w(0x10000, vid(0x11000));
        m.w(0x11000, vid(0x12000));
        m.w(0x12000, vid(0x13000));
        m.w(0x13000, ((0x15000u64 >> 8) << 4) | 0b010);
        m.w(0x13008, vid(0x14000));
        m.w(0x14000 + 8 * 3, pte(0x20000));
        m.w(0x15000 + 8, pte(0x40000));
        m
    }

    /// What an engine in the tree could read (the BAR2 memfd's doorbell rule): the leaves
    /// outside the excluded VA ranges, cut where the ranges cut them, and every table page;
    /// the table generation moves with the set of table pages, not with a leaf.
    #[test]
    fn observable_memory_is_the_leaves_outside_the_exclusions_and_the_tables() {
        let m = tree();
        let mut c = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        assert!(c.observable(&[]).is_none(), "never built");
        c.update(&m, false);
        let sorted = |mut p: Vec<(Target, u64)>| {
            p.sort_by_key(|(t, _)| match t {
                Target::Fb(a) | Target::Sys(a) => *a,
                _ => 0,
            });
            p
        };
        // VA 0x3000 -> 0x20000 (a 4 KiB PTE), VA 0x10000 -> 0x40000 (a 64 KiB PTE).
        let (pieces, tables) = c.observable(&[]).unwrap();
        assert_eq!(sorted(pieces), vec![(Target::Fb(0x20000), 0x1000), (Target::Fb(0x40000), 0x1_0000)]);
        assert_eq!(tables, vec![0x10, 0x11, 0x12, 0x13, 0x14, 0x15]);
        // Two overlapping ranges, unsorted: [0x12000, 0x16000) is cut out of the big page.
        let (pieces, _) = c.observable(&[(0x13000, 0x16000), (0x12000, 0x14000)]).unwrap();
        assert_eq!(
            sorted(pieces),
            vec![
                (Target::Fb(0x20000), 0x1000),
                (Target::Fb(0x40000), 0x2000),
                (Target::Fb(0x46000), 0xA000)
            ]
        );
        let (pieces, tables) = c.observable(&[(0, u64::MAX)]).unwrap();
        assert!(pieces.is_empty() && tables.len() == 6, "the tables stay");
        // A new PTE in a watched table: new leaves, the same tables.
        let (g, tg) = (c.generation(), c.tables_generation());
        m.w(0x14000 + 8 * 5, pte(0x21000));
        c.mark_dirty(0x14);
        c.update(&m, false);
        assert_ne!(c.generation(), g);
        assert_eq!(c.tables_generation(), tg);
        // A small page table for unit 1: a new table page.
        m.w(0x13000 + 16 + 8, vid(0x16000));
        m.w(0x16000, pte(0x30000));
        c.mark_dirty(0x13);
        c.update(&m, false);
        assert_ne!(c.tables_generation(), tg);
        assert!(c.observable(&[]).unwrap().1.contains(&0x16));
    }

    /// `observed_keys` finds exactly the keys the pieces of `observable` touch, for any key
    /// set and exclusions, while skipping the units whose spans hold none of the keys.
    #[test]
    fn observed_keys_are_the_keys_of_the_observable_pieces() {
        let m = tree();
        // Unit 1: a small page table with an FB leaf and a guest-RAM leaf.
        let spte = |pa: u64| ((pa >> 12) << 8) | (0x06 << 56) | 0b101;
        m.w(0x13000 + 16 + 8, vid(0x16000));
        m.w(0x16000, pte(0x30000));
        m.w(0x16000 + 8, spte(0x9000));
        let mut c = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        assert!(c.observed_keys(&[], &[0x20]).is_none(), "never built");
        c.update(&m, false);
        let all: Vec<u64> = (0x10..0x60).chain((0x8..0xB).map(|k| k | SYS_KEY)).collect();
        let sets: Vec<Vec<u64>> = vec![
            all.clone(),
            vec![0x30],
            vec![0x45],
            vec![0x4F, 0x50],
            vec![0x9 | SYS_KEY],
            vec![0x1F, 0x21, 0x3F],
            vec![],
        ];
        let excls: Vec<Vec<(u64, u64)>> = vec![
            vec![],
            vec![(0x13000, 0x16000), (0x12000, 0x14000)],
            vec![(UNIT, UNIT + 0x1000)],
            vec![(0, u64::MAX)],
        ];
        for ex in &excls {
            let (pieces, _) = c.observable(ex).unwrap();
            for keys in &sets {
                assert_eq!(
                    c.observed_keys(ex, keys).unwrap(),
                    keys_in(&pieces, keys),
                    "exclusions {ex:x?}, keys {keys:x?}"
                );
            }
        }
        assert_eq!(c.observed_keys(&[], &all).unwrap(), {
            let mut v: Vec<u64> = (0x40..0x50).collect();
            v.extend([0x20, 0x30, 0x9 | SYS_KEY]);
            v.sort_unstable();
            v
        });
        assert_eq!(c.observed_keys(&[], &[0x50]).unwrap(), Vec::<u64>::new());
    }

    /// A unit that lost a leaf says so for the VAs from the first lost one to the last; one that
    /// only gained or moved pages does not.
    #[test]
    fn a_walk_remembers_where_it_lost_leaves() {
        let m = tree();
        let mut c = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        c.update(&m, false);
        m.w(0x14000 + 8 * 5, pte(0x21000));
        m.w(0x14000 + 8 * 3, pte(0x23000));
        c.mark_dirty(0x14);
        c.update(&m, false);
        assert_eq!((c.lost_at(0x3000), c.lost_at(0x5000)), (None, None), "gained and moved");
        let before = crate::uvmhost::now_ns();
        m.w(0x14000 + 8 * 5, 0);
        c.mark_dirty(0x14);
        c.update(&m, false);
        assert!(c.lost_at(0x5abc).is_some_and(|t| t >= before));
        assert_eq!((c.lost_at(0x3000), c.lost_at(0x6000), c.lost_at(0x20_5000)), (None, None, None));
        // The directory above it: every leaf of the unit goes.
        m.w(0x12000, 0);
        c.mark_dirty(0x12);
        c.update(&m, false);
        assert!(c.lost_at(0x3000).is_some() && c.lost_at(0x10000).is_some());
        // A full walk that finds them all again loses nothing.
        let t = c.lost_at(0x3000);
        m.w(0x12000, vid(0x13000));
        c.update(&m, true);
        c.update(&m, true);
        assert_eq!(c.lost_at(0x3000), t);
    }

    /// The leaves an update took out of the walk, as FB ranges: what the host shadow still
    /// maps until the plan made from the update is applied (bar1-pool.md §14). A leaf that
    /// only moved within a rebuilt unit, or stayed, is not among them.
    #[test]
    fn an_update_names_the_fb_ranges_it_took_out_of_the_walk() {
        let m = tree();
        let mut c = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        assert!(c.update(&m, false).removed.is_empty(), "the first walk removes nothing");
        // A new PTE beside the old ones: nothing removed although the unit is rebuilt.
        m.w(0x14000 + 8 * 5, pte(0x21000));
        c.mark_dirty(0x14);
        assert!(c.update(&m, false).removed.is_empty());
        // The 4 KiB PTE to 0x20000 cleared, and the one to 0x21000 retargeted to 0x22000.
        m.w(0x14000 + 8 * 3, 0);
        m.w(0x14000 + 8 * 5, pte(0x22000));
        c.mark_dirty(0x14);
        let u = c.update(&m, false);
        assert_eq!(u.removed, vec![(0x20000, 0x22000)], "adjacent ranges merge");
        // The same page mapped at another VA of the unit: still in the walk.
        m.w(0x14000 + 8 * 5, 0);
        m.w(0x14000 + 8 * 7, pte(0x22000));
        c.mark_dirty(0x14);
        assert!(c.update(&m, false).removed.is_empty());
        // The PD1 entry cleared: everything below it, the 64 KiB page too.
        m.w(0x12000, 0);
        c.mark_dirty(0x12);
        let u = c.update(&m, false);
        assert_eq!(u.removed, vec![(0x22000, 0x23000), (0x40000, 0x50000)]);
        // A full walk of an unchanged tree removes nothing.
        m.w(0x12000, vid(0x13000));
        c.mark_dirty(0x12);
        c.update(&m, false);
        assert!(c.update(&m, true).removed.is_empty());
        assert_eq!(merge_ranges(vec![(5, 7), (1, 3), (3, 4), (6, 9)]), vec![(1, 4), (5, 9)]);
    }

    #[test]
    fn a_table_page_is_read_a_line_at_a_time_and_once() {
        let mut p = TablePage::empty();
        assert_eq!(TablePage::lines(0, 512), u64::MAX);
        assert_eq!(TablePage::lines(32, 32), 0xF0);
        assert_eq!(TablePage::lines(7, 2), 0b11);
        assert_eq!((p.missing(32, 32), p.get(32, 1)), (Some((32, 32)), None));
        p.fill(32, &[7; 32]);
        assert_eq!((p.missing(32, 32), p.get(63, 1)), (None, Some(&[7u64][..])));
        assert_eq!(p.missing(33, 2), None);
        assert_eq!(p.missing(24, 48), Some((24, 48)), "the lines around it");
        // What a write patched since is newer than what the bus brings.
        p.words[40] = 9;
        p.fill(24, &[1; 48]);
        assert_eq!((p.get(40, 1), p.get(24, 1), p.get(71, 1)), (Some(&[9u64][..]), Some(&[1u64][..]), Some(&[1u64][..])));
        assert_eq!((p.missing(0, 512), p.have), (Some((0, 512)), 0x1F8));
    }

    /// A table in guest sysmem cannot be watched: every update re-reads it and follows
    /// what changed below it, and nothing else. Before, it made every update a full walk
    /// that re-read every VRAM table page too.
    #[test]
    fn a_sysmem_table_is_re_read_at_every_update_without_a_full_walk() {
        let m = tree();
        // Unit 1: its small page table in sysmem at 0x7000.
        m.w(0x13000 + 16 + 8, sys(0x7000));
        m.w(SYS | (0x7000 + 8 * 2), pte(0x30000));
        let mut c = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        let u = c.update(&m, false);
        assert!(u.full);
        assert!(c.sys_tables && c.is_dirty(), "sysmem is never clean");
        assert_eq!(c.unit_leaves(UNIT), &[(UNIT + 0x2000, Target::Fb(0x30000), 0x1000, 6)]);
        // What an engine could read is known all the same: the leaf behind the sysmem table,
        // and the VRAM table pages (not the sysmem one).
        let (pieces, tables) = c.observable(&[]).expect("known with a sysmem table");
        assert!(pieces.contains(&(Target::Fb(0x30000), 0x1000)), "{pieces:x?}");
        assert!(!tables.contains(&0x7), "{tables:x?}");
        // Nothing written: only the sysmem table is read again, nothing changed.
        let u = c.update(&m, false);
        assert!(!u.full);
        assert_eq!((u.reads, u.sys_nodes), (1, 1));
        assert!(u.changed.is_empty());
        // A new PTE in the sysmem table: its unit changed, still one read.
        m.w(SYS | (0x7000 + 8 * 4), pte(0x31000));
        let u = c.update(&m, false);
        assert_eq!((u.full, u.reads), (false, 1));
        assert_eq!(u.changed, vec![UNIT]);
        let mut full = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        full.update(&m, true);
        assert_eq!(c.all_leaves(), full.all_leaves());
        // A PD0 in sysmem under a watched PD1: its entry changes are followed as well.
        m.w(0x12000 + 8, sys(0x8000));
        m.w(SYS | (0x8000 + 8), vid(0x14000));
        c.mark_dirty(0x12);
        let u = c.update(&m, false);
        assert!(!u.full);
        assert!(u.changed.contains(&(0x2000_0000)), "{:x?}", u.changed);
        m.w(SYS | (0x8000 + 16 + 8), vid(0x14000));
        let u = c.update(&m, false);
        assert_eq!(u.sys_nodes, 2, "the sysmem PD0 and unit 1's sysmem table");
        assert_eq!(u.changed, vec![0x2000_0000 + UNIT]);
        let mut full = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        full.update(&m, true);
        assert_eq!(c.all_leaves(), full.all_leaves());
        // Both sysmem tables gone: the cache is clean again and watches only VRAM.
        m.w(0x12000 + 8, 0);
        m.w(0x13000 + 16 + 8, 0);
        c.mark_dirty(0x12);
        c.mark_dirty(0x13);
        c.update(&m, false);
        assert!(!c.sys_tables && !c.is_dirty());
        let mut full = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        full.update(&m, true);
        assert_eq!(c.all_leaves(), full.all_leaves());
    }

    #[test]
    fn an_incremental_update_equals_a_full_walk_and_names_the_unit() {
        let m = tree();
        let mut c = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        let u = c.update(&m, false);
        assert!(u.full);
        assert_eq!(u.changed, vec![0]);
        assert_eq!(c.all_leaves().len(), 2);
        assert!(!c.is_dirty());
        // A new small PTE in unit 0: only that table page is re-read.
        m.w(0x14000 + 8 * 5, pte(0x21000));
        assert!(c.watches(0x14));
        c.mark_dirty(0x14);
        let u = c.update(&m, false);
        assert!(!u.full);
        assert_eq!(u.changed, vec![0]);
        assert_eq!(u.reads, 1); // the small table's page (the big table's copy is kept)
        let mut full = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        full.update(&m, true);
        assert_eq!(c.all_leaves(), full.all_leaves());
        // A 2 MiB page in PD0 entry 3: the PD0 page is dirty, unit 3 is new.
        m.w(0x13000 + 16 * 3, pte(0x60_0000));
        c.mark_dirty(0x13);
        let u = c.update(&m, false);
        assert_eq!(u.changed, vec![3 * UNIT]);
        assert_eq!(c.unit_leaves(3 * UNIT), &[(3 * UNIT, Target::Fb(0x60_0000), UNIT, 6)]);
        // Clearing the PD1 entry drops everything below it.
        m.w(0x12000, 0);
        c.mark_dirty(0x12);
        let u = c.update(&m, false);
        assert_eq!(u.changed, vec![0, 3 * UNIT]);
        assert!(c.all_leaves().is_empty());
        assert_eq!(c.table_pages(), 3); // root, PD2, PD1 stay watched
        // And back: the subtree is walked again.
        m.w(0x12000, vid(0x13000));
        c.mark_dirty(0x12);
        let u = c.update(&m, false);
        assert_eq!(u.changed, vec![0, 3 * UNIT]);
        let mut full = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        full.update(&m, true);
        assert_eq!(c.all_leaves(), full.all_leaves());
    }

    #[test]
    fn written_pages_are_patched_not_reread() {
        let m = tree();
        let mut c = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        c.update(&m, false);
        // The guest writes a PTE: the copy is patched, the update reads nothing.
        let v = pte(0x22000);
        m.w(0x14000 + 8 * 9, v);
        c.note_write(0x14, 0x14000 + 8 * 9, &v.to_le_bytes());
        let u = c.update(&m, false);
        assert_eq!(u.reads, 0);
        assert_eq!(u.changed, vec![0]);
        assert_eq!(c.leaf_count(), 3);
        // A half-qword write patches only its bytes.
        m.w(0x14000 + 8 * 9, 0);
        c.note_write(0x14, 0x14000 + 8 * 9, &[0, 0, 0, 0]);
        c.note_write(0x14, 0x14000 + 8 * 9 + 4, &[0, 0, 0, 0]);
        c.update(&m, false);
        assert_eq!(c.leaf_count(), 2);
        let mut full = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        full.update(&m, true);
        assert_eq!(c.all_leaves(), full.all_leaves());
    }

    #[test]
    fn a_walk_from_a_pd1_meets_ptes_as_directory_entries_and_maps_nothing() {
        // P17: the guest's PD1 installed as the root. Walked from it, the PD0 page reads as
        // a PD2 and the big and small page tables as PD1s, whose PTEs have bit 0 set.
        let m = tree();
        let mut c = WalkCache::new(Target::Fb(0x12000), 1 << 20);
        c.update(&m, false);
        assert!(c.all_leaves().is_empty());
        assert_eq!(c.malformed(), 2);
        let mut good = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        good.update(&m, false);
        assert_eq!(good.leaf_count(), 2);
        assert_eq!(good.malformed(), 0);
    }

    #[test]
    fn malformed_ptes_are_counted_not_leaves_and_the_count_follows_updates() {
        let m = tree();
        // Unit 1: a 2 MiB PTE of kind 0xff (P17's all-ones data words).
        m.w(0x13000 + 16, pte(0x60_0000) | (0xff << 56));
        // Unit 2: a 2 MiB PTE off its alignment.
        m.w(0x13000 + 32, pte(0x61_0000));
        // Unit 0: a 64 KiB PTE off its alignment beside the good one.
        m.w(0x15000 + 16, pte(0x41000));
        let mut c = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        c.update(&m, false);
        assert_eq!(c.malformed(), 3);
        assert_eq!(c.leaf_count(), 2);
        // A PD2 entry with bit 0 set is not followed.
        m.w(0x11008, vid(0x12000) | 1);
        c.mark_dirty(0x11);
        c.update(&m, false);
        assert_eq!(c.malformed(), 4);
        assert_eq!(c.leaf_count(), 2);
        // The guest rewrites them: the count drops, and the cache equals a full walk.
        m.w(0x13000 + 16, pte(0x60_0000));
        m.w(0x15000 + 16, 0);
        m.w(0x11008, 0);
        for p in [0x11, 0x13, 0x15] {
            c.mark_dirty(p);
        }
        c.update(&m, false);
        assert_eq!(c.malformed(), 1); // unit 2 stays off its alignment
        assert_eq!(c.leaf_count(), 3);
        let mut full = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        full.update(&m, true);
        assert_eq!(c.all_leaves(), full.all_leaves());
        assert_eq!(c.malformed(), full.malformed());
    }

    /// The census: sparse entries (invalid, volatile) are counted per level and the count
    /// follows updates like the malformed one; they are never leaves. Their VA ranges are
    /// what the shadow mirrors.
    #[test]
    fn sparse_entries_are_counted_and_follow_updates() {
        let m = tree();
        // Unit 0: a sparse 4 KiB PTE at VA 0 and a sparse 64 KiB PTE at VA 0x20000.
        m.w(0x14000, 0x8);
        m.w(0x15000 + 16, 0x8);
        // Unit 1: both halves of the dual PDE sparse (no tables); PD2[2]: a sparse directory entry.
        m.w(0x13000 + 16, 0x8);
        m.w(0x13000 + 24, 0x8);
        m.w(0x11000 + 16, 0x8);
        let mut c = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        c.update(&m, false);
        assert_eq!(c.sparse(), Sparse { dirs: 3, ptes: [0, 1, 1] });
        assert_eq!(c.sparse_lowest(), Some(0));
        assert_eq!(c.leaf_count(), 2);
        // VA 0 (4 KiB), the 64 KiB at 0x20000, unit 1 (its volatile small half adds nothing)
        // and PD2[2]'s 256 GiB.
        assert_eq!(
            c.sparse_ranges(),
            vec![(0, 0x1000), (0x2_0000, 0x3_0000), (UNIT, 2 * UNIT), (2 << 38, 3 << 38)]
        );
        let g = c.sparse_generation();
        c.mark_dirty(0x14);
        c.update(&m, false);
        assert_eq!(c.sparse_generation(), g, "a rewrite with the same entries");
        // A new leaf beside them: the leaves change, the sparse ranges do not.
        m.w(0x14000 + 8 * 7, pte(0x31000));
        c.mark_dirty(0x14);
        assert_eq!(c.update(&m, false).changed, vec![0]);
        assert_eq!(c.sparse_generation(), g);
        m.w(0x14000 + 8 * 7, 0);
        c.mark_dirty(0x14);
        c.update(&m, false);
        assert!(c.describe_va(0).ends_with("PTE64K=0x0 PTE4K=0x8"), "{}", c.describe_va(0));
        // The guest maps VA 0 and clears the other sparse entries.
        m.w(0x14000, pte(0x30000));
        m.w(0x15000 + 16, 0);
        m.w(0x13000 + 16, 0);
        m.w(0x13000 + 24, 0);
        for p in [0x13, 0x14, 0x15] {
            c.mark_dirty(p);
        }
        c.update(&m, false);
        assert_eq!(c.sparse(), Sparse { dirs: 1, ptes: [0, 0, 0] });
        assert_eq!(c.sparse_lowest(), Some(2 << 38));
        assert_eq!(c.sparse_ranges(), vec![(2 << 38, 3 << 38)]);
        assert_ne!(c.sparse_generation(), g);
        let mut full = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        full.update(&m, true);
        assert_eq!(c.sparse(), full.sparse());
        assert_eq!(c.sparse_ranges(), full.sparse_ranges());
        assert_eq!(c.all_leaves(), full.all_leaves());
        // The PD2 entry cleared: no sparse range left, and the stamp says so.
        let g = c.sparse_generation();
        m.w(0x11000 + 16, 0);
        c.mark_dirty(0x11);
        c.update(&m, false);
        assert!(c.sparse_ranges().is_empty());
        assert_ne!(c.sparse_generation(), g);
    }

    /// The sparse ranges of a unit follow the states the RM writes: a sparse 64 KiB PTE is
    /// 64 KiB, with or without a small table below it; a sparse 4 KiB PTE counts under an
    /// invalid 64 KiB PTE only; a page hides what lies below it; adjacent ranges merge
    /// across PTEs, units and levels.
    #[test]
    fn sparse_ranges_follow_the_rm_states() {
        let m = tree();
        // Unit 0 has both tables. 64 KiB slots: 1 a page (from `tree`), 2 and 3 sparse,
        // 4 sparse over a small table that maps one 4 KiB page in it (no RM state: the
        // page stays a leaf and is left out), 5 a page over sparse 4 KiB PTEs (hidden).
        m.w(0x15000 + 8 * 2, 0x8);
        m.w(0x15000 + 8 * 3, 0x8);
        m.w(0x15000 + 8 * 4, 0x8);
        m.w(0x14000 + 8 * (4 * 16 + 2), pte(0x50000));
        m.w(0x15000 + 8 * 5, pte(0x60000));
        m.w(0x14000 + 8 * (5 * 16), 0x8);
        // Slot 6: an invalid 64 KiB PTE over sparse 4 KiB PTEs 0x60000 and 0x61000, and
        // slot 31's last 4 KiB sparse: it meets unit 1.
        m.w(0x14000 + 8 * (6 * 16), 0x8);
        m.w(0x14000 + 8 * (6 * 16 + 1), 0x8);
        m.w(0x14000 + 8 * 511, 0x8);
        // Unit 1: a sparse dual PDE. Unit 2: only a big table, its first PTE sparse.
        // Unit 3: the volatile bit beside a small table (not the RM's sparse dual PDE).
        m.w(0x13000 + 16, 0x8);
        m.w(0x13000 + 32, ((0x17000u64 >> 8) << 4) | 0b010);
        m.w(0x17000, 0x8);
        m.w(0x13000 + 48, 0x8);
        m.w(0x13000 + 56, vid(0x18000));
        let mut c = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        c.update(&m, false);
        assert_eq!(
            c.sparse_ranges(),
            vec![
                (0x2_0000, 0x4_2000),
                (0x4_3000, 0x5_0000),
                (0x6_0000, 0x6_2000),
                (UNIT - 0x1000, 2 * UNIT + 0x1_0000),
            ]
        );
        // No leaf lies in a sparse range.
        for (va, _, size, _) in c.all_leaves() {
            assert!(c.sparse_ranges().iter().all(|(lo, hi)| va + size <= *lo || va >= *hi), "{va:#x}");
        }
        // The guest maps 64 KiB over the sparse slot 2, and back.
        let g = c.sparse_generation();
        m.w(0x15000 + 8 * 2, pte(0x70000));
        c.mark_dirty(0x15);
        assert_eq!(c.update(&m, false).changed, vec![0]);
        assert_eq!(c.sparse_ranges()[0], (0x3_0000, 0x4_2000));
        assert_ne!(c.sparse_generation(), g);
        m.w(0x15000 + 8 * 2, 0x8);
        c.mark_dirty(0x15);
        c.update(&m, false);
        assert_eq!(c.sparse_ranges()[0], (0x2_0000, 0x4_2000));
        let mut full = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        full.update(&m, true);
        assert_eq!(c.sparse_ranges(), full.sparse_ranges());
    }

    /// Diagnostic census: the leaves by page size, aperture and the guest's volatile and
    /// read-only bits; it follows updates and equals a full walk's; malformed, hidden, peer
    /// and sparse entries are not in it.
    #[test]
    fn the_leaf_census_counts_by_size_aperture_volatile_and_read_only() {
        const VOL: u64 = 1 << 3;
        const RO: u64 = 1 << 6;
        let spte = |pa: u64, ap: u64| ((pa >> 12) << 8) | (0x06 << 56) | (ap << 1) | 1;
        let m = tree();
        // Unit 0 holds a video 4 KiB leaf (VA 0x3000) and a video 64 KiB leaf (VA 0x10000).
        // 4 KiB guest-RAM leaves: coherent cached, coherent volatile, non-coherent volatile
        // read-only, coherent cached read-only; a peer PTE and a sparse PTE (no leaves).
        m.w(0x14000 + 8 * 4, spte(0x5000, 2));
        m.w(0x14000 + 8 * 5, spte(0x6000, 2) | VOL);
        m.w(0x14000 + 8 * 6, spte(0x7000, 3) | VOL | RO);
        m.w(0x14000 + 8 * 7, spte(0x8000, 2) | RO);
        m.w(0x14000 + 8 * 8, spte(0x9000, 1));
        m.w(0x14000 + 8 * 9, VOL);
        // A 4 KiB PTE hidden under the valid 64 KiB PTE at VA 0x10000, and a volatile
        // guest-RAM 64 KiB leaf at VA 0x20000.
        m.w(0x14000 + 8 * 16, spte(0xA000, 2));
        m.w(0x15000 + 16, spte(0x50000, 2) | VOL);
        // Unit 1: a volatile video 2 MiB leaf. Unit 2: a 2 MiB PTE off its alignment.
        m.w(0x13000 + 16, pte(0x60_0000) | VOL);
        m.w(0x13000 + 32, spte(0x61_0000, 2));
        let mut c = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        c.update(&m, false);
        let n = c.census();
        assert_eq!(c.leaf_count(), 8);
        assert_eq!(n.leaves(0, 0, true, false), 1, "2 MiB video volatile");
        assert_eq!(n.leaves(1, 0, false, false), 1, "64 KiB video cached");
        assert_eq!(n.leaves(1, 1, true, false), 1, "64 KiB coherent volatile");
        assert_eq!(n.leaves(2, 0, false, false), 1, "4 KiB video cached");
        assert_eq!(n.leaves(2, 1, false, false), 1, "4 KiB coherent cached");
        assert_eq!(n.leaves(2, 1, true, false), 1, "4 KiB coherent volatile");
        assert_eq!(n.leaves(2, 2, true, true), 1, "4 KiB non-coherent volatile read-only");
        assert_eq!(n.leaves(2, 1, false, true), 1, "4 KiB coherent cached read-only");
        assert_eq!(n.bytes(false, false), 0x1_1000);
        assert_eq!(n.bytes(false, true), UNIT);
        assert_eq!(n.bytes(true, false), 0x2000);
        assert_eq!(n.bytes(true, true), 0x1_2000);
        assert_eq!(n.total_bytes(), UNIT + 0x2_5000);
        assert_eq!(
            n.describe(),
            "leaves [vid 2M c/rw 0 c/ro 0 v/rw 1 v/ro 0; vid 64K c/rw 1 c/ro 0 v/rw 0 v/ro 0; \
             vid 4K c/rw 1 c/ro 0 v/rw 0 v/ro 0; sys-coh 64K c/rw 0 c/ro 0 v/rw 1 v/ro 0; \
             sys-coh 4K c/rw 1 c/ro 1 v/rw 1 v/ro 0; sys-ncoh 4K c/rw 0 c/ro 0 v/rw 0 v/ro 1]; \
             bytes: vid cached 0x11000 volatile 0x200000, sys cached 0x2000 volatile 0x12000"
        );
        // The guest clears the volatile bit of one leaf, drops another and the 2 MiB leaf.
        m.w(0x14000 + 8 * 5, spte(0x6000, 2));
        m.w(0x14000 + 8 * 6, 0);
        m.w(0x13000 + 16, 0);
        c.mark_dirty(0x14);
        c.mark_dirty(0x13);
        c.update(&m, false);
        let n2 = c.census();
        assert_eq!(n2.leaves(2, 1, false, false), 2);
        assert_eq!(n2.bytes(true, true), 0x1_0000);
        assert_eq!(n2.bytes(false, true), 0);
        assert!(n2.moved(&n), "a class vanished and one doubled");
        assert_eq!(c.census_sys_span(false), Some((1, 0, 0)));
        // The cached guest-RAM leaves by VA; a change of the volatile bit alone changes the unit.
        assert_eq!(c.unit_cached_sys(0), &[0x4000, 0x5000, 0x7000]);
        m.w(0x14000 + 8 * 4, spte(0x5000, 2) | VOL);
        c.mark_dirty(0x14);
        assert_eq!(c.update(&m, false).changed, vec![0]);
        assert_eq!(c.unit_cached_sys(0), &[0x5000, 0x7000]);
        m.w(0x14000 + 8 * 4, spte(0x5000, 2));
        c.mark_dirty(0x14);
        c.update(&m, false);
        assert_eq!(c.census_sys_span(true), Some((1, 0, 0)));
        assert!(!n2.moved(&n2));
        let mut full = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        full.update(&m, true);
        assert_eq!(c.census(), full.census());
        assert_eq!(c.all_leaves(), full.all_leaves());
        // Past the leaf cap nothing is cached, and nothing counted.
        let mut small = WalkCache::new(Target::Fb(0x10000), 1);
        small.update(&m, false);
        assert_eq!(small.census(), Census::default());
    }

    #[test]
    fn an_unchanged_rewrite_reports_nothing_and_the_cap_holds() {
        let m = tree();
        let mut c = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        c.update(&m, false);
        c.mark_dirty(0x14);
        assert!(c.update(&m, false).changed.is_empty());
        let mut small = WalkCache::new(Target::Fb(0x10000), 1);
        small.update(&m, false);
        assert!(small.truncated);
        assert_eq!(small.leaf_count(), 0);
    }

    /// Tables a guest reuses all over the tree: the walk ends at the caps on directories,
    /// units and sparse runs, none of which a leaf counts against.
    #[test]
    fn a_tree_of_shared_tables_is_cut_at_the_caps() {
        // One page that is its own next table at every level.
        let m = Mem::new();
        for i in 0..512 {
            m.w(0x10000 + 8 * i, vid(0x10000));
        }
        let mut c = WalkCache::new(Target::Fb(0x10000), 1 << 14);
        let u = c.update(&m, false);
        assert!(c.truncated && u.reads < 10, "{u:?}");
        assert!(c.dirs.len() <= 64 && c.units.len() <= 1024, "{} {}", c.dirs.len(), c.units.len());
        // 256 units on one page table of 256 sparse runs.
        let m = tree();
        for i in 0..512 {
            m.w(0x14000 + 8 * i, if i % 2 == 0 { 0x8 } else { 0 });
        }
        for i in 0..256 {
            m.w(0x13000 + 16 * i, 0);
            m.w(0x13008 + 16 * i, vid(0x14000));
        }
        let mut c = WalkCache::new(Target::Fb(0x10000), 1 << 14);
        c.update(&m, false);
        assert!(c.truncated);
        assert_eq!((c.sparse_ranges().len(), c.runs), (1 << 14, 1 << 14));
        // The table goes: so do the runs.
        for i in 0..256 {
            m.w(0x13008 + 16 * i, 0);
        }
        c.mark_dirty(0x13);
        c.update(&m, false);
        assert_eq!((c.sparse_ranges().len(), c.runs), (0, 0));
    }

    /// A tree that is cut at a cap and shrinks later: nothing watches the tables of the part
    /// left out, so the cache asks for a full walk once there is room, and not before.
    #[test]
    fn a_cut_tree_is_walked_again_when_it_fits() {
        let m = tree();
        // Five 512 MiB of VA on one PD0 of 256 units, and one with a single leaf of its own.
        for i in 0..256 {
            m.w(0x13000 + 16 * i, 0);
            m.w(0x13008 + 16 * i, vid(0x14000));
        }
        for i in 0..5 {
            m.w(0x12000 + 8 * i, vid(0x13000));
        }
        m.w(0x12000 + 8 * 5, vid(0x16000));
        m.w(0x16008, vid(0x17000));
        m.w(0x17000, pte(0x90000));
        let own = 5 * 256 * UNIT;
        let mut c = WalkCache::new(Target::Fb(0x10000), 1 << 14);
        c.update(&m, false);
        assert!(c.truncated && c.units.len() == c.max_units() && c.unit_leaves(own).is_empty());
        assert!(!c.is_dirty(), "a full cache does not ask for the next walk");
        // One goes: still more than half of the units.
        m.w(0x12000, 0);
        c.mark_dirty(0x12);
        assert!(!c.update(&m, false).full);
        assert!(c.truncated && !c.is_dirty());
        // Three more go: the next update finds the leaf that was left out.
        for i in 1..4 {
            m.w(0x12000 + 8 * i, 0);
        }
        c.mark_dirty(0x12);
        assert!(!c.update(&m, false).full);
        assert!(c.truncated && c.is_dirty());
        let u = c.update(&m, false);
        assert!(u.full && u.changed.contains(&own), "{u:?}");
        assert!(!c.truncated && !c.is_dirty());
        assert_eq!(c.unit_leaves(own), [(own, Target::Fb(0x90000), 0x1000, 6)]);
        let mut full = WalkCache::new(Target::Fb(0x10000), 1 << 20);
        full.update(&m, true);
        assert_eq!(c.all_leaves(), full.all_leaves());
    }
}
