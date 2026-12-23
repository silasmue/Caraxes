// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The page reader (pageread.rs) against the CPU's BAR1 reads, without a VM: 32 MiB of VRAM
//! with a known content, read in batches of scattered pages. Checks every byte and prints
//! the time per batch.
//!
//! Run: cargo run --release -p vfio-user-nvgpu --example page-read

use std::time::Instant;

use nvrm_abi::nvgpu::nvos32_attr;
use nvrm_abi::sys;
use vfio_user_nvgpu::hostabi;
use vfio_user_nvgpu::hostmem::HostMemory;
use vfio_user_nvgpu::pageread::{CopyReader, PageReader};
use vfio_user_nvgpu::privilege::Privilege;
use vfio_user_nvgpu::ver::common as v;

const LEN: u64 = 32 << 20;
const BASE: u64 = 0x1000_0000;

fn main() -> anyhow::Result<()> {
    let sel = hostabi::select().map_err(anyhow::Error::msg)?;
    println!("page-read: host ABI {} ({})", sel.layouts.describe(), sel.how);
    let mut hm = HostMemory::open(Privilege::none())?;
    let mut p = sys::NV_MEMORY_ALLOCATION_PARAMS {
        owner: u32::from_le_bytes(*b"cara"),
        type_: sys::NVOS32_TYPE_IMAGE,
        flags: sys::NVOS32_ALLOC_FLAGS_PERSISTENT_VIDMEM,
        attr: nvos32_attr::LOCATION.set(sys::NVOS32_ATTR_LOCATION_VIDMEM)
            | nvos32_attr::PHYSICALITY.set(sys::NVOS32_ATTR_PHYSICALITY_CONTIGUOUS)
            | nvos32_attr::PAGE_SIZE.set(sys::NVOS32_ATTR_PAGE_SIZE_HUGE),
        attr2: v::ATTR2_PAGE_SIZE_HUGE_2MB,
        size: LEN,
        ..Default::default()
    };
    // SAFETY: the plain-data parameter block of NV01_MEMORY_LOCAL_USER as bytes.
    let bytes = unsafe {
        std::slice::from_raw_parts_mut((&mut p as *mut sys::NV_MEMORY_ALLOCATION_PARAMS).cast(), std::mem::size_of_val(&p))
    };
    let device = hm.device();
    let vram = hm
        .alloc_object(device, v::NV01_MEMORY_LOCAL_USER, bytes, "page-read-vram")
        .map_err(|st| anyhow::anyhow!("VRAM: {st:#x}"))?;
    let win = hm.map_object(vram, 0, LEN as usize).map_err(|st| anyhow::anyhow!("window: {st:#x}"))?;
    for page in 0..LEN / 4096 {
        let b: Vec<u8> = (0..512u64).flat_map(|i| (page << 32 | i).to_le_bytes()).collect();
        win.write(page * 4096, &b);
    }
    win.flush();
    let (mut r, line) = CopyReader::new(&mut hm, vram, (BASE, LEN), 0xC46F, 0xC5B5).map_err(anyhow::Error::msg)?;
    println!("{line}");
    for n in [1usize, 2, 8, 57, 128, 480, 512] {
        let pages: Vec<u64> = (0..n as u64).map(|i| (i * 1031) % (LEN / 4096)).collect();
        let pas: Vec<u64> = pages.iter().map(|p| BASE + p * 4096).collect();
        let (mut times, mut bad, mut refused) = (Vec::new(), 0usize, 0);
        for _ in 0..500 {
            let t0 = Instant::now();
            let ok = r.read(&pas, &mut |i, b| {
                let w = |k: usize| u64::from_le_bytes(b[k..k + 8].try_into().expect("8 bytes"));
                bad += usize::from((0..512).any(|k| w(8 * k) != pages[i] << 32 | k as u64));
            });
            refused += usize::from(!ok);
            times.push(t0.elapsed().as_micros());
        }
        times.sort_unstable();
        let mut b = [0u8; 4096];
        let t0 = Instant::now();
        for p in &pages {
            win.read(p * 4096, &mut b);
        }
        let cpu = t0.elapsed().as_micros();
        println!(
            "page-read: {n} page(s): engine median {} us, p99 {} us, max {} us, {bad} wrong page(s), {refused} refused; CPU {cpu} us",
            times[times.len() / 2],
            times[times.len() * 99 / 100],
            times[times.len() - 1]
        );
    }
    println!("{}", r.summary());
    println!("{}", r.free(&mut hm));
    drop(win);
    println!("page-read: VRAM freed: {:?}", hm.free_object(vram));
    Ok(())
}
