// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>

use super::*;

// uvm_pte_batch_flush_ptes_memset and uvm_hal_turing_ce_memset_8.
// After four consecutive entries the driver switches to an inline copy.
fn pte(dst: u32, bits: u64) -> Vec<u32> {
    let mut pb = inc(0, 0x700, &[bits as u32, (bits >> 32) as u32, 0x0103_0054]);
    pb.extend(inc(0, 0x264, &[0]));
    pb.extend(inc(0, 0x408, &[0, dst]));
    pb.extend(inc(0, 0x418, &[1]));
    pb.extend(inc(0, 0x300, &[0x2581]));
    pb
}

#[test]
#[ignore = "timing, run alone with --release --ignored --nocapture"]
fn uvm_batch_cost() {
    crate::guestlog::set_notes(false);
    let mut writes = Vec::new();
    for i in 0..12 {
        writes.extend(pte(0x14100 + (i + i / 4) * 8, 0x30001 + i as u64 * 256));
    }
    let mut copies = Vec::new();
    for i in 0..2 {
        copies.extend(inc(0, 0x264, &[0]));
        copies.extend(inc(
            0,
            0x400,
            &[0, 0x1000_8800 + i * 64, 0, 0x14200 + i * 64],
        ));
        copies.extend(inc(0, 0x418, &[64]));
        copies.extend(inc(0, 0x300, &[0x2181]));
    }
    let inv = memop_invalidate(Some(0x10000));
    let batch = [
        writes.clone(),
        copies.clone(),
        inv.clone(),
        release(0x1000_9000, 1),
    ]
    .concat();
    let classes = classes();
    for (name, pb, units) in [
        ("pte", writes, 12),
        ("copy", copies, 2),
        ("invalidate", inv, 1),
        ("batch", batch, 1),
    ] {
        let (mut fb, sys, path, mut reg) = software_fixture("uvm-cost", &pb);
        for k in 0..16u64 {
            assert!(sys.write(0x4000_0800 + k * 8, &(0x40001 + k * 256).to_le_bytes()));
        }
        let root = Target::Fb(0x10000);
        fb.walk_update(Some(&sys), root, 1024);
        let ch = reg.channel_mut(9).unwrap();
        let mut times = Vec::new();
        for _ in 0..11 {
            let start = std::time::Instant::now();
            for _ in 0..5000 {
                let (_, stop) = Registry::segment(
                    ch,
                    &mut GpuMem {
                        fb: &mut fb,
                        sys: &sys,
                    },
                    root,
                    0x1000_8000,
                    pb.len(),
                    &|| 0,
                    &classes,
                    None,
                    false,
                )
                .unwrap();
                assert!(matches!(stop, Stop::End));
                ch.tlb_invalidates.clear();
                if matches!(name, "invalidate" | "batch") {
                    fb.walk_update(Some(&sys), root, 1024);
                }
            }
            times.push(start.elapsed().as_secs_f64() * 1e6 / (5000 * units) as f64);
        }
        times.sort_by(f64::total_cmp);
        println!(
            "{name} us median {:.3} range {:.3}..{:.3}",
            times[5], times[0], times[10]
        );
        std::fs::remove_file(path).unwrap();
    }
    crate::guestlog::set_notes(true);
}

#[test]
fn a_run_keeps_the_last_constants_and_stops_before_an_invalidate() {
    let mut pb = Vec::new();
    for i in 0..4 {
        let mut fill = pte(0x14100 + i * 8, 0x1234_5678_0000_0001 + i as u64);
        if i == 2 {
            fill[12] |= 1 << 26;
        }
        pb.extend(fill);
    }
    pb.extend(memop_invalidate(Some(0x10000)));
    pb.extend(release(0x1000_9000, 7));
    pb.extend(inc(0, 0x408, &[0, 0x14120]));
    pb.extend(inc(0, 0x300, &[0x2581]));
    let (mut fb, sys, path, mut reg) = software_fixture("uvm-run", &pb);
    let mut seen = false;
    reg.doorbell_holding(
        &mut GpuMem {
            fb: &mut fb,
            sys: &sys,
        },
        9,
        &Default::default(),
        Some(std::collections::BTreeSet::from([0x10000])),
        &mut |_, mem, _| {
            for i in 0..4 {
                assert_eq!(
                    mem.fb.read_u64(0x14100 + i * 8),
                    Some(0x1234_5678_0000_0001 + i)
                );
            }
            assert_eq!(mem.sys.read_u32(0x4000_1000), Some(0));
            assert_eq!(mem.fb.read_u64(0x14120), Some(0));
            seen = true;
            (Vec::new(), None)
        },
    );
    assert!(seen);
    assert_eq!(sys.read_u32(0x4000_1000), Some(7));
    assert_eq!(fb.read_u64(0x14120), Some(0x1234_5678_0000_0004));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_refused_second_fill_keeps_only_the_prefix() {
    let pb = [
        pte(0x301000, 42),
        pte(0x301008, 43),
        release(0x1000_9000, 7),
    ]
    .concat();
    let (mut fb, sys, path, mut reg) = software_fixture("uvm-prefix", &pb);
    reg.software_fb_range = Some((0, 0x301008));
    reg.doorbell(
        &mut GpuMem {
            fb: &mut fb,
            sys: &sys,
        },
        9,
    );
    assert_eq!(fb.read_u64(0x301000), Some(42));
    assert_eq!(fb.read_u64(0x301008), Some(0));
    assert_eq!(sys.read_u32(0x4000_1000), Some(0));
    assert!(reg.channel(9).unwrap().software_failed);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn only_complete_plain_fill_packets_are_combined() {
    let pb = pte(0x301000, 123);
    let (mut fb, sys, path, mut reg) = software_fixture("uvm-packet", &pb);
    let mut mem = GpuMem {
        fb: &mut fb,
        sys: &sys,
    };
    let ch = reg.channel_mut(9).unwrap();
    let classes = classes();
    let mut run = |words: &[u32]| {
        Registry::pte_fills(ch, &mut mem, words, &classes, &mut Vec::new()).unwrap()
    };
    for i in [0, 3, 4, 5, 6, 9, 10, 11, 12] {
        let mut bad = pb.clone();
        bad[i] ^= 4;
        assert_eq!(run(&bad), 0);
    }
    assert_eq!(run(&pb[..12]), 0);
    assert_eq!(run(&[pb, pte(0x301008, 456)].concat()), 26);
    assert_eq!(ch.methods_done, 16);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_dropped_post_counts_the_failed_launch_and_leaves_its_registers() {
    use crate::fb::{FbStore, VramStats};
    #[derive(Default)]
    struct DropPost(u64);
    impl FbStore for DropPost {
        fn read(&self, _: u64, buf: &mut [u8]) {
            buf.fill(0);
        }
        fn write(&mut self, _: u64, _: &[u8]) {
            self.0 += 1;
        }
        fn vram_stats(&self) -> Option<VramStats> {
            Some(VramStats {
                failed: self.0,
                ..Default::default()
            })
        }
        fn window_ready(&self, _: u64, _: usize) -> bool {
            false
        }
    }
    let pb = [pte(0x301000, 42), pte(0x301008, 43)].concat();
    let (fb, sys, path, mut reg) = software_fixture("uvm-drop", &pb);
    let mut fb = fb.with_store(Box::<DropPost>::default());
    let mut mem = GpuMem {
        fb: &mut fb,
        sys: &sys,
    };
    let ch = reg.channel_mut(9).unwrap();
    let mut run =
        |words: &[u32]| Registry::pte_fills(ch, &mut mem, words, &classes(), &mut Vec::new());
    assert_eq!(run(&pb).unwrap(), 0);
    assert!(run(&pb[..13]).is_err());
    assert_eq!(ch.methods_done, 8);
    assert_eq!(ch.ce.remap_const_a, 42);
    assert_eq!(ch.ce.offset_out, (0, 0x301000));
    assert!(ch.software_failed);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn resumed_fills_patch_the_walk_and_do_not_repeat_the_prefix() {
    let mut pb = pte(0x301000, 42);
    pb.extend(inc(0, 0x5C, &[0x1000_B000, 0, 1, 0, 3]));
    for i in 0..4 {
        pb.extend(pte(0x14100 + i * 8, 0x30001 + u64::from(i) * 256));
    }
    let (mut fb, sys, path, mut reg) = software_fixture("uvm-resume", &pb);
    let root = Target::Fb(0x10000);
    fb.walk_update(Some(&sys), root, 1024);
    for i in 0..4 {
        assert_eq!(fb.watched_dword(0x14100 + i * 8), Some(0));
    }
    reg.doorbell(
        &mut GpuMem {
            fb: &mut fb,
            sys: &sys,
        },
        9,
    );
    assert_eq!(fb.read_u64(0x301000), Some(42));
    assert_eq!(fb.read_u64(0x14100), Some(0));
    assert!(fb.write_u64(0x301000, 99));
    assert!(sys.write(0x4000_3000, &1u32.to_le_bytes()));
    reg.doorbell(
        &mut GpuMem {
            fb: &mut fb,
            sys: &sys,
        },
        9,
    );
    assert_eq!(fb.read_u64(0x301000), Some(99));
    let update = fb.walk_update(Some(&sys), root, 1024);
    assert_eq!(update.dirty_pages, 1);
    for i in 0..4 {
        assert_eq!(
            fb.watched_dword(0x14100 + i * 8),
            Some(0x30001 + i as u32 * 256)
        );
        assert_eq!(
            fb.with_walk(root, |w| w
                .leaves()
                .any(|&(va, t, _, _)| va == 0x1002_0000 + i * 4096
                    && t == Target::Fb(0x300000 + i * 4096))),
            Some(true)
        );
    }
    std::fs::remove_file(path).unwrap();
}
