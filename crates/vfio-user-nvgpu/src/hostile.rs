// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! What a hostile guest kernel can send, against the fakes of the unit tests: random and
//! crafted page tables (shadow/tests/hostile.rs), message queues and RPCs ([`rpc`]), BAR
//! accesses and mapped pages ([`bars`]), GPFIFO entries and pushbuffers
//! (channel/tests/hostile.rs). The properties are the same everywhere: no panic (a panic ends
//! the VM's GPU), no host mapping outside the reservation and the registered guest RAM, and a
//! bound on time and memory for any one request.
//!
//! The seeds are fixed, so a failure repeats. `HOSTILE_ROUNDS=<factor>` multiplies the
//! rounds of every test.

mod bars;
mod rpc;

/// splitmix64: a full-period generator with one word of state.
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Rng(seed)
    }

    pub(crate) fn u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let z = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub(crate) fn u32(&mut self) -> u32 {
        self.u64() as u32
    }

    /// Below `n` (`n > 0`).
    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.u64() % n
    }

    pub(crate) fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len() as u64) as usize]
    }

    /// One in `n`.
    pub(crate) fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }

    pub(crate) fn bytes(&mut self, n: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(n + 8);
        while v.len() < n {
            v.extend_from_slice(&self.u64().to_le_bytes());
        }
        v.truncate(n);
        v
    }

    /// A dword as a hostile guest picks it: zero, all ones, a power of two or next to one, a
    /// small number, or anything.
    pub(crate) fn odd_u32(&mut self) -> u32 {
        match self.below(6) {
            0 => 0,
            1 => u32::MAX,
            2 => 1 << self.below(32),
            3 => (1u32 << self.below(32)).wrapping_sub(1),
            4 => self.below(64) as u32,
            _ => self.u32(),
        }
    }

    /// The same for an address or a length.
    pub(crate) fn odd_u64(&mut self) -> u64 {
        match self.below(6) {
            0 => u64::MAX - self.below(0x2000),
            1 => 1 << self.below(64),
            2 => (1u64 << self.below(64)).wrapping_sub(1 + self.below(8)),
            3 => self.below(0x4000),
            4 => self.u64() & !0xFFF,
            _ => self.u64(),
        }
    }

    /// `n` bytes of one kind: zeros, ones, odd dwords, small dwords or noise.
    pub(crate) fn odd_bytes(&mut self, n: usize) -> Vec<u8> {
        match self.below(5) {
            0 => vec![0; n],
            1 => vec![0xFF; n],
            2 => self.bytes(n),
            k => {
                let mut v = Vec::with_capacity(n + 4);
                while v.len() < n {
                    let w = if k == 3 { self.odd_u32() } else { self.below(8) as u32 };
                    v.extend_from_slice(&w.to_le_bytes());
                }
                v.truncate(n);
                v
            }
        }
    }
}

/// `n` rounds times `HOSTILE_ROUNDS` (at least 1).
pub(crate) fn rounds(n: usize) -> usize {
    let factor = std::env::var("HOSTILE_ROUNDS").ok().and_then(|v| v.parse::<usize>().ok());
    n * factor.unwrap_or(1).max(1)
}

/// Run `device` while another vCPU repeats `write`. A panic of the device ends the writer and
/// goes on from here, so that the test fails and does not hang.
pub(crate) fn beside(mut write: impl FnMut() + Send, device: impl FnOnce()) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let stop = AtomicBool::new(false);
    let r = std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                write();
            }
        });
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(device));
        stop.store(true, Ordering::Relaxed);
        r
    });
    if let Err(panic) = r {
        std::panic::resume_unwind(panic);
    }
}

/// A file of `size` bytes with no name, as the VMM's guest RAM.
pub(crate) fn ram_file(tag: &str, size: u64) -> std::fs::File {
    let path = std::env::temp_dir().join(format!("nvgpu-hostile-{tag}-{}", std::process::id()));
    let f = std::fs::File::options().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    f.set_len(size).unwrap();
    f
}

/// `size` bytes of guest RAM at guest address `gpa`.
pub(crate) fn guest_ram(tag: &str, gpa: u64, size: u64) -> crate::guestmem::GuestMemory {
    let mut mem = crate::guestmem::GuestMemory::new();
    mem.map(gpa, size, 0, &ram_file(tag, size)).unwrap();
    mem
}

/// Every hexadecimal literal of `digits` digits in the crate's sources: the commands (8), the
/// classes (4) and the registers (6) the device tells apart are among them.
pub(crate) fn literals(digits: usize) -> Vec<u32> {
    fn walk(dir: &std::path::Path, digits: usize, out: &mut std::collections::BTreeSet<u32>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, digits, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                let text = std::fs::read_to_string(&p).unwrap();
                for (at, _) in text.match_indices("0x") {
                    let hex: String = text[at + 2..]
                        .chars()
                        .take_while(|c| c.is_ascii_hexdigit() || *c == '_')
                        .filter(|c| *c != '_')
                        .collect();
                    if hex.len() == digits {
                        out.insert(u32::from_str_radix(&hex, 16).unwrap());
                    }
                }
            }
        }
    }
    let mut out = std::collections::BTreeSet::new();
    walk(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), digits, &mut out);
    out.into_iter().collect()
}
