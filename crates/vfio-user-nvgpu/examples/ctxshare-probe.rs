// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Which context shares the host RM takes for a graphics TSG, without a VM (mirror.rs
//! `host_share`). For each variant of the TSG's and the share's VA space and of the share's
//! flags it makes a TSG, its shares, one channel in each and the engine objects of a D3D12
//! channel, prints every status, and frees all of it. Nothing is scheduled.
//!
//! On 620.85.02 (TU106) the RM makes every share and channel, but takes graphics and compute
//! objects only on the first runqueue in a SYNC subcontext and on the second runqueue in any
//! other; a share SPECIFIED as id 0 is no SYNC one. The TSG's VA space makes no difference.
//!
//! Run: cargo run --release -p vfio-user-nvgpu --example ctxshare-probe

use nvrm_abi::sys;
use vfio_user_nvgpu::hostabi::{self, ChannelAllocParams, CtxShareParams};
use vfio_user_nvgpu::hostmem::HostMemory;
use vfio_user_nvgpu::privilege::Privilege;

const MIB: u64 = 1 << 20;
const VA: u64 = 0x2_0000_0000;
const OBJECTS: [u32; 6] = [0x5080, 0xC5B5, 0xA140, 0x902D, 0xC597, 0xC5C0];

fn as_bytes<T>(p: &mut T) -> &mut [u8] {
    // SAFETY: plain-data RM parameter structs viewed as bytes for the raw escapes.
    unsafe { std::slice::from_raw_parts_mut(p as *mut T as *mut u8, std::mem::size_of::<T>()) }
}

struct Variant {
    name: &'static str,
    tsg_vas: bool,
    /// `(flags, subctxId, channel flags, objects)` per channel; `None` flags: no share.
    #[allow(clippy::type_complexity)]
    channels: &'static [(Option<(u32, u32)>, u32, &'static [u32])],
}

const SYNC: u32 = sys::NV_CTXSHARE_ALLOCATION_FLAGS_SUBCONTEXT_SYNC;
const ASYNC: u32 = sys::NV_CTXSHARE_ALLOCATION_FLAGS_SUBCONTEXT_ASYNC;
const SPEC: u32 = sys::NV_CTXSHARE_ALLOCATION_FLAGS_SUBCONTEXT_SPECIFIED;
const RQ1: u32 = 1 << 4;

fn main() -> anyhow::Result<()> {
    let sel = hostabi::select().map_err(anyhow::Error::msg)?;
    println!("probe: host ABI {} ({})", sel.layouts.describe(), sel.how);
    let mut hm = HostMemory::open(Privilege::none())?;
    let device = hm.device();
    let mut vp = sys::NV_VASPACE_ALLOCATION_PARAMETERS::default();
    let vas = hm.alloc_object(device, sys::FERMI_VASPACE_A, as_bytes(&mut vp), "probe-vas").expect("VA space");
    let userd = hm.alloc_host_userd(0xC46F).expect("USERD");
    let virt = hm.alloc_virtual_fixed(vas, VA, 2 * MIB, None, false).expect("virtual");
    let st = hm.map_dma_fixed(virt, userd.handle(), 0, 4096, VA, 0, false, None, false, false);
    println!("probe: GPFIFO page mapped: status {st:#x}");

    const COMPUTE: &[u32] = &[0xC5C0];
    let variants = [
        Variant { name: "no share", tsg_vas: true, channels: &[(None, 0, &OBJECTS), (None, RQ1, COMPUTE)] },
        Variant { name: "SPECIFIED, TSG with VAS", tsg_vas: true, channels: &[(Some((SPEC, 0)), 0, &OBJECTS), (Some((SPEC, 63)), RQ1, COMPUTE)] },
        Variant { name: "SPECIFIED, TSG without VAS", tsg_vas: false, channels: &[(Some((SPEC, 0)), 0, &OBJECTS), (Some((SPEC, 63)), RQ1, COMPUTE)] },
        Variant { name: "SYNC/ASYNC, TSG with VAS", tsg_vas: true, channels: &[(Some((SYNC, 0)), 0, &OBJECTS), (Some((ASYNC, 0)), RQ1, COMPUTE)] },
        Variant { name: "SYNC/ASYNC, TSG without VAS", tsg_vas: false, channels: &[(Some((SYNC, 0)), 0, &OBJECTS), (Some((ASYNC, 0)), RQ1, COMPUTE)] },
        Variant { name: "3D object first", tsg_vas: true, channels: &[(Some((SYNC, 0)), 0, &[0xC597, 0xC5C0, 0x902D, 0xA140, 0xC5B5])] },
        Variant { name: "compute channel first", tsg_vas: false, channels: &[(Some((ASYNC, 0)), RQ1, COMPUTE), (Some((SYNC, 0)), 0, &OBJECTS)] },
    ];
    for v in &variants {
        println!("probe: --- {}", v.name);
        let mut tp = hostabi::current().tsg_params(if v.tsg_vas { vas } else { 0 }, 1);
        let tsg = match hm.alloc_object(device, sys::KEPLER_CHANNEL_GROUP_A, &mut tp, "probe-tsg") {
            Ok(h) => h,
            Err(st) => {
                println!("probe: TSG: {st:#x}");
                continue;
            }
        };
        for (share, flags, objects) in v.channels {
            let mut cp = ChannelAllocParams::default();
            if let Some((sf, id)) = share {
                let mut p = CtxShareParams { hVASpace: vas, flags: *sf, subctxId: *id, ..Default::default() };
                let r = hm.alloc_object(tsg, sys::FERMI_CONTEXT_SHARE_A, as_bytes(&mut p), "probe-share");
                println!("probe: share flags {sf} id {id}: {r:x?}, id now {}", p.subctxId);
                cp.hContextShare = r.unwrap_or(0);
            }
            cp.flags = 1 << 7 | flags;
            cp.gpFifoOffset = VA;
            cp.gpFifoEntries = 64;
            cp.hUserdMemory[0] = userd.handle();
            cp.engineType = 1;
            let ch = hm.alloc_object(tsg, 0xC46F, as_bytes(&mut cp), "probe-channel");
            println!("probe: channel flags {:#x}: {ch:x?}", cp.flags);
            let Ok(ch) = ch else { continue };
            for class in *objects {
                let r = hm.alloc_engine_object(ch, *class, &[], "probe-engine");
                println!("probe:   class {class:#x}: {}", r.map_or_else(|st| format!("refused {st:#x}"), |_| "ok".into()));
            }
        }
        println!("probe: TSG freed: {:x?}", hm.free_object(tsg));
    }
    println!("probe: end: {:x?} {:x?} {:x?}", hm.free_object(virt), hm.free_host_userd(userd), hm.free_object(vas));
    Ok(())
}
