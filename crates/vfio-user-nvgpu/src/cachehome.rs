// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! One address on the card per GPU cacheable guest page (`LVFIO_SYSMEM_GPU_CACHE=1`,
//! llm/design/vfio/mapping.md §2).
//!
//! The card's L2 tags a line of guest RAM with the page's IOVA. A page mapped cacheable
//! through its registered guest-RAM descriptor and through a gather descriptor
//! (hostmem.rs `gather`) at once would have two IOVAs, and a line cached under one of them
//! would not see a write through the other. So every page has one **home** while it is
//! mapped cacheable anywhere on the device: its registered descriptor, or one gather.
//!
//! - A gather takes only pages without a home ([`Homes::unused`]) and is then their home
//!   ([`Homes::claim`]). The device invalidates the L2 before (hostmem.rs `gather`), so no
//!   line from an earlier home of these pages, or from an earlier use of this gather, is
//!   left.
//! - Every later cacheable map of such a page, in any shadow VA space, goes through its home
//!   ([`Homes::place`]).
//! - A page's home ends with its last cacheable mapping, a gather with the last of its runs.
//!
//! The caller holds the host-memory lock over [`Homes::place`] and the maps it is for, so two
//! shadows never give one page two homes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

const PAGE: u64 = 0x1000;

/// A page of a registered guest-RAM descriptor: its handle and the offset in it.
pub type Page = (u32, u64);

#[derive(Debug)]
struct Home {
    /// The gather the page is mapped from and its offset there; `None`: its descriptor.
    gather: Option<Page>,
    /// Live cacheable mappings of the page.
    maps: u32,
}

#[derive(Debug)]
struct Gather {
    /// The page at every offset.
    pages: Vec<Page>,
    /// Live runs mapped from it, over all shadow VA spaces.
    runs: usize,
}

#[derive(Debug, Default)]
pub struct Homes {
    pages: HashMap<Page, Home>,
    gathers: HashMap<u32, Gather>,
    /// Gathers made so far, and the big pages mapped uncached because a gather was the
    /// home of a page in them.
    made: u64,
    uncached: u64,
}

/// The device's [`Homes`], shared by its shadow VA spaces.
#[derive(Clone, Debug, Default)]
pub struct CacheHomes(Arc<Mutex<Homes>>);

impl CacheHomes {
    pub fn lock(&self) -> MutexGuard<'_, Homes> {
        self.0.lock().unwrap()
    }
}

impl Homes {
    /// The registered page behind `(h_mem, off)`: itself, or the page of a gather.
    pub fn page(&self, h_mem: u32, off: u64) -> Page {
        match self.gathers.get(&h_mem) {
            Some(g) => g.pages[(off / PAGE) as usize],
            None => (h_mem, off),
        }
    }

    /// Whether `page` is mapped cacheable nowhere.
    pub fn unused(&self, page: Page) -> bool {
        !self.pages.contains_key(&page)
    }

    /// Gather `g` is the home of `pages`, every one of them unused before and named once.
    pub fn claim(&mut self, g: u32, pages: Vec<Page>) {
        for (i, p) in pages.iter().enumerate() {
            self.pages.insert(*p, Home { gather: Some((g, i as u64 * PAGE)), maps: 0 });
        }
        self.gathers.insert(g, Gather { pages, runs: 0 });
        self.made += 1;
    }

    /// Where a cacheable leaf of `size` bytes at `(h_mem, off)` of a registered descriptor is
    /// mapped from, and whether cacheable. A leaf larger than 4 KiB with a page whose home is
    /// a gather cannot be mapped from there: it is mapped uncached.
    pub fn place(&mut self, h_mem: u32, off: u64, size: u64) -> (u32, u64, bool) {
        let gather = |p: Page| self.pages.get(&p).and_then(|h| h.gather);
        if size == PAGE {
            let (h, o) = gather((h_mem, off)).unwrap_or((h_mem, off));
            return (h, o, true);
        }
        let split = (0..size / PAGE).any(|i| gather((h_mem, off + i * PAGE)).is_some());
        self.uncached += u64::from(split);
        (h_mem, off, !split)
    }

    /// A run `[off, off + len)` of `h_mem` was mapped cacheable.
    pub fn mapped(&mut self, h_mem: u32, off: u64, len: u64) {
        for at in (off..off + len).step_by(PAGE as usize) {
            let page = self.page(h_mem, at);
            let gather = (page != (h_mem, at)).then_some((h_mem, at));
            let home = self.pages.entry(page).or_insert(Home { gather, maps: 0 });
            debug_assert_eq!(home.gather, gather, "page {page:x?} mapped away from its home");
            home.maps += 1;
        }
        self.runs(h_mem, 1);
    }

    /// `[off, off + len)` of `h_mem` lost its cacheable mapping (the run it was in is
    /// counted by [`Self::runs`]).
    pub fn unmapped(&mut self, h_mem: u32, off: u64, len: u64) {
        for at in (off..off + len).step_by(PAGE as usize) {
            let page = self.page(h_mem, at);
            if let Some(home) = self.pages.get_mut(&page) {
                home.maps = home.maps.saturating_sub(1);
                if home.maps == 0 {
                    self.pages.remove(&page);
                }
            }
        }
    }

    /// `n` runs of `h_mem` more or less; whether it is a gather that no run uses any more
    /// (it is forgotten, and the caller frees it).
    pub fn runs(&mut self, h_mem: u32, n: isize) -> bool {
        let Some(g) = self.gathers.get_mut(&h_mem) else {
            return false;
        };
        g.runs = g.runs.saturating_add_signed(n);
        if g.runs > 0 {
            return false;
        }
        // Pages it was made for that were never mapped.
        for p in self.gathers.remove(&h_mem).into_iter().flat_map(|g| g.pages) {
            if self.pages.get(&p).is_some_and(|h| h.gather.is_some_and(|(g, _)| g == h_mem)) {
                self.pages.remove(&p);
            }
        }
        true
    }

    /// For the exit log.
    pub fn line(&self) -> String {
        format!(
            "cacheable guest pages: {} mapped now, {} gather(s) made, {} live, {} big page(s) mapped uncached over a gather's page",
            self.pages.len(),
            self.made,
            self.gathers.len(),
            self.uncached
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAM: u32 = 7;

    fn pages(offs: &[u64]) -> Vec<Page> {
        offs.iter().map(|o| (RAM, *o)).collect()
    }

    /// A page has one home while it is mapped: the gather that claimed it, for every later
    /// map too, until its last mapping goes; then its descriptor again.
    #[test]
    fn a_page_keeps_its_home_until_its_last_mapping_is_gone() {
        let mut h = Homes::default();
        h.claim(100, pages(&[0x5000, 0x3000]));
        assert!(!h.unused((RAM, 0x3000)));
        assert_eq!(h.place(RAM, 0x3000, PAGE), (100, 0x1000, true));
        h.mapped(100, 0, 0x2000);
        // Another VA space maps the page: from the gather as well.
        h.mapped(100, 0x1000, PAGE);
        // The first run goes; the second keeps its page's home and the gather.
        h.unmapped(100, 0, 0x2000);
        assert!(!h.runs(100, -1));
        assert_eq!(h.place(RAM, 0x3000, PAGE), (100, 0x1000, true));
        assert_eq!(h.place(RAM, 0x5000, PAGE), (RAM, 0x5000, true));
        // Its other page is mapped from its descriptor in between: the end of the gather
        // leaves that home alone.
        h.mapped(RAM, 0x5000, PAGE);
        h.unmapped(100, 0x1000, PAGE);
        assert!(h.runs(100, -1));
        assert!(h.unused((RAM, 0x3000)) && !h.unused((RAM, 0x5000)));
        assert!(!h.runs(100, -1), "forgotten");
        h.unmapped(RAM, 0x5000, PAGE);
        assert!(h.pages.is_empty() && h.gathers.is_empty());
    }

    /// A gather no map took is forgotten with the claims on its pages.
    #[test]
    fn an_unused_gather_gives_its_pages_back() {
        let mut h = Homes::default();
        h.claim(100, pages(&[0x5000, 0x3000]));
        assert!(h.runs(100, 0));
        assert!(h.unused((RAM, 0x3000)) && h.unused((RAM, 0x5000)));
    }

    /// A 64 KiB leaf is one IOVA range, so it cannot follow a page into a gather: uncached.
    #[test]
    fn a_big_page_over_a_gathered_page_is_mapped_uncached() {
        let mut h = Homes::default();
        assert_eq!(h.place(RAM, 0x1_0000, 0x1_0000), (RAM, 0x1_0000, true));
        h.claim(100, pages(&[0x1_3000]));
        assert_eq!(h.place(RAM, 0x1_0000, 0x1_0000), (RAM, 0x1_0000, false));
        assert_eq!(h.place(RAM, 0x2_0000, 0x1_0000), (RAM, 0x2_0000, true));
    }
}
