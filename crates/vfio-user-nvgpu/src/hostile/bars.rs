// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Accesses of every size and alignment to the regions, and the directly mapped pages with
//! contents no driver writes (super).

use std::fs::File;
use std::os::fd::RawFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::time::Instant;

use vfio_user::{DmaMapFlags, ServerBackend};

use super::{beside, guest_ram, literals, ram_file, rounds, Rng};
use crate::bar0::Bar0;
use crate::bar2area::Settle;
use crate::boot::BootModel;
use crate::device::Device;
use crate::display::chan_page::ChanPage;
use crate::display::fe_page::{FePage, Mode};
use crate::intr_page::IntrPage;
use crate::inv_page::{self, InvPage};
use crate::trace::Trace;
use crate::um_page::{self, UmPage};

const MIB: u64 = 1 << 20;
const BAR0: u64 = 16 * MIB;
/// The guest RAM of the machines here.
const RAM: (u64, u64) = (0x1000_0000, 4 * MIB);

/// The pages the VMM maps into the guest, and the file behind them.
struct Pages {
    intr: Arc<IntrPage>,
    fe: Arc<FePage>,
    inv: Arc<InvPage>,
    um: Arc<UmPage>,
    guest: File,
}

/// The guest's view of a shared page: the same file, opened again.
fn guest_view(fd: RawFd) -> File {
    File::options().read(true).write(true).open(format!("/proc/self/fd/{fd}")).unwrap()
}

impl Pages {
    fn new() -> Self {
        let d = crate::fixture::rtx2070().chip.data();
        let intr = IntrPage::create(
            BAR0,
            d.registers.intr_tree,
            d.identity,
            crate::intr::IntrShared::new(),
            crate::intr_page::Config::default(),
        )
        .unwrap();
        Pages {
            fe: FePage::create_with_mode(&intr, Mode::LegacyTagged, Box::new(|| {})).unwrap(),
            inv: InvPage::create(&intr, inv_page::Layout::of(&d.registers, d.gmmu.fault_buffer_entries).unwrap())
                .unwrap(),
            um: UmPage::create(&intr, um_page::Layout::of(&d.registers).unwrap(), Instant::now()).unwrap(),
            guest: guest_view(intr.raw_fd()),
            intr,
        }
    }

    /// What the reactors do when they look at the pages.
    fn react(&self, d: &std::cell::RefCell<Device>) {
        self.intr.scan();
        self.intr.rearm();
        self.fe.scan();
        inv_page::poll(&self.inv, &|t| d.borrow_mut().invalidate_from_page(t), false);
        um_page::poll(&self.um, &|ask| d.borrow_mut().doorbell_from_page(ask.token()));
        d.borrow_mut().poll_display_kicks();
        d.borrow_mut().display_tick();
        let now = Instant::now();
        self.intr.tick(now);
        self.fe.tick(now);
    }
}

/// A device with the boot model on a reserved layout, a display and noise in its guest RAM.
fn machine(tag: &str, pages: Option<&Pages>, rng: &mut Rng) -> Device {
    let f = crate::fixture::rtx2070();
    let layout = crate::fb::FbLayout::reserved(32 * MIB, 256 * MIB, 0x400_0000, 0x800_0000).unwrap();
    let mut boot = BootModel::new(f.chip, layout, f.identity(256 * MIB));
    boot.ctrl.display = crate::display::Display::from_setup(&crate::display::Setup {
        enabled: true,
        chip: "tu106".into(),
        board: crate::board::Board::load("rtx2070").unwrap().display,
    })
    .unwrap();
    let mut bar0 = Bar0::new(f.chip, vec![0x55, 0xAA, 0x76], None);
    if let Some(p) = pages {
        bar0 = bar0
            .with_intr_page(p.intr.clone())
            .with_fe_page(p.fe.clone())
            .with_inv_page(p.inv.clone())
            .with_um_page(p.um.clone())
            .with_chan_page(ChanPage::create(&p.intr).unwrap())
            .unwrap();
    }
    let mut d = Device::new(f.config(), bar0.with_boot_model(boot), Trace::new(None).unwrap());
    let ram = ram_file(tag, RAM.1);
    for at in (0..RAM.1).step_by(0x1000) {
        ram.write_all_at(&rng.odd_bytes(0x1000), at).unwrap();
    }
    d.dma_map(DmaMapFlags::READ_WRITE, 0, RAM.0, RAM.1, Some(ram)).unwrap();
    d
}

/// An access of 1 to 16 bytes at any offset of a region: the VMM passes on what the guest
/// does within a region.
fn access(d: &mut Device, rng: &mut Rng, region: u32, offset: u64) {
    let mut data = rng.odd_bytes(16);
    let n = rng.pick(&[1usize, 2, 4, 4, 4, 4, 8, 3, 5, 7, 16]);
    if rng.one_in(3) {
        d.region_read(region, offset, &mut data[..n]).unwrap();
        return;
    }
    // Often an address in the guest's RAM, whole or as its page number.
    if rng.one_in(4) {
        let pa = RAM.0 + rng.below(RAM.1);
        let v = if rng.one_in(2) { pa } else { pa >> 12 };
        data[..8].copy_from_slice(&v.to_le_bytes());
    }
    d.region_write(region, offset, &data[..n]).unwrap();
}

/// Offsets of BAR0: the ones the sources name, their neighbours, and any.
fn bar0_offset(rng: &mut Rng, named: &[u64]) -> u64 {
    match rng.below(8) {
        0 => rng.below(BAR0),
        1 => rng.pick(named) + 4 * rng.below(16),
        2 => (rng.pick(named) + rng.below(8)).saturating_sub(4),
        3 => BAR0 - 1 - rng.below(16),
        _ => rng.pick(named),
    }
    .min(BAR0 - 1)
}

fn named_registers() -> Vec<u64> {
    let mut named: Vec<u64> = [4, 5, 6].iter().flat_map(|&n| literals(n)).map(u64::from).collect();
    named.retain(|&r| r < BAR0);
    named
}

fn accesses(tag: &str, seed: u64, pages: Option<&Pages>) {
    let mut rng = Rng::new(seed);
    let named = named_registers();
    let mut d = machine(tag, pages, &mut rng);
    // Every named register once, in order, with and without a value.
    for &r in &named {
        d.region_read(0, r, &mut [0; 4]).unwrap();
        let v = rng.odd_u32();
        d.region_write(0, r, &v.to_le_bytes()).unwrap();
    }
    for i in 0..rounds(30_000) {
        match rng.below(12) {
            0 => {
                let at = rng.below(256 * MIB);
                access(&mut d, &mut rng, 1, at);
            }
            1 => {
                let at = rng.below(32 * MIB);
                access(&mut d, &mut rng, 3, at);
            }
            2 => {
                let at = rng.below(4096);
                access(&mut d, &mut rng, 7, at);
            }
            3 => {
                let (region, at) = (rng.pick(&[2, 4, 5, 6, 8]), rng.below(0x8_0000));
                access(&mut d, &mut rng, region, at);
            }
            _ => {
                let at = bar0_offset(&mut rng, &named);
                access(&mut d, &mut rng, 0, at);
            }
        }
        if i % 5_000 == 4_999 {
            d.reset().unwrap();
        }
    }
}

#[test]
fn accesses_of_any_size_and_alignment_are_served() {
    accesses("bars", 0xba20, None);
}

#[test]
fn accesses_beside_the_mapped_pages_are_served() {
    accesses("bars-paged", 0xba21, Some(&Pages::new()));
}

/// The interrupt, display, invalidate and usermode pages with any contents, then the
/// reactors, with trapped accesses between.
#[test]
fn mapped_pages_with_any_contents_are_taken() {
    let mut rng = Rng::new(0xba22);
    let p = Pages::new();
    let named = named_registers();
    let d = std::cell::RefCell::new(machine("pages", Some(&p), &mut rng));
    let mut areas = p.intr.areas().to_vec();
    areas.extend([p.fe.area(), p.inv.area(), p.um.area(), (crate::display::WIN_USERD, 64 * 0x1000)]);
    for _ in 0..rounds(2_000) {
        for _ in 0..rng.below(6) {
            let (base, len) = rng.pick(&areas);
            if rng.one_in(8) {
                p.guest.write_all_at(&rng.odd_bytes(0x1000), base + rng.below(len >> 12) * 0x1000).unwrap();
            } else {
                let at = base + rng.below(len / 4) * 4;
                p.guest.write_all_at(&rng.odd_u32().to_le_bytes(), at).unwrap();
            }
        }
        for _ in 0..rng.below(4) {
            let at = if rng.one_in(2) {
                let (base, len) = rng.pick(&areas);
                base + rng.below(len)
            } else {
                bar0_offset(&mut rng, &named)
            };
            access(&mut d.borrow_mut(), &mut rng, 0, at);
        }
        p.react(&d);
    }
}

/// The same while another vCPU keeps writing.
#[test]
fn mapped_pages_that_change_during_the_scan_are_taken() {
    let p = Pages::new();
    let d = std::cell::RefCell::new(machine("pages-race", Some(&p), &mut Rng::new(0xba23)));
    let areas = [p.intr.areas()[1], p.fe.area(), p.inv.area(), p.um.area()];
    let vcpu = p.guest.try_clone().unwrap();
    let mut rng = Rng::new(0xba24);
    let write = || {
        let (base, len) = rng.pick(&areas);
        vcpu.write_all_at(&rng.odd_bytes(64), base + rng.below(len / 64) * 64).unwrap();
    };
    beside(write, || {
        for _ in 0..rounds(3_000) {
            p.react(&d);
        }
    });
}

/// The BAR2 memory: the guest writes anything into it, its own page tables included, and the
/// device follows the tables at every flush.
#[test]
fn bar2_memory_with_any_contents_is_followed() {
    for (seed, defer) in [(0xba25, false), (0xba26, true)] {
        let mut rng = Rng::new(seed);
        for _ in 0..rounds(6) {
            let (mut b, _, guest) = crate::boot::tests::memfd_model(defer);
            let ram = guest_ram("bar2", RAM.0, RAM.1);
            // The model's BAR2 tables: PD2, PD1, PD0 and the table of 4 KiB pages.
            let base = 0x400_0000u64;
            let tables = [base + 0x6000, base + 0x7000, base + 0x8000, base + 0x9000];
            let root = b.layout().bar_roots().unwrap().0;
            // BAR2 pages 4 to 7 show the tables, so the guest changes them there.
            for (i, t) in tables.iter().enumerate() {
                b.fb.write_u64(tables[3] + 8 * (4 + i as u64), ((t >> 12) << 8) | 1);
            }
            b.fb.bar2_sync(Some(root), Some(&ram));
            for _ in 0..250 {
                for _ in 0..rng.below(4) {
                    let page = rng.below(0x20);
                    // An entry that names a page of the FB, of guest RAM, or anything.
                    let e = match rng.below(6) {
                        0 => rng.u64(),
                        1 => rng.odd_u64() << 1,
                        2 => ((RAM.0 + rng.below(RAM.1)) >> 12 << 8) | rng.pick(&[0b100, 0b110, 0b101, 0b111]),
                        3 => (rng.pick(&tables) >> 12 << 8) | rng.pick(&[1, 0b010]),
                        _ => ((base + rng.below(0x400_0000)) >> 12 << 8) | rng.pick(&[1, 0b010]),
                    };
                    match rng.below(4) {
                        0 => guest.write(page << 12, &rng.odd_bytes(0x1000)),
                        1 => guest.write((page << 12) + 8 * rng.below(512), &e.to_le_bytes()),
                        _ => guest.write(((4 + rng.below(4)) << 12) + 8 * rng.below(32), &e.to_le_bytes()),
                    }
                }
                let mut data = rng.odd_bytes(16);
                let n = 1 + rng.below(16) as usize;
                let (bar, at, write) = (rng.pick(&[1, 3, 3]), rng.below(0x2_0000 - 16), rng.one_in(2));
                b.bar_access(&ram, bar, at, &mut data[..n], write);
                match rng.below(5) {
                    0 => {
                        b.fb.bar2_sync(Some(root), Some(&ram));
                    }
                    1 => {
                        b.fb.bar2_sync_tables(Some(root), Some(&ram));
                    }
                    2 => {
                        b.settle_deferred_flush(&ram, Settle::Clock);
                    }
                    3 => {
                        let (reg, v) = (b.mmu_invalidate_register(), 1 << 31 | rng.below(8) as u32);
                        b.write32(reg, v, &ram);
                    }
                    _ => {}
                }
                // A table root the walk cannot follow any more is put back now and then.
                if rng.one_in(40) {
                    b.fb.write_u64(root, ((tables[0] >> 12) << 8) | 0b010);
                    b.fb.write_u64(tables[0], ((tables[1] >> 12) << 8) | 0b010);
                    b.fb.write_u64(tables[1], ((tables[2] >> 12) << 8) | 0b010);
                    b.fb.write_u64(tables[2] + 8, ((tables[3] >> 12) << 8) | 0b010);
                }
            }
        }
    }
}
