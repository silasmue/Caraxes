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
- `kmemsysCacheOp_GM200` offers a write-back (FLUSH_DIRTY) and promotes an invalidate to write-back plus invalidate [RM src/kernel/gpu/mem_sys/arch/maxwell/kern_mem_sys_gm200.c:33-37, 83-112; Turing uses it, generated/g_kern_mem_sys_nvoc.c:402-420]. That is no proof of a write-back cache: on TU102 to TU117 the driver runs the L2 write-through (addendum, "The L2 is write-through on this card").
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

`D1` = one Windows session with the diagnostic of `ptcache.rs` `Census` (binary l2diag-fb964c74, trace on, 1556 s; `/mnt/vmstore/caraxes/alpha-2026-09-27/windows-plain/D1-diag-fb964c74/`, analysis `/mnt/vmstore/caraxes/runs-2026-10-13/l2/D1-diag-fb964c74/census.txt`, made by `census.py` beside it). No host Xid named the device.

- Fire Strike did not start in D1: 3DMark stayed at "Systemdaten werden abgerufen" for 18 minutes after the run click, until the session's hold ended. Its census comes from run A1b, below.
- 60 address spaces (shadow roots; a root page is reused, so one is a root from its first note to its teardown). Bytes at each one's peak:

| Address spaces | video, cacheable | system, cacheable | system, volatile |
|---|---|---|---|
| D3D11 per-draw probe, 3 runs (torn down inside each run's window) | 31.0 to 33.7 MiB | 11.2 to 16.5 MiB | 2.2 to 5.0 MiB |
| the largest long-lived one (inference: the desktop compositor) | 222.4 MiB | 10.2 MiB | 4.6 MiB |
| the other 56 | 9.3 to 90.4, median 22.0 MiB | 0 to 9.3, median 0.02 MiB | 0.7 to 37.4, median 1.1 MiB |

- The probe's address space at its peak (64 quads per draw), leaves as cacheable / volatile:
  - video: 2 MiB 6 / 0, 64 KiB 306 / 0 (8 read-only), 4 KiB 667 / 0;
  - system, coherent aperture: 4 KiB 2711 / 36; non-coherent: 4 KiB 1507 / 1248.
- Rules without exception in the 60: every system-memory leaf is 4 KiB; no video-memory leaf is volatile; every cacheable system-memory leaf is read-write (read-only ones exist only volatile, in 4 address spaces); no cacheable system-memory leaf lies below VA 0x4000000, volatile ones start at VA 0.
- 55 of the 60 have at least one cacheable system-memory leaf. Of the other 56, 14 have 0.25 to 2 MiB, 12 have 2 MiB or more and 4 of those 5 MiB or more. At the teardown the median is 0 and the largest 11.0 MiB: the peak is what counts.
- Over all peaks the guest sets the volatile bit on 253 MiB of system memory and leaves it clear on 120 MiB.
- What the cacheable part holds is not in the trace: the KMD writes its page tables itself, and no allocation attribute of this memory reaches the device. Two inferences from the probe:
  - with 16 quads per draw its volatile system memory is 2.2 MiB, less than its 4 MiB staging texture, so the texture the GPU writes and the CPU reads is in the cacheable part (unless the driver keeps it in video memory);
  - from 16 to 64 quads per draw each arm's buffers grow by 2.7 MiB. Video memory grows by 2.7 MiB (the immutable buffers), cacheable system memory by 5.3 MiB and volatile by 2.8 MiB: the dynamic buffers and their renamed copies are in system memory, in both parts.
- Cache maintenance of the guest in the whole session:

| Kind | Count |
|---|---|
| MEM_OP_D L2_FLUSH_DIRTY on software channels | 27898, one before each of the 27898 MMU_TLB_INVALIDATE |
| MEM_OP_D L2_SYSMEM_INVALIDATE, L2_PEERMEM_INVALIDATE, L2_CLEAN_COMPTAGS | 0 |
| MEM_OP_D MEMBAR | 4 |
| control INTERNAL_MEMSYS_L2_INVALIDATE_EVICT | 4 |
| control INTERNAL_BUS_FLUSH_WITH_SYSMEMBAR | 3 |
| controls FB_FLUSH_GPU_CACHE, SURFACE_FLUSH_GPU_CACHE, DMA_FLUSH; `NV_UFLUSH_*` writes | 0 |

- The same pairing holds in run K1 (46507 and 46507). The write-back belongs to the KMD's page-table update, not to a resource, and the guest never invalidates system-memory lines.

### Fire Strike's own address spaces (run A1b)

`A1b` = the switch-off arm of the A/B (binary l2cache-340bbb9b, scored settings, no trace; `/mnt/vmstore/caraxes/alpha-2026-09-27/windows-plain/A1b-off-340bbb9b/gpu.log`, the teardown census lines). Fire Strike's address spaces are the only ones with 700 MiB or more of video memory; three were torn down (graphics test 1 of an aborted run, tests 1 and 2 of the next). Bytes at the peak:

| Address space | video, cacheable | system, cacheable | system, volatile |
|---|---|---|---|
| graphics test 1 (two runs) | 723 and 729 MiB | 57.8 and 66.9 MiB | 4.8 and 6.8 MiB |
| graphics test 2 | 902 MiB | 35.3 MiB | 5.1 MiB |

- Test 1 at its peak, leaves as cacheable / volatile: video 2 MiB 282 / 0, 64 KiB 2347 / 0 (8 read-only), 4 KiB 4769 / 0; system coherent 4 KiB 11535 / 215 and one volatile 64 KiB leaf; system non-coherent 4 KiB 5600 / 1505. The cacheable system memory lies in 133 units of 2 MiB from VA 0x4000000 up to 0x256800000.
- So the benchmark leaves the volatile bit clear on nine tenths of its system memory, and the test that is slower than on a real card has the most of it.

### The per-draw probe

`tools/windows/d3d11-draw-timing.ps1`: N indexed draws per frame (0, 250, 500, 1000), each with a constant-buffer update before it and its own vertices and indices (or, with `-Shared`, all draws fetch the first draw's); the buffers are immutable (`static`) or mapped with WRITE_DISCARD and rewritten every frame (`dynamic`). It checks the whole image every frame and the pipeline statistics once, and reports the least-squares slope of the GPU timestamp delta over N. In D1, with the trace on and the host mapping guest RAM volatile, all gates passed (`draw-*-status.txt` in the analysis directory):

| Data per draw | static | dynamic |
|---|---|---|
| own, 64 vertices and 96 indices (0.96 KiB) | 0.024 us per draw | 0.155 us per draw |
| own, 256 vertices and 384 indices (3.84 KiB) | 0.056 | 0.550 |
| shared, 256 vertices and 384 indices | 0.057 | 1.636 |

- The dynamic arm's extra time follows the bytes fetched: 0.13 us for 1 KiB and 0.49 us for 3.84 KiB, about 7.7 GiB/s.
- Fetching the same 3.84 KiB again for every draw costs three times more than fetching new bytes, and 29 times the static arm: nothing of it is held between two draws.
- One run per row, 8 frames per N. The wall-clock slopes of these runs are not usable (trace on; the first run also timed the probe's own data generation).

## Judgement after the census of D1

- The premise holds: the guest leaves the volatile bit clear on part of its system memory, the host maps all of it volatile. It is a guest policy per resource, not a default: most address spaces hold a few pages of it, a D3D11 application that uses dynamic buffers and a staging texture 11 to 17 MiB, three times its volatile system memory.
- The conclusion is not shown. Written before A1b: Fire Strike's own address space was missing then. A1b closes that part: 58 to 67 MiB cacheable in test 1, 35 MiB in test 2. Whether the geometry is in it stays open.
- The probe shows the cost in kind: geometry fetched from guest RAM is 10 to 29 times slower per draw than from video memory, and a repeated fetch is not served from a cache.
- In size the probe is far from Fire Strike: 0.5 to 1.6 us per draw against the 38 us per draw that Fire Strike loses. At the probe's 7.7 GiB/s a Fire Strike frame would fetch about 290 MiB of guest RAM. A few MiB of cacheable system memory explain that only if the same bytes are fetched many times per frame, which is what a cache would end.
- Against a large gain: the guest never invalidates the L2 for system memory, although it rewrites the dynamic buffers every frame. Either the card does not keep such lines across a rewrite, or the volatile bit changes less on Turing than the lead assumes (the open RM does not say).
- Verdict: neither proven nor refuted. A small cacheable part can matter (the shared-data row), but nothing measured so far says that it does in Fire Strike.

## The A/B (2026-10-13 afternoon): only the switch-off arm ran, no Fire Strike result

Binary l2cache-340bbb9b, the ZCULL lane's scored settings, `CARAXES_SYSMEM_GPU_CACHE=0`; scripts and evidence under `/mnt/vmstore/caraxes/runs-2026-10-13/l2/` (`A1-off-340bbb9b`, `A1b-off-340bbb9b`). Both device logs show `CARAXES_SYSMEM_GPU_CACHE=0` in the open switches and "0 guest-RAM leaves mapped GPU cacheable"; no host kernel line names either device pid.

| | A1 | A1b |
|---|---|---|
| readback gate | PASS | PASS |
| depth probe, 64 layers nearest first, median (min, max) | 35.5 us (34.8, 77.8) | 77.2 us (34.8, 77.8) |
| per-draw, own data: static / dynamic | 0.056 / 0.549 us | 0.057 / 0.549 us |
| per-draw, shared data: static / dynamic | 0.057 / 2.106 us | 0.056 / 2.034 us |
| Fire Strike | not started | no result |

- A1: 3DMark's window was not ready after 120 s, the three clicks that were not checked ended on the storage benchmark's page, and 3DMark's window was gone after the fourth.
- A1b, first run: aborted after three minutes ("Testlauf wurde vom Nutzer abgebrochen"). The screenshot step did it: `3dmark-ui-step.ps1` activates the 3DMark window for every action, the snapshot too, and the workload loses the focus. No screenshot can be taken with it during a test.
- A1b, second run: tests 1 and 2 ran (their address spaces were torn down), then the guest stopped answering ssh for more than two minutes and the VM was stopped. The host ran other work at a load of 19 to 40 on 16 CPUs through the session; the device log has a 13.8 s interrupt-acknowledge gap and three "the CPU is not draining the status queue" errors.
- The switch-on arm did not run: the rule was to stop when the first arm fails twice.
- The depth probe is bimodal on this binary (35 or 78 us per sample); today's reference of 77.3 us is the upper mode.
- The per-draw probe repeats: the dynamic own-data slope is 0.549 to 0.550 us in D1, A1 and A1b; the shared-data slope is 2.03 and 2.11 us in the two scored sessions (1.64 us in D1, trace on). It is a usable measure for the switch, also under host load.

## Proposal (not run)

- The switch is on this branch (c35cf13d, 340bbb9b), unit-tested, and ran twice switched off; it has never run switched on (`CARAXES_SYSMEM_GPU_CACHE=1`, off by default):
  - a guest-RAM leaf whose guest PTE is not volatile is mapped with `NVOS46_FLAGS_GPU_CACHEABLE_YES`; the bit is part of the leaf's identity; such a leaf never goes through a gather descriptor, which would give the page a second IOVA and the L2 a second tag for it;
  - the guest's L2_FLUSH_DIRTY and L2_SYSMEM_INVALIDATE on software channels become `FB_FLUSH_GPU_CACHE` on the device's subdevice, before the TLB invalidates of the same run reach the shadow;
  - before a guest-RAM or gather descriptor is freed the device writes the L2 back and invalidates it.
- Next: the switch-on arm with `arm-session.sh` (the readback gate, the depth probe, the per-draw probe with own and shared data; nine minutes of VM time), on a host that is otherwise idle; Fire Strike in both arms only after that, with the clicks checked one by one and no screenshot step during the tests (pictures from the device's scanout dump or a capture that touches no window).
- What to expect of the probe: the shared-data row should fall from 1.6 us per draw towards the static 0.06 if the volatile bit is the cause; the own-data rows should not move, because every byte is fetched once. If the shared row does not move, the lead is refuted for this chip without a Fire Strike run. A pass of the image gate with the switch on also answers whether the guest's own maintenance is enough.
- What it costs other users of the card: each forwarded write-back is a sysmembar and a polled `NV_UFLUSH_L2_FLUSH_DIRTY` under the device's GPU lock, for the whole cache; 18 per second on average in D1, 400 per second in K1's bursts. The time per call is not measured yet; the patch counts it.
- What stays open after the switch:
  - a device that dies leaves the kernel to free its mappings and descriptors without a write-back. A dirty line of guest RAM written back after that goes to an IOVA that is unmapped (an IOMMU fault; the host GPU's domain is translated, DMA-FQ) or already reused by another mapping of the card. Closing that needs the host RM (`bInvalidateL2OnFree` on this chip), which the device cannot change;
  - a write-back that no TLB invalidate follows reaches the card only after the software run it is in;
  - the guest's read-only bit is still not kept; a cacheable read-only mapping could not leave dirty lines.

## Open

- The switch-on arm, and a Fire Strike result in either arm.
- A1b's second Fire Strike result, if 3DMark wrote one before the guest stopped answering (it is on the guest disk).
- Which resources the guest maps cacheable: the probe's arms in separate processes would split it.
- Why 3DMark stalled before the workload in D1, and for 9 minutes in the ZCULL lane's W5.

## Addendum, 22 December 2026: the native driver, and what a dead device leaves behind

`RM6` = the 620.85.02 open tree, the running host driver. No guest ran with the switch on yet.

### The volatile bit is the cause on this card (native, no guest)

- The native Vulkan driver asks for `NVOS32_ATTR2_GPU_CACHEABLE_YES` on every piece of application-visible system memory: the vertex buffer, the staging buffer and the read-back buffer the GPU writes (`crates/nvrm-trace` on `vk-draw-timing`). Its own rings and notifiers are `_NO`. It makes no `FB_FLUSH_GPU_CACHE` control: the maintenance is in its command stream, which the mirror runs unchanged.
- The same program with those mappings made volatile (`GUEST_MEMORY=volatile`, `tools/graphics/guest-memory.c`) shows the Windows guest's numbers, us per draw at 3.84 KiB:

| Data | native | native, volatile (2 to 3 runs) | Windows guest, switch off (A1, A1b) |
|---|---|---|---|
| own, host memory | 0.30 | 0.47 to 0.54 | 0.549 |
| shared, host memory | 0.05 | 1.40 to 2.06 | 2.03 to 2.11 |
| video memory | 0.05 | 0.04 to 0.05 | 0.057 |

- So the own-data rows should move too, by about 40 percent (the expectation above said they would not).
- v1 passes the guest driver's request on (`crates/vhost-user-nvrm/src/session.rs` `nvos02_flags_for_osdesc`); this device drops it with the switch off.
- What it is worth in a game is not measured. The same preload on a native game answers it without a VM.

### The L2 is write-through on this card (review)

- `l2WriteMode` is `FB_CACHE_WRITE_MODE_WRITETHROUGH` for TU102 to TU117 and every other discrete chip in the table; write-back is only for integrated chips [RM6 src/nvidia/generated/g_kern_mem_sys_nvoc.c:214-218]. UVM says the same: "integrated GPUs have a write-back L2 cache (cf. discrete GPUs write-through cache.)" [RM6 kernel-open/nvidia-uvm/uvm_gpu.h:1137-1139].
- The running driver answers `FB_GET_GPU_CACHE_INFO` (0x20801315, unprivileged) with write mode 0, write-through. That is the driver's constant for the chip, not a measurement.
- Measured, native: the GPU filled 64 KiB and 256 bytes of GPU cached host memory and then waited on an event, without a barrier. The CPU saw every word 13 to 270 us later, while the submission was still pending, in 16 of 16 rounds. (A hidden flush by the Vulkan driver is not excluded.)
- Writes that are still on their way are drained by the unmap: its TLB invalidate is a PTE downgrade [RM6 virt_mem_allocator_gm107.c:2113], which on TU102 carries a system-memory barrier with a global acknowledge [kern_gmmu_tu102.c].
- So on this card the L2 holds no dirty guest line that could be written after the mapping is gone. The write-back before a descriptor free, and the guest's forwarded write-backs, are cheap insurance, not a need. An integrated chip would need them.

### The host RM evicts the L2 at every cacheable map

- On TU102 to TU117 `kmemsysNeedInvalidateGpuCacheOnMap` is true for a non-volatile mapping of system memory [RM6 src/kernel/gpu/mem_sys/arch/volta/kern_mem_sys_gv100.c:88-104], and the map then does `FB_CACHE_EVICT` for the whole cache [virt_mem_allocator_gm107.c, before "Build PTE template"]. The unmap has it only from GA100 on.
- For safety: a clean stale line cannot serve a later cacheable mapping of a reused IOVA.
- For speed: every map call of cacheable guest RAM costs one evict, and cacheable leaves are not gathered. Fire Strike's test 1 has 17135 of them. Measured native, median time of one `NV_ESC_RM_MAP_MEMORY_DMA` call, cacheable against volatile: 120 against 33 us for 16 KiB, 198 against 60 us for 1 MiB, 266 against 110 us for 4 MiB. So a cacheable map costs about 90 to 160 us more, under the device's GPU lock. Calculated from that: up to about 2 s for test 1 if every leaf is its own call. Not measured in a guest.

### Where a stale dirty line can go

The table asks what a write-back L2 would do. This card's L2 is write-through (above), so the two open rows need a dirty line that does not exist here: they are no reason against a run on this card, and the proposal below is not needed for it.

| Case | State after this branch |
|---|---|
| Orderly end (SIGTERM, SIGINT, SIGHUP, guest gone) | mirror objects freed, evict, descriptors freed: closed |
| The evict fails | tried twice, then the descriptor stays with its pins and IOVAs; the process ends non-zero, and from there it is the next row |
| Device dead without its teardown (SIGKILL, abort, out-of-memory kill, a panic of the main thread: the signal thread's reference keeps `HostMemory` from being dropped) while Cloud Hypervisor lives | open: the kernel frees channels, mappings and descriptors without a write-back. The pages are still this guest's. A line written later goes to a stale IOTLB entry (this guest's page), to an unmapped IOVA (IOMMU fault, dropped) or to a reused IOVA (another mapping of this card: host desktop or another VM) |
| Device and Cloud Hypervisor killed together | open: as above, and until the deferred IOTLB flush (domain type DMA-FQ) the page may already belong to somebody else |
| Cloud Hypervisor dies first, memory hot-unplug, balloon | closed: the descriptor pins the pages until the evict |
| A gather descriptor | closed: never mapped cacheable, so no line carries its IOVA |
| Guest without maintenance of its own | hits only this guest's memory: its IOVAs are its own while the device lives |

- The two open rows are not new for the host: a native Vulkan program that is killed leaves the same RM path with cacheable, GPU-written system memory, and its pages go back to the kernel at once. v1 has had the same exposure. Whether the firmware writes the L2 back when it frees a channel is not visible in the open tree.
- Smallest step that closes both (proposal, not built and not tried):
  - the device opens a second RM client on a second `/dev/nvidiactl` file and duplicates each guest-RAM descriptor into it (`NV_ESC_RM_DUP_OBJECT`; same process, so no share policy that another VM's device could use). A duplicate shares the memory descriptor and its reference count [RM6 src/kernel/mem_mgr/mem.c `memCopyConstruct_IMPL`; `osdescCanCopy_IMPL` is true on Unix], so pins and IOVAs last as long as the duplicate;
  - a second process inherits only that file. RM frees a client when its file is closed for the last time [arch/nvalloc/unix/src/osapi.c `RmFreeUnusedClients`], so the duplicates outlive the device. It blocks on the device's pidfd (no polling), which reports after the device's files are closed and its channels gone, evicts once and exits;
  - it must be outside the device's cgroup, or a kill of the whole group takes both.

## Addendum, 24 December 2026: page tables of our own, and a test that looks at the data

**Page tables of our own had no protection.** With `LEA_OWN_TABLES=1` the host RM does not see our maps, so it does not evict, and the device did not count them, so it skipped its own evicts too. Fixed (e99183ed): one evict before the first cacheable map of every shadow update; if it is refused, the page is mapped uncached.

**Only on a card that writes through.** At the start the device asks the card (`FB_GET_GPU_CACHE_INFO`). An L2 that is off or writes back, as the integrated chips have, keeps the switch off, with an error in the log. That closes the two rows left open above: no line is newer than memory, so none can reach foreign pages after a device died.

**What is left are old lines that are read.** Every cacheable map evicts first, the RM's and ours. A dead device fills no lines, and the next one evicts before it can hit any. An uncached map does not look into the L2. This is what a native driver has: on this chip it evicts at the map, not at the unmap.

**The test** (`tools/graphics/vk-stale-read.c`, groups `stale` and `stale-control` of the CUDA suite). The CPU writes a pattern of its own per round into coherent host memory, the GPU copies it twice, the CPU checks every word. Two of three rounds rewrite the memory in place, one frees it and allocates another size, in four processes at once.

| Run, driver 620.85.02 (Linux guest, new paths, cache on) | Result |
|---|---|
| 12 processes, 15 s each (lw62) | 2,881 rounds, 1.7 GiB, 0 wrong words |
| the same in a new VM, started right after VM and device of another were killed (SIGKILL) in the middle of this test (lw63) | 3,249 rounds, 1.9 GiB, 0 wrong words |
| control: rewritten between two reads without the barrier, cache on | old words in 3 of 20 runs |
| control, native | old words in 8 of 20 runs |
| control, cache off | none in 2 runs |

The control shows that lines do stay in the L2 in the guest, so the test can see an old one. No host Xid in any run.

**Open before it can be the default:** the gate on all four guests with the cache on, and the user's decision.
