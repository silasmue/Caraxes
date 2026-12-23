// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Can a graphics channel run on page tables this process writes, with an unmodified host
//! driver and no kernel module?
//!
//! The RM refuses to schedule graphics channels in an `IS_EXTERNALLY_OWNED` VA space
//! (kernel_channel.c `kchannelIsSchedulable_IMPL`). A `SHARED_MANAGEMENT` one (nvos.h) has no
//! such check: the RM manages `[vaBase, vaBase + vaSize)`, maps the context buffers there
//! itself, and `DMA_SET_PAGE_DIRECTORY` moves the root into memory of ours. The split is meant
//! to be per root entry (128 TiB). The guest's addresses and the context buffers both need root
//! entry 0 (GFXP buffers at or above 2^47 lose bit 47, docs/research/gr-preemption-2026-09-29.md),
//! so this probe goes one level further: it points root entry 0 at a PD2 of its own that holds a
//! copy of the RM's entries (one 256 GiB slot) and the probe's.
//!
//! 1. a helper channel on COPY2 (externally owned, as invalidate.rs) for TLB invalidates and for
//!    reading the RM's PD2;
//! 2. the shared VA space, the root handover, the merged PD2;
//! 3. a graphics channel in it with a compute and a 3D object: an inline write and a semaphore
//!    release of each class through the probe's own PTEs;
//! 4. the RM's tables read again: did it change what the probe copied;
//! 5. 16384 single 4 KiB pages mapped by writing the tables, against `RM_MAP_MEMORY_DMA` calls.
//!
//! On 620.85.02 (TU106, 2026-12-23) it passes: 16384 pages in 95 us plus 6 us for the invalidate,
//! 32 us per page through the RM. The RM's window must lie below 2^40 (see `RM_VA`).
//!
//! It allocates 16 MiB of VRAM, needs CAP_SYS_ADMIN (two root handovers, one admin channel) and
//! frees everything. It does nothing without `--go`.
//!
//! Run: own-tables-probe --go   (`sudo setcap cap_sys_admin+p` on the binary first)

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use nvrm_abi::nvgpu::{nvos32_attr, nvos46_flags};
use nvrm_abi::sys;
use vfio_user_nvgpu::hostabi::{self, ChannelAllocParams};
use vfio_user_nvgpu::hostmem::{HostMemory, Window};
use vfio_user_nvgpu::privilege::Privilege;

const MIB: u64 = 1 << 20;
const PAGE: u64 = 4096;
const SIZE: u64 = 16 * MIB;

const GPFIFO_CLASS: u32 = 0xC46F;
const COPY_CLASS: u32 = 0xC5B5;
const COMPUTE_CLASS: u32 = 0xC5C0;
const GRAPHICS_CLASS: u32 = 0xC597;
const ENGINE_GRAPHICS: u32 = 1;
const ENGINE_COPY2: u32 = 0x0B;
const CMD_SET_PAGE_DIRECTORY: u32 = 0x0080_1813;
const CMD_GPFIFO_SCHEDULE: u32 = 0xA06F_0103;
const CMD_GET_WORK_SUBMIT_TOKEN: u32 = 0xC36F_0108;
const SETPD_ALL_CHANNELS: u32 = 1 << 3;
const VAS_SHARED_MANAGEMENT: u32 = 1 << 2;
const VAS_EXTERNALLY_OWNED: u32 = 1 << 3;
const DOORBELL: usize = 0x90;
const USERD_GP_PUT: u64 = 0x8C;
const RING: u32 = 64;

/// The RM's part of the shared VA space: the fourth PD2 entry (256 GiB each), so below 2^40. The
/// context's address loses its upper bits (40 bits remain, inferred): with the context at
/// 2^46 + 0xbe000 FECS read 0xbe000 (host Xid 44, 2026-12-23). The server RM's 512 MiB lie at
/// `RM_VA` + 4 GiB (gpu_vaspace.c `gvaspaceReserveSplitVaSpace_IMPL`).
const RM_VA: u64 = 3 << 38;
const RM_SIZE: u64 = 8 << 30;
/// The probe's ring in the shared VA space: inside [4 GiB, 4.5 GiB), which the server RM keeps
/// for itself in every normal VA space.
const GVA: u64 = 0x1_0020_0000;
/// The bulk maps: where a Linux guest's libraries map.
const BULK_VA: u64 = 0x7F00_0000_0000;
const BULK_PAGES: u64 = 16384;
const RM_PAGES: u64 = 4096;
const RM_COMPARE_VA: u64 = 0x2_0000_0000;

// Offsets in the VRAM object.
const HELPER: u64 = 0; // PD3, PD2, PD1, PD0, PT, then the ring
const SHARED: u64 = 0x10_0000; // the same for the shared VA space
const BULK_PD1: u64 = SHARED + 0x1_0000;
const BULK_PD0: u64 = SHARED + 0x1_1000;
const BULK_PT: u64 = 0x20_0000; // 32 tables of 512 entries
const DATA: u64 = 8 * MIB; // 2048 pages
const DATA_PAGES: u64 = 2048;

// Pages of a tree, from its base.
const PD3: u64 = 0;
const PD2: u64 = 0x1000;
const PD1: u64 = 0x2000;
const PD0: u64 = 0x3000;
const PT: u64 = 0x4000;
const GPFIFO: u64 = 0x5000;
const PUSH: u64 = 0x6000;
const SEM: u64 = 0x7000;
const USERD: u64 = 0x8000;
const OUT: u64 = 0x9000;
/// PT slots of the ring's pages.
const SLOTS: [u64; 4] = [GPFIFO, PUSH, SEM, OUT];
/// The helper's PT slot for a page of the RM's tables.
const RM_TABLE_SLOT: u64 = 8;

fn as_bytes<T>(p: &mut T) -> &mut [u8] {
    // SAFETY: plain-data RM parameter structs viewed as bytes for the raw escapes.
    unsafe { std::slice::from_raw_parts_mut(p as *mut T as *mut u8, std::mem::size_of::<T>()) }
}

fn pde(pa: u64) -> u64 {
    1 << 1 | (pa >> 12) << 8
}

fn pte(pa: u64) -> u64 {
    1 | (pa >> 12) << 8 | 0x06 << 56
}

/// The VIDMEM table a PDE points at.
fn pde_target(e: u64) -> Option<u64> {
    ((e >> 1) & 3 == 1).then_some(((e >> 8) & 0x1FF_FFFF) << 12)
}

fn inc(subch: u32, method: u32, count: u32) -> u32 {
    1 << 29 | count << 16 | subch << 13 | method >> 2
}

fn non_inc(subch: u32, method: u32, count: u32) -> u32 {
    3 << 29 | count << 16 | subch << 13 | method >> 2
}

struct Vram {
    handle: u32,
    pa: u64,
    w: Window,
}

impl Vram {
    fn new(hm: &mut HostMemory) -> Result<Self> {
        let mut p = sys::NV_MEMORY_ALLOCATION_PARAMS::default();
        p.owner = u32::from_le_bytes(*b"cara");
        p.type_ = sys::NVOS32_TYPE_IMAGE;
        p.attr = nvos32_attr::LOCATION.set(sys::NVOS32_ATTR_LOCATION_VIDMEM)
            | nvos32_attr::PHYSICALITY.set(sys::NVOS32_ATTR_PHYSICALITY_CONTIGUOUS)
            | nvos32_attr::PAGE_SIZE.set(sys::NVOS32_ATTR_PAGE_SIZE_HUGE);
        p.attr2 = 1 << 20; // NVOS32_ATTR2_PAGE_SIZE_HUGE_2MB
        p.size = SIZE;
        let device = hm.device();
        let handle = hm
            .alloc_object(device, 0x40, as_bytes(&mut p), "probe-vram")
            .map_err(|st| anyhow!("VRAM: {st:#x}"))?;
        let w = hm.map_object(handle, 0, SIZE as usize).map_err(|st| anyhow!("BAR1 window: {st:#x}"))?;
        w.fill_zero(0, SIZE as usize);
        println!("probe: 16 MiB of VRAM at {:#x}", p.offset);
        Ok(Vram { handle, pa: p.offset, w })
    }

    fn w64(&self, off: u64, v: u64) {
        self.w.write(off, &v.to_le_bytes());
    }

    fn r64(&self, off: u64) -> u64 {
        let mut b = [0; 8];
        self.w.read(off, &mut b);
        u64::from_le_bytes(b)
    }

    fn r32(&self, off: u64) -> u32 {
        let mut b = [0; 4];
        self.w.read(off, &mut b);
        u32::from_le_bytes(b)
    }

    /// Point `va` at the ring of the tree at `base`: PD2 to PT, not the root entry.
    fn build(&self, base: u64, va: u64) {
        self.w64(base + PD2 + 8 * ((va >> 38) & 0x1FF), pde(self.pa + base + PD1));
        self.w64(base + PD1 + 8 * ((va >> 29) & 0x1FF), pde(self.pa + base + PD0));
        self.w64(base + PD0 + 16 * ((va >> 21) & 0xFF) + 8, pde(self.pa + base + PT));
        for (i, page) in SLOTS.iter().enumerate() {
            self.w64(base + PT + 8 * i as u64, pte(self.pa + base + page));
        }
        self.w.flush();
    }
}

/// A channel whose ring pages lie at `base` in the VRAM object and at `va` in its VA space.
struct Channel {
    base: u64,
    va: u64,
    handle: u32,
    tsg: u32,
    token: u32,
    put: u32,
    seq: u32,
}

impl Channel {
    fn new(hm: &mut HostMemory, v: &Vram, vas: u32, engine: u32, base: u64, va: u64, admin: bool) -> Result<Self> {
        let device = hm.device();
        let mut tp = hostabi::current().tsg_params(vas, engine);
        let tsg = hm
            .alloc_object(device, sys::KEPLER_CHANNEL_GROUP_A, &mut tp, "probe-tsg")
            .map_err(|st| anyhow!("TSG: {st:#x}"))?;
        let mut cp = ChannelAllocParams::default();
        cp.gpFifoOffset = va;
        cp.gpFifoEntries = RING;
        cp.hUserdMemory[0] = v.handle;
        cp.userdOffset[0] = base + USERD;
        let r = if admin {
            hm.alloc_object_admin(tsg, GPFIFO_CLASS, as_bytes(&mut cp), "probe-channel")
        } else {
            hm.alloc_object(tsg, GPFIFO_CLASS, as_bytes(&mut cp), "probe-channel")
        };
        let handle = r.map_err(|st| anyhow!("channel: {st:#x}"))?;
        Ok(Channel { base, va, handle, tsg, token: 0, put: 0, seq: 0 })
    }

    fn schedule(&mut self, hm: &HostMemory) -> Result<()> {
        let st = hm.control(self.handle, CMD_GPFIFO_SCHEDULE, &mut [1, 0, 0]);
        ensure!(st == 0, "GPFIFO_SCHEDULE: {st:#x}");
        let mut tok = [0; 4];
        let st = hm.control(self.handle, CMD_GET_WORK_SUBMIT_TOKEN, &mut tok);
        ensure!(st == 0, "GET_WORK_SUBMIT_TOKEN: {st:#x}");
        self.token = u32::from_le_bytes(tok);
        Ok(())
    }

    /// The semaphore's address in the channel's VA space, and the payload of the next push.
    fn next(&mut self) -> (u64, u32) {
        self.seq += 1;
        (self.va + 2 * PAGE, self.seq)
    }

    /// Submit `words`, which release `self.seq`, and wait for it.
    fn run(&mut self, v: &Vram, ring: &dyn Fn(u32), words: &[u32]) -> Result<Duration> {
        assert!(words.len() <= 128);
        let slot = u64::from(self.put % 8) * 512;
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        v.w.write(self.base + PUSH + slot, &bytes);
        let at = self.va + PAGE + slot;
        let entry = at & 0xFF_FFFF_FFFC | (words.len() as u64) << 42;
        v.w64(self.base + GPFIFO + 8 * u64::from(self.put % RING), entry);
        self.put = (self.put + 1) % RING;
        v.w.write(self.base + USERD + USERD_GP_PUT, &self.put.to_le_bytes());
        v.w.flush();
        let t = Instant::now();
        ring(self.token);
        while v.r32(self.base + SEM) != self.seq {
            if t.elapsed() > Duration::from_millis(500) {
                bail!("push {} not done in 500 ms (semaphore {})", self.seq, v.r32(self.base + SEM));
            }
        }
        Ok(t.elapsed())
    }
}

fn host_release(sem: u64, payload: u32) -> [u32; 6] {
    [inc(0, 0x5C, 5), sem as u32, (sem >> 32) as u32, payload, 0, 1]
}

/// Every TLB entry of the VA space rooted at `pdb` (invalidate.rs).
fn invalidate(ch: &mut Channel, v: &Vram, ring: &dyn Fn(u32), pdb: u64) -> Result<Duration> {
    let (sem, seq) = ch.next();
    let pdb = pdb >> 12;
    let mut p = vec![inc(0, 0x28, 4), 1 << 11, 0, (pdb as u32) << 12 | 1 << 5, 9 << 27 | (pdb >> 20) as u32 & 0x7FF_FFFF];
    p.extend(host_release(sem, seq));
    ch.run(v, ring, &p).context("TLB invalidate")
}

/// Read the page of VRAM at `pa` (a table of the RM's) through the helper's copy engine.
fn read_rm_table(ch: &mut Channel, v: &Vram, ring: &dyn Fn(u32), pa: u64) -> Result<[u64; 512]> {
    v.w64(HELPER + PT + 8 * RM_TABLE_SLOT, pte(pa));
    invalidate(ch, v, ring, v.pa + HELPER + PD3)?;
    let (src, dst) = (ch.va + RM_TABLE_SLOT * PAGE, ch.va + 3 * PAGE);
    let (sem, seq) = ch.next();
    let mut p = vec![
        inc(0, 0, 1),
        COPY_CLASS,
        inc(0, 0x400, 4),
        (src >> 32) as u32,
        src as u32,
        (dst >> 32) as u32,
        dst as u32,
        inc(0, 0x418, 2),
        PAGE as u32,
        1,
        inc(0, 0x300, 1),
        2 | 1 << 2 | 1 << 7 | 1 << 8, // non-pipelined, flush, pitch to pitch, virtual
        inc(0, 0x78, 1),
        1,
    ];
    p.extend(host_release(sem, seq));
    ch.run(v, ring, &p).context("copy of an RM table")?;
    let mut b = [0u8; PAGE as usize];
    v.w.read(HELPER + OUT, &mut b);
    let mut t = [0; 512];
    for (e, c) in t.iter_mut().zip(b.chunks_exact(8)) {
        *e = u64::from_le_bytes(c.try_into().expect("8 bytes"));
    }
    Ok(t)
}

/// Compute inline writes of `(va, value)`, then a compute semaphore release.
fn compute_writes(ch: &mut Channel, v: &Vram, ring: &dyn Fn(u32), writes: &[(u64, u32)]) -> Result<Duration> {
    let (sem, seq) = ch.next();
    let mut p = vec![inc(1, 0, 1), COMPUTE_CLASS];
    for &(va, value) in writes {
        // LINE_LENGTH_IN, LINE_COUNT, OFFSET_OUT_UPPER, OFFSET_OUT; LAUNCH_DMA pitch, flush.
        p.extend([inc(1, 0x180, 4), 4, 1, (va >> 32) as u32, va as u32]);
        p.extend([inc(1, 0x1B0, 1), 1 | 1 << 4, non_inc(1, 0x1B4, 1), value]);
    }
    p.extend([inc(1, 0x1B00, 4), (sem >> 32) as u32, sem as u32, seq, 1 << 28]);
    ch.run(v, ring, &p).context("compute push")
}

fn graphics_release(ch: &mut Channel, v: &Vram, ring: &dyn Fn(u32)) -> Result<Duration> {
    let (sem, seq) = ch.next();
    let d = 1 << 28 | 0xF << 12 | 1 << 4; // one word, after all stages and their writes
    ch.run(v, ring, &[inc(0, 0, 1), GRAPHICS_CLASS, inc(0, 0x1B00, 4), (sem >> 32) as u32, sem as u32, seq, d])
        .context("3D push")
}

fn vaspace(hm: &mut HostMemory, flags: u32, base: u64, size: u64) -> Result<(u32, u64, u64)> {
    let mut vp = sys::NV_VASPACE_ALLOCATION_PARAMETERS::default();
    vp.flags = flags;
    vp.vaBase = base;
    vp.vaSize = size;
    vp.bigPageSize = 64 * 1024;
    let device = hm.device();
    let h = hm
        .alloc_object(device, sys::FERMI_VASPACE_A, as_bytes(&mut vp), "probe-vaspace")
        .map_err(|st| anyhow!("VA space with flags {flags:#x}: {st:#x}"))?;
    Ok((h, vp.vaBase, vp.vaSize))
}

fn set_root(hm: &HostMemory, vas: u32, pa: u64, entries: u32) -> Result<()> {
    let mut sp = [0u8; 32];
    sp[0..8].copy_from_slice(&pa.to_le_bytes());
    sp[8..12].copy_from_slice(&entries.to_le_bytes());
    sp[12..16].copy_from_slice(&SETPD_ALL_CHANNELS.to_le_bytes());
    sp[16..20].copy_from_slice(&vas.to_le_bytes());
    sp[24..28].copy_from_slice(&1u32.to_le_bytes());
    let st = hm.control_admin(hm.device(), CMD_SET_PAGE_DIRECTORY, &mut sp)?;
    ensure!(st == 0, "SET_PAGE_DIRECTORY: {st:#x}");
    Ok(())
}

fn data_page(i: u64, round: u64) -> u64 {
    DATA + (i * 7 + round) % DATA_PAGES * PAGE
}

fn median(mut t: Vec<Duration>) -> f64 {
    t.sort();
    t[t.len() / 2].as_nanos() as f64 / 1000.0
}

fn probe(hm: &mut HostMemory, v: &Vram, restore: &mut Option<u64>) -> Result<()> {
    let (_, bell) = hm.map_doorbell()?;
    let ring = |token: u32| bell.write_u32(DOORBELL, token);
    let ring: &dyn Fn(u32) = &ring;

    // 1. The helper.
    let hva = 0x20_0000;
    v.build(HELPER, hva);
    v.w64(HELPER + PD3, pde(v.pa + HELPER + PD2));
    v.w.flush();
    let (hvas, ..) = vaspace(hm, VAS_EXTERNALLY_OWNED, 0, 1 << 40)?;
    set_root(hm, hvas, v.pa + HELPER + PD3, 1)?;
    let mut helper = Channel::new(hm, v, hvas, ENGINE_COPY2, HELPER, hva, true)?;
    let mut ce = [0u8; 8];
    ce[0] = 1;
    ce[4] = ENGINE_COPY2 as u8;
    hm.alloc_object(helper.handle, COPY_CLASS, &mut ce, "probe-ce").map_err(|st| anyhow!("copy object: {st:#x}"))?;
    helper.schedule(hm)?;
    println!("probe: 1. helper channel runs: TLB invalidate in {:?}", invalidate(&mut helper, v, ring, v.pa + HELPER)?);

    // 2. The shared VA space, its root in our memory, and the merged PD2.
    let (vas, base, size) = vaspace(hm, VAS_SHARED_MANAGEMENT, RM_VA, RM_SIZE)?;
    println!("probe: 2. SHARED_MANAGEMENT VA space: the RM has {base:#x} (+{size:#x})");
    let root = v.pa + SHARED + PD3;
    set_root(hm, vas, root, 4)?;
    let theirs = v.r64(SHARED + PD3);
    let rm_pd2 = pde_target(theirs).with_context(|| format!("the RM's root entry 0 is {theirs:#x}, no VIDMEM table"))?;
    *restore = Some(theirs);
    let before = read_rm_table(&mut helper, v, ring, rm_pd2)?;
    let used: Vec<_> = before.iter().enumerate().filter(|(_, e)| **e != 0).map(|(i, e)| format!("[{i}]={e:#x}")).collect();
    println!("probe:    root handed over; the RM's PD2 is at {rm_pd2:#x}, entries {}", used.join(" "));
    let ours = [(GVA >> 38) as usize, (BULK_VA >> 38) as usize];
    ensure!(ours.iter().all(|&i| before[i] == 0), "the RM uses one of the probe's PD2 entries");
    let bytes: Vec<u8> = before.iter().flat_map(|e| e.to_le_bytes()).collect();
    v.w.write(SHARED + PD2, &bytes);
    v.build(SHARED, GVA);
    v.w64(SHARED + PD2 + 8 * (BULK_VA >> 38), pde(v.pa + BULK_PD1));
    v.w64(BULK_PD1 + 8 * ((BULK_VA >> 29) & 0x1FF), pde(v.pa + BULK_PD0));
    for t in 0..BULK_PAGES / 512 {
        v.w64(BULK_PD0 + 16 * t + 8, pde(v.pa + BULK_PT + t * PAGE));
    }
    let merged = pde(v.pa + SHARED + PD2);
    v.w64(SHARED + PD3, merged);
    v.w.flush();
    invalidate(&mut helper, v, ring, root)?;
    println!("probe:    root entry 0 points at the merged PD2");

    // 3. The graphics channel.
    let mut gr = Channel::new(hm, v, vas, ENGINE_GRAPHICS, SHARED, GVA, false)?;
    for class in [COMPUTE_CLASS, GRAPHICS_CLASS] {
        hm.alloc_engine_object(gr.handle, class, &[], "probe-engine").map_err(|st| anyhow!("class {class:#x}: {st:#x}"))?;
    }
    let now = v.r64(SHARED + PD3);
    println!("probe: 3. graphics channel with compute and 3D objects; root entry 0 {}", if now == merged { "unchanged" } else { "REWRITTEN by the RM" });
    if now != merged {
        ensure!(now == theirs, "root entry 0 is {now:#x}: neither the RM's old table nor ours");
        v.w64(SHARED + PD3, merged);
        v.w.flush();
    }
    invalidate(&mut helper, v, ring, root)?;
    gr.schedule(hm)?;
    let t = compute_writes(&mut gr, v, ring, &[(GVA + 3 * PAGE, 0xCA7A_0001)])?;
    let got = v.r32(SHARED + OUT);
    ensure!(got == 0xCA7A_0001, "the compute class wrote {got:#x}");
    println!("probe:    compute: inline write and semaphore through our PTEs in {t:?} (first use of the context)");
    println!("probe:    3D: semaphore through our PTEs in {:?}", graphics_release(&mut gr, v, ring)?);
    println!("probe:    compute again: {:?}", compute_writes(&mut gr, v, ring, &[(GVA + 3 * PAGE, 2)])?);

    // 4. What the RM did to its tables meanwhile.
    let after = read_rm_table(&mut helper, v, ring, rm_pd2)?;
    let changed = before.iter().zip(&after).filter(|(a, b)| a != b).count();
    println!("probe: 4. the RM changed {changed} entries of its PD2 while it built the context");

    // 5. Many small pages.
    let (mut write, mut flush) = (Vec::new(), Vec::new());
    for round in 0..9 {
        let t = Instant::now();
        let table: Vec<u8> = (0..BULK_PAGES).flat_map(|i| pte(v.pa + data_page(i, round)).to_le_bytes()).collect();
        v.w.write(BULK_PT, &table);
        v.w.flush();
        write.push(t.elapsed());
        flush.push(invalidate(&mut helper, v, ring, root)?);
        let probes = [0, BULK_PAGES / 2 + 1, BULK_PAGES - 1].map(|i| (i, 0xB000_0000 | (round as u32) << 20 | i as u32));
        compute_writes(&mut gr, v, ring, &probes.map(|(i, x)| (BULK_VA + i * PAGE, x)))?;
        for (i, x) in probes {
            let got = v.r32(data_page(i, round));
            ensure!(got == x, "round {round}: page {i} got {got:#x}, not {x:#x}: a stale translation");
        }
    }
    let (w, f) = (median(write), median(flush));
    println!("probe: 5. {BULK_PAGES} pages, our tables: {w:.0} us to write, {f:.0} us to invalidate; 9 remaps, every one seen by the GPU");

    let (nvas, ..) = vaspace(hm, 0, 0, 1 << 47)?;
    let mut objects = Vec::new();
    for r in 0..RM_PAGES / 512 {
        let va = RM_COMPARE_VA + r * 2 * MIB;
        objects.push(hm.alloc_virtual_fixed(nvas, va, 2 * MIB, None, false).map_err(|st| anyhow!("virtual object: {st:#x}"))?);
    }
    let t = Instant::now();
    for i in 0..RM_PAGES {
        let st = hm.map_dma_fixed(objects[(i / 512) as usize], v.handle, data_page(i, 0), PAGE, RM_COMPARE_VA + i * PAGE, nvos46_flags::PAGE_SIZE_4KB, false, None, true, false);
        ensure!(st == 0, "RM map {i}: {st:#x}");
    }
    let st = hm.invalidate_vas(nvas);
    ensure!(st == 0, "RM invalidate: {st:#x}");
    let us = t.elapsed().as_micros() as f64;
    println!(
        "probe:    {RM_PAGES} pages, RM calls: {us:.0} us, {:.1} us each; {BULK_PAGES} would take {:.0} us, {:.0} times ours",
        us / RM_PAGES as f64,
        us / RM_PAGES as f64 * BULK_PAGES as f64,
        us / RM_PAGES as f64 * BULK_PAGES as f64 / (w + f)
    );
    // The channels first: nothing may run while the tables go.
    for ch in [&gr, &helper] {
        for h in [ch.handle, ch.tsg] {
            hm.free_object(h).map_err(|st| anyhow!("free {h:#x}: {st:#x}"))?;
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    if !std::env::args().any(|a| a == "--go") {
        bail!("this runs on the host's GPU; pass --go");
    }
    let privilege = Privilege::init(true)?;
    let sel = hostabi::select().map_err(anyhow::Error::msg)?;
    println!("probe: host ABI {} ({})", sel.layouts.describe(), sel.how);
    let mut hm = HostMemory::open(privilege)?;
    let v = Vram::new(&mut hm)?;
    let mut restore = None;
    let r = probe(&mut hm, &v, &mut restore);
    match &r {
        Ok(()) => println!("probe: result: PASS"),
        Err(e) => println!("probe: result: FAIL: {e:#}"),
    }
    // The RM copies root entry 0 back when the VA space goes: give it its own table again.
    if let Some(e) = restore {
        v.w64(SHARED + PD3, e);
        v.w.flush();
    }
    drop(v);
    for l in hm.shutdown() {
        println!("probe: teardown: {l}");
    }
    r
}
