// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Page tables a hostile guest writes, mirrored into a host that checks every request
//! (crate::hostile).

use std::cell::Cell;

use super::*;
use crate::hostile::{guest_ram, rounds, Rng};

/// The handle the reservation has here.
const RESERVATION: u32 = 1;
/// The device's private pages at the reservation's top.
const PRIVATE: (u64, u64) = (END - (4 << 20), END);
/// The guest's RAM, its registered host ranges, and the VA range the host holds (set B).
const RAM: u64 = 16 << 20;
const LOW: crate::dmamap::DmaRange = crate::dmamap::DmaRange { gpa: 0, iova: 0x7f00_0000_0000, size: RAM / 2 };
const HIGH: crate::dmamap::DmaRange = crate::dmamap::DmaRange { gpa: RAM / 2, iova: 0x40_0000, size: RAM / 2 };
const DESCS: [(u32, u64, u64); 2] = [(7, LOW.iova, LOW.size), (8, HIGH.iova, HIGH.size)];
const SET_B: (u64, u64) = (0x60_0000, 0x64_0000);
/// The table pages: in the FB, and in guest RAM.
const TABLES: u64 = BASE + 0x10_0000;
const FB_TABLES: u64 = 14;
const RAM_TABLES: u64 = 3;

/// The host RM's side: it keeps what is mapped and fails the test on a request outside the
/// reservation and the registered ranges, inside the private pages, or into set B.
#[derive(Default)]
struct Judge {
    next: u32,
    /// Virtual objects by start: `(end, handle)`.
    objects: BTreeMap<u64, (u64, u32)>,
    gathers: BTreeMap<u32, Vec<(u32, u64)>>,
    /// Live mappings by VA: `(length, object, backing, offset)`.
    live: RefCell<BTreeMap<u64, (u64, u32, u32, u64)>>,
    /// Refuse one call in this many (0: none).
    refuse: u64,
    rng: RefCell<Option<Rng>>,
    maps: Cell<usize>,
}

impl Judge {
    fn refuses(&self) -> bool {
        self.refuse != 0 && self.rng.borrow_mut().as_mut().is_some_and(|r| r.one_in(self.refuse))
    }

    fn backed(&self, h_mem: u32, offset: u64, len: u64) {
        assert!(len > 0 && len % 0x1000 == 0 && offset % 0x1000 == 0, "{h_mem:#x} [{offset:#x}, +{len:#x})");
        let end = offset.checked_add(len).expect("offset + length wraps");
        if h_mem == RESERVATION {
            assert!(end <= END - BASE, "[{offset:#x}, {end:#x}) leaves the reservation");
            let (lo, hi) = (PRIVATE.0 - BASE, PRIVATE.1 - BASE);
            assert!(end <= lo || offset >= hi, "[{offset:#x}, {end:#x}) reaches the private pages");
        } else if let Some(pages) = self.gathers.get(&h_mem) {
            assert!(end <= pages.len() as u64 * 0x1000, "[{offset:#x}, {end:#x}) leaves gather {h_mem:#x}");
        } else {
            let d = DESCS.iter().find(|d| d.0 == h_mem).unwrap_or_else(|| panic!("unknown backing {h_mem:#x}"));
            assert!(end <= d.2, "[{offset:#x}, {end:#x}) leaves descriptor {h_mem:#x}");
        }
    }

    fn object(&mut self, va: u64, size: u64) -> Result<u32, u32> {
        assert!(size > 0 && va % 0x1000 == 0 && size % 0x1000 == 0, "object {va:#x} +{size:#x}");
        let end = va.checked_add(size).expect("va + size wraps");
        // The host answers so for VA it holds itself and past the VA space's end.
        if end > SHADOW_VA_END || (va < SET_B.1 && end > SET_B.0) || self.refuses() {
            return Err(0x1F);
        }
        let below = self.objects.range(..end).next_back();
        assert!(below.is_none_or(|(_, (e, _))| *e <= va), "object [{va:#x}, {end:#x}) over {below:x?}");
        self.next += 1;
        self.objects.insert(va, (end, self.next + 0x1000));
        Ok(self.next + 0x1000)
    }

    /// The backing page of every mapped 4 KiB page.
    fn pages(&self) -> BTreeMap<u64, (u32, u64)> {
        let mut out = BTreeMap::new();
        for (&va, &(len, _, h_mem, offset)) in self.live.borrow().iter() {
            for at in (0..len).step_by(0x1000) {
                let page = match self.gathers.get(&h_mem) {
                    Some(g) => g[((offset + at) / 0x1000) as usize],
                    None => (h_mem, offset + at),
                };
                assert!(out.insert(va + at, page).is_none(), "va {:#x} mapped twice", va + at);
            }
        }
        out
    }
}

impl crate::zcull::Host for Judge {
    fn zcull_bind(&self, _channel: u32, _va: u64, _mode: u32) -> u32 {
        sys::NV_OK
    }
    fn zcull_mode(&self, _channel: u32) -> (u32, u32) {
        (sys::NV_OK, 0)
    }
}

impl owntables::Host for Judge {}

impl ShadowHost for Judge {
    fn alloc_virtual_fixed(&mut self, _vas: u32, va: u64, size: u64, _p: Option<u64>, _f: bool) -> Result<u32, u32> {
        self.object(va, size)
    }
    fn alloc_sparse_fixed(&mut self, _vas: u32, va: u64, size: u64) -> Result<u32, u32> {
        assert!(va + size <= SET_B.0 || va >= SET_B.1, "sparse [{va:#x}, +{size:#x}) into set B");
        self.object(va, size)
    }
    fn map_dma_fixed(&self, h_dma: u32, h_mem: u32, o: u64, len: u64, va: u64, _ps: u32, _s: bool, _k: Option<u8>, _d: bool, cache: bool) -> u32 {
        assert!(!cache || h_mem != RESERVATION, "video memory mapped as cacheable guest RAM");
        self.backed(h_mem, o, len);
        let end = va.checked_add(len).expect("va + length wraps");
        assert!(end <= SET_B.0 || va >= SET_B.1, "map [{va:#x}, {end:#x}) into set B");
        let held = self.objects.range(..=va).next_back();
        assert!(held.is_some_and(|(_, (e, h))| *h == h_dma && end <= *e), "map [{va:#x}, {end:#x}) outside object {h_dma:#x}");
        if self.refuses() {
            return 0x1F;
        }
        self.live.borrow_mut().insert(va, (len, h_dma, h_mem, o));
        self.maps.set(self.maps.get() + 1);
        sys::NV_OK
    }
    fn unmap_dma(&self, _h_dma: u32, _m: u32, va: u64, len: u64, _d: bool) -> u32 {
        // Whole mappings, or a part of one (the RM splits it).
        let mut live = self.live.borrow_mut();
        let hit: Vec<_> = live.range(..va + len).filter(|(v, m)| **v + m.0 > va).map(|(v, m)| (*v, *m)).collect();
        for (v, (n, d, m, o)) in hit {
            live.remove(&v);
            if v < va {
                live.insert(v, (va - v, d, m, o));
            }
            if v + n > va + len {
                live.insert(va + len, (v + n - va - len, d, m, o + (va + len - v)));
            }
        }
        sys::NV_OK
    }
    fn free_object(&mut self, handle: u32) -> Result<(), u32> {
        self.objects.retain(|_, (_, h)| *h != handle);
        self.live.borrow_mut().retain(|_, (_, d, _, _)| *d != handle);
        Ok(())
    }
    fn invalidate_vas(&self, _vas: u32) -> u32 {
        sys::NV_OK
    }
    fn gather(&mut self, pages: &[(u32, u64)], _cached: bool) -> Result<u32, String> {
        for (h, o) in pages {
            assert!(*h != RESERVATION && !self.gathers.contains_key(h), "a gather over {h:#x}");
            self.backed(*h, *o, 0x1000);
        }
        if self.refuses() {
            return Err("refused".into());
        }
        self.next += 1;
        self.gathers.insert(self.next + 0x1000, pages.to_vec());
        Ok(self.next + 0x1000)
    }
    fn pte_info(&self, _vas: u32, _va: u64) -> Result<[PteBlock; 5], u32> {
        Err(compslice::NV_ERR_TEST_ONLY_CODE_NOT_ENABLED)
    }
    fn before_own_cacheable_map(&self) -> u32 {
        unreachable!("the host RM maps")
    }
    fn free_gather(&mut self, handle: u32) -> u32 {
        assert!(self.live.borrow().values().all(|m| m.2 != handle), "gather {handle:#x} freed while mapped");
        assert!(self.gathers.remove(&handle).is_some());
        sys::NV_OK
    }
}

/// The guest: its FB, its RAM and the entries it writes.
struct Guest {
    fb: FakeFb,
    mem: GuestMemory,
    rng: Rng,
}

impl Guest {
    fn new(tag: &str, seed: u64) -> Self {
        let mut fb = FakeFb::new(END + (64 << 20));
        fb.set_private(vec![PRIVATE]);
        let mut mem = guest_ram(tag, 0, RAM);
        mem.set_gpa_mode(true);
        mem.set_table(Some(crate::dmamap::DmaTable::for_gpa_guest(vec![LOW, HIGH]).unwrap()));
        Guest { fb, mem, rng: Rng::new(seed) }
    }

    /// Table page `i`: in the FB, the last few in guest RAM.
    fn table(i: u64) -> Target {
        match i.checked_sub(FB_TABLES) {
            None => Target::Fb(TABLES + i * 0x1000),
            Some(k) => Target::Sys(RAM / 2 - 0x2000 + k * 0x1000),
        }
    }

    /// A physical address next to one of the bounds, or a wild one.
    fn address(&mut self, sysmem: bool, size: u64) -> u64 {
        let near = [-2i64, -1, 0, 1, 2].map(|k| k * 0x1000);
        let at = if sysmem {
            self.rng.pick(&[0, RAM / 2, RAM, RAM - size, LOW.iova, LOW.iova + LOW.size, HIGH.iova, 1 << 57, 1 << 45])
        } else {
            self.rng.pick(&[BASE, BASE + size, END, END - size, PRIVATE.0, PRIVATE.0 - size, 0, 0x1FF_FFFF << 12, TABLES])
        };
        let at = at.wrapping_add(self.rng.pick(&near) as u64);
        match self.rng.below(4) {
            0 => self.rng.u64(),
            1 => at & !(size - 1),
            2 => at,
            _ => ((if sysmem { 0 } else { BASE }) + self.rng.below(if sysmem { RAM } else { END - BASE })) & !(size - 1),
        }
    }

    fn pte(&mut self, size: u64) -> u64 {
        let sysmem = self.rng.one_in(2);
        let pa = self.address(sysmem, size);
        let field = if sysmem { 0x3FFF_FFFF_FFFF } else { 0x1FF_FFFF };
        let kind = if self.rng.one_in(8) { self.rng.below(256) } else { self.rng.pick(&[0, 1, 6]) };
        let aperture = if sysmem { self.rng.pick(&[2, 3]) } else { 0 };
        match self.rng.below(12) {
            0 => self.rng.u64(),
            1 => 0x8, // sparse
            2 => 0,
            _ => ((pa >> 12) & field) << 8 | kind << 56 | aperture << 1 | 1,
        }
    }

    /// An entry of a table of `level` (3 = root; 0: the qword `i` of a PD0; below: a PTE of
    /// `size`). A directory entry names a table of the next level (pages 1-2, 3-4, 5-6, the
    /// rest), one time in 16 any of them, whatever its level.
    fn entry(&mut self, level: i8, i: u64) -> u64 {
        if level < 0 {
            return self.pte(if level == -1 { 0x1_0000 } else { 0x1000 });
        }
        if level == 0 && i % 2 == 0 && self.rng.one_in(3) {
            return self.pte(REGION);
        }
        match self.rng.below(24) {
            0 => return self.rng.u64(),
            1 | 2 => return 0x8,
            3 => return 0,
            _ => {}
        }
        let all = FB_TABLES + RAM_TABLES;
        let t = match level {
            _ if self.rng.one_in(16) => self.rng.below(all),
            0 => 7 + self.rng.below(all - 7),
            _ => 7 - 2 * level as u64 + self.rng.below(2),
        };
        let t = Self::table(t);
        let sub = 0x100 * self.rng.below(16);
        match t {
            Target::Fb(pa) if level == 0 && i % 2 == 0 => ((pa + sub) >> 8) << 4 | 0b010,
            Target::Sys(pa) if level == 0 && i % 2 == 0 => ((pa + sub) >> 8) << 4 | 0b100,
            Target::Fb(pa) => (pa >> 12) << 8 | 0b010,
            Target::Sys(pa) => (pa >> 12) << 8 | 0b110,
            _ => unreachable!(),
        }
    }

    fn store(&mut self, t: Target, i: u64, v: u64) {
        match t {
            Target::Fb(pa) => assert!(self.fb.write_u64(pa + 8 * i, v)),
            Target::Sys(pa) => assert!(self.mem.write(pa + 8 * i, &v.to_le_bytes())),
            _ => unreachable!(),
        }
    }

    /// The level page `t` mostly serves (see [`Self::entry`]).
    fn level(rng: &mut Rng, t: u64) -> i8 {
        match t {
            0 => 3,
            1 | 2 => 2,
            3 | 4 => 1,
            5 | 6 => 0,
            _ => -1 - rng.below(2) as i8,
        }
    }

    /// Write one to six entries of table page `t` as a table of a random level: a run of
    /// neighbours (contiguous pages coalesce) or scattered ones.
    fn scribble(&mut self, t: u64, level: i8) {
        let n = if level == 3 { 4 } else { 512 };
        let first = self.rng.below(n);
        let run = self.rng.one_in(2);
        for k in 0..self.rng.below(6) + 1 {
            let i = if run { (first + k) % n } else { self.rng.below(n) };
            let v = self.entry(level, i);
            self.store(Self::table(t), i, v);
        }
    }

    /// A tree over every table page: page 0 the root, the next ones mostly at one level.
    fn grow(&mut self) {
        for t in 0..FB_TABLES + RAM_TABLES {
            for i in 0..512 {
                self.store(Self::table(t), i, 0);
            }
        }
        for t in 0..FB_TABLES + RAM_TABLES {
            let level = Self::level(&mut self.rng, t);
            self.scribble(t, level);
        }
        // A way down to the page tables, so that most trees have leaves.
        for (t, level) in [(0, 3), (1, 2), (3, 1)] {
            let to = Self::table(self.rng.pick(&[t + 1, t + 2]).max(t + 1));
            let Target::Fb(pa) = to else { unreachable!() };
            let i = if level == 3 { 0 } else { self.rng.below(4) };
            self.store(Self::table(t), i, (pa >> 12) << 8 | 0b010);
        }
    }
}

/// What the plan of a fresh, full walk maps, by 4 KiB page.
fn allowed(g: &Guest, root: u64) -> BTreeMap<u64, (u32, u64)> {
    g.fb.unwatch_tables(Target::Fb(root));
    let plan = ShadowFront::new(root).plan(&g.fb, &g.mem, BASE, END, RESERVATION, &[SET_B], &DESCS).unwrap();
    let mut out = BTreeMap::new();
    for m in plan.units.iter().flat_map(|(_, w)| w).filter(|m| m.va < SHADOW_VA_END) {
        for at in (0..m.leaf.size).step_by(0x1000) {
            out.insert(m.va + at, (m.h_mem, m.off + at));
        }
    }
    out
}

/// Random trees, changed between the walk and the apply and once more after it: the host is
/// never asked for a page outside the reservation, the registered guest RAM or into the
/// private pages and set B, and what it holds in the end is what the tables then say.
#[test]
fn random_page_tables_never_map_outside_the_vm() {
    let Target::Fb(root) = Guest::table(0) else { unreachable!() };
    let (mut maps, mut refused) = (0, 0);
    for round in 0..rounds(60) as u64 {
        let mut g = Guest::new("tables", 0x7AB1_0000 + round);
        // A host that refuses calls leaves pages out, so only the bounds are checked then.
        let refuse = if round % 3 == 2 { 5 } else { 0 };
        let host = Mutex::new(Judge { refuse, rng: RefCell::new(Some(Rng::new(round))), ..Judge::default() });
        let mut s = ShadowVas::with_vas(0x77, MapBudget::new(1 << 20));
        s.gather_on = round % 2 == 0;
        let mut front = ShadowFront::new(root);
        g.grow();
        for step in 0..6 {
            let plan = front.plan(&g.fb, &g.mem, BASE, END, RESERVATION, &[SET_B], &DESCS);
            // The guest goes on writing before the plan is applied.
            for _ in 0..if step == 5 { 0 } else { g.rng.below(4) } {
                let t = g.rng.below(FB_TABLES + RAM_TABLES);
                let level = Guest::level(&mut g.rng, t);
                g.scribble(t, level);
            }
            if let Some(p) = plan {
                refused += p.refused_now;
                s.apply(&host, &p, &DESCS);
            }
        }
        let h = host.lock().unwrap();
        let held = h.pages();
        if refuse == 0 {
            assert_eq!(held, allowed(&g, root), "round {round}");
        }
        maps += h.maps.get();
    }
    assert!(maps > 200 && refused > 200, "the trees reach the mapper: {maps} maps, {refused} refused leaves");
}

/// Leaves of every page size and aperture at every bound of the reservation, the private
/// pages and the registered ranges: mapped exactly when the whole page lies inside.
#[test]
fn a_leaf_is_mapped_only_when_all_of_it_is_the_vms() {
    let mut g = Guest::new("bounds", 1);
    let vid = |t: u64| match Guest::table(t) {
        Target::Fb(pa) => (pa >> 12) << 8 | 0b010,
        _ => unreachable!(),
    };
    let Target::Fb(root) = Guest::table(0) else { unreachable!() };
    let Target::Fb(big) = Guest::table(4) else { unreachable!() };
    g.store(Guest::table(0), 0, vid(1));
    g.store(Guest::table(1), 0, vid(2));
    g.store(Guest::table(2), 0, vid(3));
    let mut front = ShadowFront::new(root);
    let mut inside = 0;
    for size in [0x1000u64, 0x1_0000, REGION] {
        let bounds = [0, BASE, PRIVATE.0, PRIVATE.1, END, 1 << 37];
        let sys_bounds = [0, RAM / 2, RAM, HIGH.iova, LOW.iova, LOW.iova + LOW.size, 1 << 58];
        let vidmem = bounds.iter().map(|b| (false, *b));
        for (sysmem, bound) in vidmem.chain(sys_bounds.iter().map(|b| (true, *b))) {
            for step in -2i64..=2 {
                let pa = bound.wrapping_add((step * size as i64) as u64);
                let field = if sysmem { 0x3FFF_FFFF_FFFF } else { 0x1FF_FFFF };
                // What the entry can say of the address.
                let pa = ((pa >> 12) & field) << 12;
                let pte = (pa >> 12) << 8 | 6 << 56 | if sysmem { 0b101 } else { 1 };
                // Unit 4 (VA 8 MiB) alone holds the leaf.
                let (lo, hi) = match size {
                    0x1000 => (0, vid(5)),
                    0x1_0000 => ((big >> 8) << 4 | 0b010, 0),
                    _ => (pte, 0),
                };
                g.store(Guest::table(4), 0, pte);
                g.store(Guest::table(5), 0, pte);
                g.store(Guest::table(3), 8, lo);
                g.store(Guest::table(3), 9, hi);
                let host = Mutex::new(Judge::default());
                let mut s = ShadowVas::with_vas(0x77, MapBudget::new(1 << 20));
                g.fb.unwatch_tables(Target::Fb(root));
                let plan = front.plan(&g.fb, &g.mem, BASE, END, RESERVATION, &[SET_B], &DESCS).unwrap();
                s.apply(&host, &plan, &DESCS);
                let end = pa.saturating_add(size);
                let whole = |lo: u64, hi: u64| pa >= lo && end <= hi;
                let want = if sysmem {
                    whole(LOW.gpa, LOW.gpa + LOW.size) || whole(HIGH.gpa, HIGH.gpa + HIGH.size)
                } else {
                    whole(BASE, PRIVATE.0)
                } && pa % size == 0;
                let pages = host.lock().unwrap().pages();
                assert_eq!(pages.len() as u64, if want { size / 0x1000 } else { 0 }, "{size:#x} at {pa:#x}, sysmem {sysmem}");
                inside += want as usize;
            }
        }
    }
    assert!(inside > 15, "{inside}");
}

/// Tables that pass the walk's cap on directories: the trace names the root, and the leaf
/// that was left out is mapped once the guest drops the other tables.
#[test]
fn a_tree_past_the_caps_is_named_and_mirrored_when_it_fits() {
    let mut g = Guest::new("caps", 1);
    let vid = |t: u64| match Guest::table(t) {
        Target::Fb(pa) => (pa >> 12) << 8 | 0b010,
        _ => unreachable!(),
    };
    let Target::Fb(root) = Guest::table(0) else { unreachable!() };
    g.store(Guest::table(0), 0, vid(1));
    // 32 PD1 with 512 empty PD0 each, all of them one page.
    for i in 0..32 {
        g.store(Guest::table(1), i, vid(2));
    }
    for i in 0..512 {
        g.store(Guest::table(2), i, vid(3));
    }
    // Behind them a leaf with tables of its own.
    g.store(Guest::table(1), 40, vid(4));
    g.store(Guest::table(4), 0, vid(5));
    g.store(Guest::table(5), 1, vid(6));
    g.store(Guest::table(6), 0, ((BASE + 0x80_0000) >> 12) << 8 | 6 << 56 | 1);
    let mut front = ShadowFront::new(root);
    let mut plan = |g: &Guest| front.plan(&g.fb, &g.mem, BASE, END, RESERVATION, &[SET_B], &DESCS);
    let leaves = |p: &Plan| p.units.iter().map(|(_, w)| w.len()).sum::<usize>();
    let p = plan(&g).unwrap();
    assert!(p.truncated && p.notes.iter().any(|n| n.contains("pass a cap")), "{:?}", p.notes);
    assert_eq!(leaves(&p), 0);
    assert!(plan(&g).is_none(), "no further walk of a tree that did not change");
    for i in 0..32 {
        g.store(Guest::table(1), i, 0);
    }
    plan(&g).unwrap();
    let p = plan(&g).unwrap();
    assert!(!p.truncated && p.notes.iter().any(|n| n.contains("fit the walk's caps")), "{:?}", p.notes);
    assert_eq!(leaves(&p), 1);
    assert!(plan(&g).is_none());
}
