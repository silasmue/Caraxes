// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The GPFIFO entries, pushbuffers and USERDs of a hostile guest on the software executor
//! (crate::hostile): no panic, no access to the device's private pages, no unbounded work.

use super::*;
use crate::hostile::{rounds, Rng};

const FB: u64 = 64 << 20;
/// Two ranges of the device's own, as a slot and the top of the carve-out are.
const PRIVATE: [(u64, u64); 2] = [(0x300_0000, 0x308_0000), (0x3F8_0000, FB)];
/// Offsets in each of them that carry a mark.
const MARKED: [u64; 3] = [0, 0x1000, 0x7_F000];
const USERD: u64 = 0x20_0000;
const VA: u64 = 0x1000_0000;
/// VA pages of the world and those added here: 8 FB pages, 8 of guest RAM, then the private
/// pages, the FB's end, and guest-physical addresses no one mapped.
const PAGES: u64 = 24;

struct Guest {
    fb: FakeFb,
    sys: GuestMemory,
    reg: Registry,
}

impl Guest {
    fn new(tag: &str) -> Self {
        let (mut fb, sys, path, _) = world(tag);
        std::fs::remove_file(path).unwrap();
        for (k, pte) in [
            (16, PRIVATE[0].0 >> 12 << 8 | 1),
            (17, (PRIVATE[0].1 - 0x1000) >> 12 << 8 | 1),
            (18, PRIVATE[1].0 >> 12 << 8 | 1),
            (19, (FB - 0x1000) >> 12 << 8 | 1),
            (20, FB >> 12 << 8 | 1),
            (21, 0xFFFF_FF00 | 1),
            (22, 0x4010_0000 >> 12 << 8 | 0b101),
            (23, u64::MAX >> 10 << 8 | 0b101),
        ] {
            fb.write_u64(0x14000 + 8 * k, pte);
        }
        for (b, _) in PRIVATE {
            for o in MARKED {
                fb.write(b + o, &[0xA5; 0x1000]);
            }
        }
        fb.set_private(PRIVATE.to_vec());
        let mut g = Guest { fb, sys, reg: Registry::new(classes()) };
        g.restart(Target::Fb(USERD), VA);
        g
    }

    /// A new registry with channel 9 on the given USERD and GPFIFO.
    fn restart(&mut self, userd: Target, gpfifo: u64) {
        self.reg = Registry::new(classes());
        self.reg.software_fb_range = Some((0, PRIVATE[1].0));
        self.reg.vaspaces.insert((1, 0x20), Some(Target::Fb(0x10000)));
        let params = channel_params(9, gpfifo, USERD, 0x20);
        self.reg.record_alloc(1, 0x10, 0x40, TURING_CHANNEL_GPFIFO_A, &params).unwrap();
        self.reg.channel_mut(9).unwrap().userd = Some(userd);
    }

    /// Entry `i` of the ring at VA page 0: `dwords` of a push at `va`.
    fn entry(&mut self, i: u64, va: u64, dwords: u64) {
        self.fb.write_u64(0x10_0000 + 8 * i, va | dwords << 42);
    }

    fn put(&mut self, put: u32) {
        self.fb.write(USERD + USERD_GP_PUT, &put.to_le_bytes());
    }

    /// Store `pb` at VA page 8 (guest RAM).
    fn push(&self, pb: &[u32]) {
        let bytes: Vec<u8> = pb.iter().flat_map(|w| w.to_le_bytes()).collect();
        assert!(self.sys.write(0x4000_0000, &bytes[..bytes.len().min(0x8000)]));
    }

    fn ring(&mut self) -> Vec<String> {
        self.reg.doorbell(&mut GpuMem { fb: &mut self.fb, sys: &self.sys }, 9)
    }

    /// One entry with `pb` on a new channel.
    fn run(&mut self, pb: &[u32]) -> String {
        self.restart(Target::Fb(USERD), VA);
        self.push(pb);
        self.entry(0, VA + 0x8000, pb.len() as u64);
        self.put(1);
        self.ring().join("\n")
    }

    fn private_pages_are_untouched(&self) {
        for (b, _) in PRIVATE {
            for o in MARKED {
                let mut page = [0u8; 0x1000];
                assert!(self.fb.read(b + o, &mut page));
                assert!(page.iter().all(|x| *x == 0xA5), "a guest write reached FB {:#x}", b + o);
            }
        }
    }
}

/// An address for a method pair (upper, lower): the mapped pages, a physical address, or any.
fn address(rng: &mut Rng) -> [u32; 2] {
    let a = match rng.below(8) {
        0..=3 => (VA + rng.below(PAGES << 12)) & !3,
        4 => rng.below(FB),
        5 => 0x4000_0000 + rng.below(0x11_0000),
        6 => PRIVATE[rng.below(2) as usize].0 + rng.below(0x8_0000),
        _ => rng.odd_u64(),
    };
    [(a >> 32) as u32, a as u32]
}

/// Methods a driver sends, with parameters it would not.
fn methods(rng: &mut Rng) -> Vec<u32> {
    let s = rng.below(8) as u32;
    let mut v = Vec::new();
    let [hi, lo] = address(rng);
    match rng.below(9) {
        0 => {
            let class = rng.pick(&[TURING_DMA_COPY_A, TURING_DMA_COPY_A, 0xC5C0, 0xC5C0, 0xC597, 0x5080, GP100_UVM_SW, 0]);
            v.extend(inc(s, 0, &[class]));
        }
        // The two host semaphores.
        1 => v.extend(inc(s, 0x10, &[hi, lo, rng.odd_u32(), rng.pick(&[1, 2, 4, 8, 1 << 24 | 2, 3])])),
        2 => {
            let execute = rng.below(8) as u32 | (rng.below(4) as u32) << 24;
            v.extend(inc(s, 0x5C, &[lo, hi, rng.odd_u32(), rng.odd_u32(), execute]));
        }
        // MEM_OP and SET_REFERENCE.
        3 => {
            v.extend(inc(s, 0x28, &[rng.odd_u32(), rng.odd_u32(), lo, (rng.below(32) as u32) << 27 | hi & 0xFF]));
            v.extend(inc(s, 0x50, &[rng.odd_u32()]));
        }
        // A copy or fill.
        4 | 5 => {
            let [shi, slo] = address(rng);
            let small = |rng: &mut Rng| if rng.one_in(4) { rng.odd_u32() } else { rng.below(0x3000) as u32 };
            v.extend(inc(s, 0x400, &[shi, slo, hi, lo, small(rng), small(rng), small(rng), rng.below(9) as u32]));
            v.extend(inc(s, 0x260, &[rng.below(5) as u32, rng.below(5) as u32]));
            let selects = (0..4).map(|k| (rng.below(8) as u32) << (4 * k)).sum::<u32>();
            let components = selects | (rng.below(4) as u32) << 16 | (rng.below(4) as u32) << 20 | (rng.below(4) as u32) << 24;
            v.extend(inc(s, 0x700, &[rng.u32(), rng.u32(), components]));
            let [mhi, mlo] = address(rng);
            v.extend(inc(s, 0x240, &[mhi, mlo, rng.u32()]));
            let launch = if rng.one_in(8) { rng.u32() } else { rng.u32() & 0x000F_FF9F & !(3 << 22) };
            v.extend(inc(s, 0x300, &[launch]));
        }
        // Compute: inline data, its semaphore, the report semaphore, a launch.
        6 => {
            v.extend(inc(s, 0, &[0xC5C0]));
            let (line, count) = (rng.below(70) as u32, rng.below(4) as u32);
            v.extend(inc(s, 0x180, &[line, count, hi, lo, rng.odd_u32()]));
            let [mhi, mlo] = address(rng);
            v.extend(inc(s, 0x1DC, &[mhi, mlo, rng.u32()]));
            v.extend(inc(s, 0x1B0, &[rng.odd_u32() | 1]));
            let data: Vec<u32> = (0..rng.below(60)).map(|_| rng.u32()).collect();
            v.push(3 << 29 | (data.len() as u32) << 16 | s << 13 | 0x1B4 >> 2);
            v.extend(data);
        }
        7 => {
            v.extend(inc(s, 0, &[0xC5C0]));
            v.extend(inc(s, 0x1B00, &[hi, lo, rng.odd_u32(), rng.odd_u32() & !3]));
            v.extend(inc(s, 0x320 + 4 * rng.below(70) as u32, &[rng.u32()]));
        }
        // Any header.
        _ => {
            v.push(rng.odd_u32());
            v.extend((0..rng.below(4)).map(|_| rng.odd_u32()));
        }
    }
    v
}

/// Random rings: entries of any length to any VA, pushes that change between two doorbells,
/// USERDs and GPFIFOs anywhere, sliced transfers.
#[test]
fn random_rings_run_without_a_panic() {
    let mut rng = Rng::new(0x9f1f0);
    let mut g = Guest::new("hostile-rings");
    let (mut ran, mut done) = (0, 0u64);
    for _ in 0..rounds(2_000) {
        let userd = match rng.below(12) {
            0 => Target::Fb(PRIVATE[rng.below(2) as usize].0 + rng.below(0x400) * 0x200),
            1 => Target::Fb(rng.below(1 << 52)),
            2 => Target::Sys(0x4000_0000 + rng.below(0x11_0000)),
            _ => Target::Fb(USERD),
        };
        let gpfifo = if rng.one_in(16) { rng.odd_u64() } else { VA };
        g.restart(userd, gpfifo);
        g.fb.write(USERD, &[0; 0x200]);
        g.reg.ce_slice = std::time::Duration::from_micros(rng.pick(&[0, 0, 4000]));
        let ch = g.reg.channel_mut(9).unwrap();
        ch.deferred_management = rng.one_in(6);
        ch.gpfifo_entries = if rng.one_in(8) { rng.pick(&[0, 1, 7, u32::MAX]) } else { 32 };
        let hold = rng.one_in(3).then(|| [0x1_0000u64].into());
        for _ in 0..1 + rng.below(4) {
            let mut pb: Vec<u32> = (0..1 + rng.below(8)).flat_map(|_| methods(&mut rng)).collect();
            if rng.one_in(4) {
                let at = rng.below(pb.len() as u64) as usize;
                pb[at] = rng.odd_u32();
            }
            g.push(&pb);
            // The next entries of the ring, from where the channel is.
            let get = g.reg.channel(9).unwrap().gp_get;
            let new = 1 + rng.below(4) as u32;
            for i in (0..new).map(|k| ((get + k) % 32) as u64) {
                let dwords = if rng.one_in(8) { rng.below(1 << 21) } else { rng.below(pb.len() as u64 + 2) };
                let va = if rng.one_in(8) { (VA + rng.below(PAGES << 12)) & !3 } else { VA + 0x8000 };
                g.entry(i, va, dwords);
                if rng.one_in(16) {
                    g.fb.write_u64(0x10_0000 + 8 * i, rng.u64());
                }
            }
            let put = if rng.one_in(8) { rng.odd_u32() } else { (get + new) % 32 };
            g.put(put);
            let token = if rng.one_in(16) { rng.odd_u32() } else { 9 };
            let notes = g.reg.doorbell_holding(
                &mut GpuMem { fb: &mut g.fb, sys: &g.sys },
                token,
                &std::collections::BTreeSet::new(),
                hold.clone(),
                &mut |_, _, _| (Vec::new(), None),
            );
            assert!(notes.len() < 200_000, "{}", notes.len());
            ran += 1;
        }
        done += g.reg.channel(9).unwrap().methods_done;
        g.private_pages_are_untouched();
    }
    assert!(done > 3 * ran, "{done} methods in {ran} doorbells: the pushes end too early");
}

/// Every way a push or a USERD names memory: none reaches the device's private pages.
#[test]
fn a_push_writes_no_private_page() {
    let mut g = Guest::new("hostile-private");
    let target = (VA + 16 * 0x1000 + 0x40) as u32;
    let mut i2m = inc(1, 0, &[0xC5C0]);
    i2m.extend(inc(1, 0x180, &[8, 1, 0, target, 0]));
    i2m.extend(inc(1, 0x1B0, &[1]));
    i2m.extend([3 << 29 | 2 << 16 | 1 << 13 | 0x1B4 >> 2, 0x1111, 0x2222]);
    let mut i2m_semaphore = inc(1, 0, &[0xC5C0]);
    i2m_semaphore.extend(inc(1, 0x180, &[4, 1, 0, (VA + 0x9000) as u32, 0]));
    i2m_semaphore.extend(inc(1, 0x1DC, &[0, target, 0x3333]));
    i2m_semaphore.extend(inc(1, 0x1B0, &[1 | 2 << 4 | 1 << 12, 0x4444]));
    let mut report = inc(1, 0, &[0xC5C0]);
    report.extend(inc(1, 0x1B00, &[0, target, 0x5555, 1 << 28]));
    let mut fill = physical_fill(PRIVATE[0].0, 16);
    fill.extend(inc(0, 0x20, &[0]));
    for (what, pb) in [
        ("inline data", i2m),
        ("its semaphore", i2m_semaphore),
        ("a report semaphore", report),
        ("a host semaphore", release(target, 0x6666)),
        ("a fill", fill),
    ] {
        let notes = g.run(&pb);
        assert!(g.reg.channel(9).unwrap().methods_done > 0, "{what}: {notes}");
        g.private_pages_are_untouched();
    }
    // The same pushes reach the guest's own pages.
    let mut own = inc(1, 0, &[0xC5C0]);
    own.extend(inc(1, 0x1B00, &[0, (VA + 0x1040) as u32, 0x5555, 1 << 28]));
    g.run(&own);
    assert_eq!(g.fb.read_u64(0x10_1040), Some(0x5555));
    // A USERD there: neither GPGet nor SET_REFERENCE is stored, and its words are not read.
    for strict in [false, true] {
        g.restart(Target::Fb(PRIVATE[0].0), VA);
        g.reg.channel_mut(9).unwrap().deferred_management = strict;
        g.push(&inc(0, 0x50, &[0x7777]));
        g.entry(0, VA + 0x8000, 2);
        g.ring();
        assert_eq!(g.reg.channel(9).unwrap().methods_done, 0);
        g.private_pages_are_untouched();
    }
}

/// The guest changes the remap components of a sliced transfer between two slices, to
/// elements the progress is no whole number of.
#[test]
fn a_sliced_remap_with_other_components_starts_over() {
    let mut g = Guest::new("hostile-remap");
    g.reg.ce_slice = std::time::Duration::ZERO;
    // 60000 bytes as elements of one byte or of twelve (three components of four), the first
    // component from the source, the second kept.
    let push = |components: u32, elements: u32| {
        let mut pb = inc(0, 0, &[TURING_DMA_COPY_A]);
        pb.extend(inc(0, 0x700, &[0, 0, components]));
        pb.extend(inc(0, 0x260, &[0, 0]));
        pb.extend(inc(0, 0x400, &[0, 0x40_0000, 0, 0x50_0000]));
        pb.extend(inc(0, 0x418, &[elements]));
        pb.extend(inc(0, 0x300, &[2 | 1 << 7 | 1 << 8 | 1 << 10 | 1 << 12 | 1 << 13]));
        pb
    };
    let first = push(0x0000_0000, 60_000);
    let second = push(0x0203_0060, 5_000);
    assert_eq!(first.len(), second.len());
    g.push(&first);
    g.entry(0, VA + 0x8000, first.len() as u64);
    g.put(1);
    g.ring();
    let at = g.reg.channel(9).unwrap().resume.expect("sliced");
    // The rest of the push from the point it waits at: the other components, then the launch.
    let mut changed = vec![0u32; at - 1];
    changed.extend(inc(0, 0x708, &[0x0203_0060]));
    changed.extend(inc(0, 0x418, &[5_000]));
    changed.extend(&second[second.len() - 2..]);
    g.push(&changed);
    g.entry(0, VA + 0x8000, changed.len() as u64);
    for _ in 0..16 {
        g.ring();
        if g.reg.blocked_software_channels().is_empty() {
            break;
        }
    }
    assert!(g.reg.blocked_software_channels().is_empty());
    assert_eq!(g.fb.read_u64(USERD + USERD_GP_GET).unwrap() as u32, 1);
}

/// The longest entry a GPFIFO can name, two million dwords of methods that each leave a note.
#[test]
fn the_longest_push_leaves_a_bounded_trace() {
    let mut g = Guest::new("hostile-long");
    // 8 MiB of VA, every page the FB page 0x110000: PD0 entries 0x81 to 0x84 on one table.
    for k in 0..512u64 {
        g.fb.write_u64(0x15000 + 8 * k, 0x110 << 8 | 1);
    }
    for k in 0x81..0x85u64 {
        g.fb.write_u64(0x13000 + 16 * k + 8, 0x15 << 8 | 0b010);
    }
    // IMMD_DATA_METHOD 0x7C, which the executor does not model.
    let page: Vec<u8> = (0..1024).flat_map(|_| (4u32 << 29 | 0x7C >> 2).to_le_bytes()).collect();
    g.fb.write(0x110_000, &page);
    g.entry(0, VA + 0x20_0000, 0x1F_FFFF);
    g.put(1);
    let notes = g.ring();
    assert_eq!(g.reg.channel(9).unwrap().methods_done, 0x1F_FFFF);
    assert!(notes.len() < 10_000, "{}", notes.len());
}
