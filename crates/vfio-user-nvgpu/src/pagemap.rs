// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Maps and sets of page numbers and addresses that every small store of the software copy
//! engine asks. The standard hasher guards against keys chosen to collide; here the guest picks
//! the keys, and collisions would slow only its own device.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

pub type PageMap<V> = HashMap<u64, V, BuildHasherDefault<PageHasher>>;
pub type PageSet = HashSet<u64, BuildHasherDefault<PageHasher>>;

#[derive(Clone, Copy, Default)]
pub struct PageHasher(u64);

impl Hasher for PageHasher {
    fn write_u64(&mut self, n: u64) {
        let m = u128::from(self.0 ^ n) * 0x9E37_79B9_7F4A_7C15;
        // The map takes its place from the low bits and its tag from the high ones.
        self.0 = (m >> 64) as u64 ^ m as u64;
    }

    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.write_u64(u64::from(*b));
        }
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neighbouring_pages_and_addresses_spread() {
        for step in [1u64, 1 << 12, 1 << 21, 1 << 30] {
            let mut low = HashSet::new();
            let mut high = HashSet::new();
            for i in 0..1024u64 {
                let mut h = PageHasher::default();
                h.write_u64(i * step);
                low.insert(h.finish() & 0x3FF);
                high.insert(h.finish() >> 57);
            }
            // As many places as a random hash fills: 1 - 1/e of them.
            assert!(low.len() > 560, "step {step:#x}: {} of 1024 places", low.len());
            assert_eq!(high.len(), 128, "step {step:#x}");
        }
    }
}
