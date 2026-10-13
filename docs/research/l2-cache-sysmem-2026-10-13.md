<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# L2 cache and guest system memory (2026-10-13)

Lead: Fire Strike in the Windows guest runs at a quarter of native, and the host maps every guest-RAM page volatile, so the card's L2 cache is bypassed for all guest system memory. Question: does the guest ask for cacheable system memory? Code lines are of this branch under `crates/vfio-user-nvgpu/src`; `RM` = the 615.71.09 open tree under `src/nvidia`; `T` = the firmware's control table (`/mnt/vmstore/caraxes/re/gsp/controls-615.71.09-named.tsv`).

## Facts

### What the host does today

- Guest RAM is registered without `NVOS02_FLAGS_GPU_CACHEABLE` (18:18): `hostmem.rs` `os_descriptor`. RM then marks the memory `NV_MEMORY_UNCACHED` [RM arch/nvalloc/unix/src/osmemdesc.c:808; nvos.h:207-209].
- A system-memory mapping takes its volatile bit from the memory unless the map says otherwise [RM src/kernel/gpu/mem_mgr/arch/maxwell/virt_mem_allocator_gm107.c:271-291, 1390-1408]. `map_dma_fixed` sets no `NVOS46_FLAGS_GPU_CACHEABLE` (18:17), so every guest-RAM leaf is volatile on the host.
- The guest PTE's volatile (3:3) and read-only (6:6) bits are not kept: `ptcache.rs` `leaf`.

### What the open RM says

- Volatile: "GPU reads/writes memory on every access to the page", "not the same as caching, and is ignored for some apertures on some chips" [RM inc/libraries/mmu/gmmu_fmt.h:566-574]. `DMA_GET_PTE_INFO` reports GPU_CACHED as not volatile [RM src/kernel/gpu/mmu/kern_gmmu.c:2632-2633]. What the bit does inside Turing's memory system is not in the open tree.
- Defaults of a native driver:
  - video memory: cached, always, no maintenance owed [RM src/kernel/mem_mgr/video_mem.c:912-924; virt_mem_allocator_gm107.c:289-290];
  - system memory: uncached. "GPU caching is different from the expected default memory model since it is not coherent. Clients must understand this and handle any coherency requirements explicitly" [RM src/kernel/mem_mgr/mem.c:1179-1198; src/kernel/gpu/mem_mgr/arch/maxwell/mem_mgr_gm107.c:412-425; nvos.h:1115-1128];
  - UVM maps CPU-resident pages volatile unless the platform is fully coherent; its switch to cache them is "experimental" and "may cause correctness issues" [kernel-open/nvidia-uvm/uvm_va_block.c:74-90, 128-151].
- Who sets it: the allocation (`NVOS32_ATTR2_GPU_CACHEABLE` 3:2, `NVOS02_FLAGS_GPU_CACHEABLE`), or one mapping, in both directions, over any memory (`NVOS46_FLAGS_GPU_CACHEABLE` 18:17, YES clears the volatile bit, NO sets it) [nvos.h:1124-1128, 2104-2113; virt_mem_allocator_gm107.c:1394-1408]. So honouring a guest's bit per leaf needs no second descriptor and no re-registration.
- The L2 is a write-back cache for system memory: FLUSH_DIRTY writes dirty lines back, and an invalidate is promoted to write-back plus invalidate [RM src/kernel/gpu/mem_sys/arch/maxwell/kern_mem_sys_gm200.c:33-37, 83-112; Turing uses `kmemsysCacheOp_GM200`, generated/g_kern_mem_sys_nvoc.c:402-420].
- What a client owes for cacheable system memory:
  - an invalidate after a CPU write, before the GPU reads;
  - a write-back after a GPU write, before the CPU reads;
  - both before the pages leave the mapping. On a desktop chip RM does neither at an unmap nor at the free of the memory: `kmemsysNeedInvalidateGpuCacheOnUnmap` is false except on T194 [RM generated/g_kern_mem_sys_nvoc.h:1326-1328], `bInvalidateL2OnFree` is set only on that path [virt_mem_allocator_gm107.c:2829-2837; src/kernel/gpu/mem_mgr/mem_desc.c:1466-1469], and an OS descriptor is unpinned without a cache operation [osmemdesc.c:1185-1232].
- The calls a user client has, all for the whole cache, none per address on this chip (`ADDRESS_ARRAY` returns an error) [RM src/kernel/gpu/mem_sys/kern_mem_sys_ctrl.c:1438-1460]:

| Control | Flags [T] | Runs in | Does |
|---|---|---|---|
| 0x2080130e `FB_FLUSH_GPU_CACHE` | 0x10118 NON_PRIVILEGED | kernel RM | sysmembar, then `NV_UFLUSH_L2_FLUSH_DIRTY`, and for an invalidate `NV_UFLUSH_L2_SYSMEM_INVALIDATE`, each polled under the device's GPU lock [kern_mem_sys_gm200.c:76-112] |
| 0x00410116 `SURFACE_FLUSH_GPU_CACHE` | 0x8 NON_PRIVILEGED | kernel RM | the same operations; refused on memory that is not GPU cached [RM src/kernel/gpu/mem_mgr/mem_ctrl.c:352-378] |
| 0x00801805 `DMA_FLUSH` | 0x50048 NON_PRIVILEGED, ROUTE_TO_PHYSICAL | firmware | L2 invalidate of system or peer memory, L2 write-back, comptags, FB [RM src/kernel/gpu/mem_mgr/dma.c:662-727] |
| 0x20800a6c `INTERNAL_MEMSYS_L2_INVALIDATE_EVICT`, 0x20800a6d, 0x20800a70 | 0xc0 kernel only | firmware | video-memory evict, all RAMs, sysmembar: not reachable for the device |

- The device already issues `FB_FLUSH_GPU_CACHE` on its own subdevice for a guest's `NV_UFLUSH_*` register operations and for a guest `DMA_FLUSH` (`boot.rs` `l2_op`, `dmodel.rs` `flush`).

### Census (run D1)

`D1` = one Windows session with the diagnostic of `ptcache.rs` `Census` (binary l2diag-fb964c74, trace on, 1556 s; `/mnt/vmstore/caraxes/alpha-2026-09-27/windows-plain/D1-diag-fb964c74/`, analysis `/mnt/vmstore/caraxes/runs-2026-10-13/l2/D1-diag-fb964c74/census.txt`). Fire Strike did not start in it: 3DMark stayed at "Systemdaten werden abgerufen" for 18 minutes after the run click, until the session's hold ended. So its own address space is not in the census; a D3D11 probe's is. No host Xid named the device.

- 60 address spaces (shadow roots) were torn down; 55 held cacheable system memory at their peak. Every system-memory leaf is 4 KiB; the cacheable ones are all read-write, and 4 address spaces hold a few read-only volatile ones. No leaf of video memory is volatile; every address space has read-only video memory.
- The guest sets both: over all peaks 120 MiB of system memory without the volatile bit against 253 MiB with it.
- The D3D11 per-draw probe (below), one address space per run:

| Run | video, cached | system, cached | system, volatile | cached system-memory leaves |
|---|---|---|---|---|
| 16 quads per draw | 31.0 MiB | 11.2 MiB | 2.2 MiB | 2476 coherent, 379 non-coherent, VA [0x4000000, 0x15e00000) |
| 64 quads per draw | 33.7 MiB | 16.5 MiB | 5.0 MiB | 2711 coherent, 1507 non-coherent, VA [0x4000000, 0x16a00000) |
| 64 quads, shared data | 33.7 MiB | 16.5 MiB | 5.0 MiB | the same |

- The long-lived address spaces of the desktop (58.6 and 29.1 MiB of video memory) hold volatile system memory only.
- Cache maintenance of the guest in the whole session: 27898 MEM_OP_D L2_FLUSH_DIRTY on software channels, one before each of its 27898 MMU_TLB_INVALIDATE; no L2_SYSMEM_INVALIDATE; 4 INTERNAL_MEMSYS_L2_INVALIDATE_EVICT, 3 INTERNAL_BUS_FLUSH_WITH_SYSMEMBAR; no FB_FLUSH_GPU_CACHE, SURFACE_FLUSH_GPU_CACHE or DMA_FLUSH; no `NV_UFLUSH_*` write. The same pairing holds in run K1 (46507 and 46507). So the write-back belongs to the KMD's page-table update, not to a resource.

### The per-draw probe

`tools/windows/d3d11-draw-timing.ps1`: N indexed draws per frame (0, 250, 500, 1000), each with a constant-buffer update before it and its own vertices and indices (or, with `-Shared`, all draws fetch the first draw's); the buffers are immutable (`static`) or mapped with WRITE_DISCARD and rewritten every frame (`dynamic`). It checks the whole image every frame and the pipeline statistics once, and reports the least-squares slope of the GPU timestamp delta over N. In D1, with the trace on and the host mapping guest RAM volatile, all gates passed:

| Data per draw | static | dynamic |
|---|---|---|
| own, 64 vertices and 96 indices (0.96 KiB) | 0.024 us per draw | 0.155 us per draw |
| own, 256 vertices and 384 indices (3.84 KiB) | 0.056 | 0.550 |
| shared, 256 vertices and 384 indices | 0.057 | 1.636 |

- The dynamic arm's extra time follows the bytes fetched: 0.13 us for 1 KiB and 0.49 us for 3.84 KiB, about 7.7 GiB/s.
- Fetching the same 3.84 KiB again for every draw costs three times more than fetching new bytes, and 29 times the static arm: nothing of it is held between two draws.
- The wall-clock slopes of these runs are not usable (trace on; the first run also timed the probe's own data generation).

## Judgement after the census (before any behaviour change)

- The guest asks for cacheable system memory: yes. Not only for the desktop: a D3D11 application's address space holds 11 to 17 MiB of it, three times its volatile system memory, and the host maps all of it volatile.
- The probe shows the cost the lead predicts in kind: geometry fetched from guest RAM is 10 to 29 times slower per draw than from video memory, and a repeated fetch is not served from a cache.
- In size the probe is far from Fire Strike: 0.5 to 1.6 us per draw against the 38 us per draw that Fire Strike loses. At the probe's rate a Fire Strike draw would have to fetch about 90 KiB of guest RAM again and again. Whether Fire Strike keeps that much in system memory is open: its census is missing.
- Not refuted. The A/B is worth one session: the probe with the switch off and on, then Fire Strike once with the better setting.
- What speaks against a large gain: the guest never invalidates the L2 for system memory, although it rewrites the dynamic buffers every frame. Either the card does not hold such lines for long, or the volatile bit changes less than the lead assumes.
