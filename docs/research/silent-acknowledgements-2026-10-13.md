<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# Silent acknowledgements: guest requests without their host effect (2026-10-13)

Scope: every guest request (RM control, allocation parameter, channel or TSG setting, page-table attribute, intercepted method) that the device accepts while nothing matching happens on the mirrored host context; its class, what the guest loses, and whether the device could apply it; the state of graphics preemption. Code lines are of df30ffd3 under `crates/vfio-user-nvgpu/src`. `W` = the Windows Steel Nomad run S5-pool0 (`/mnt/vmstore/caraxes/alpha-2026-09-27/windows-plain/S5-pool0/`, 1330676 trace lines). `L` = the Linux desktop and smoke run L3-kick-smoke-8dbc9777 (1298991 trace lines; a later run overwrote the trace, so `L:` line numbers cannot be rechecked). The per-request counts of both runs are kept in `/mnt/vmstore/caraxes/re/audit-2026-10-13/`. `T` = the firmware's control table, `/mnt/vmstore/caraxes/re/gsp/controls-615.71.09-named.tsv`.

## Facts

### Classes

- A: the request changes how the context executes on a real card (speed or correctness).
- B: bookkeeping the guest only reads back.
- C: host-global or cross-VM, so it must stay refused or synthesized.
- Control flags are the firmware's [T]: 0x4 PRIVILEGED, 0x8 NON_PRIVILEGED, 0x40 ROUTE_TO_PHYSICAL, 0x80 INTERNAL; neither 0x4 nor 0x8 means kernel only [615 tree: src/nvidia/inc/kernel/rmapi/control.h:175-236].

### The requests

| Request | Answered at, label | Hits W / L | Class |
|---|---|---|---|
| 0x20801208 GR_CTXSW_ZCULL_BIND | ctrl.rs:3336 "recorded; not applied to the host context" | 105 (52 mode 1, 53 mode 2) / 19 | A; own branch zcull-bind-2026-10-13 |
| 0x20801205 GR_CTXSW_ZCULL_MODE | public.rs:482 "recorded on the named guest channel, never forwarded" | 0 / 0 | A |
| 0x20801211 GR_CTXSW_PREEMPTION_BIND, graphics part | ctrl.rs:2595 "acknowledged, not applied: owned GFXP is off" | 109 (57 with gfxp 2 = GFXP_POOL, 52 with gfxp 0) / 0 | A |
| 0x2080121f, 0x20801220, 0x20801221 GR_GFX_POOL_QUERY_SIZE, INITIALIZE, ADD_SLOTS | recorded.rs:409, 420 "chip (pure emulation: TU106 facts)" | 1, 1, 1 / 0 | A, part of the row above |
| 0x20801210 GR_SET_CTXSW_PREEMPTION_MODE, GFXP_SET bit | cuda.rs:155 "graphics stays at the host default"; the compute part is applied | 0 / 29, none sets GFXP | A, dormant |
| 0x2080012b GPU_PROMOTE_CTX; Windows also as deferred API 0x50800101 with nested 0x2080012b, 0x2080012d, 0x2080012c | cuda.rs:106 "promote entries recorded; echo"; ctrl/deferred_context.rs:346 | 125, and 59, 59, 53 deferred / 37 | A for memory, no effect on execution |
| channel allocation: hContextShare, flags GROUP_CHANNEL_RUNQUEUE (bit 4), GROUP_CHANNEL_THREAD (29:28), PBDMA_ACQUIRE_TIMEOUT (27) | mirror.rs:177, 1840-1847: the host channel gets flag bit 7 only | runqueue 1 on 12 of 159 channels / 20 of 160, 4 of them with thread 1 | A |
| allocation 0x9067 FERMI_CONTEXT_SHARE_A | ctrl.rs:2326 "recorded for the channel emulation; no host object"; used for the VA space lookup only (channel.rs:1695) | 68 / 28 | A |
| 0xa06c0107, 0xa06f0109 SET_INTERLEAVE_LEVEL; 0xa06c0109 PROGRAM_VIDMEM_PROMOTE; the NV0090 setters 0x00900101, 07, 0b, 0e | public.rs:431 "recorded; no mirror object", never replayed at the build; public.rs:415 above MEDIUM | 0 / 0 | A; C above MEDIUM |
| 0x83de0309 DEBUG_SET_EXCEPTION_MASK | cuda.rs:74 "nothing acted on: not applied to a host object" | 0 / 4 [L:316062] | A |
| 0xa06c010a INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS | uvm.rs:326 "recorded only; no CE fault is ever replayed" | 145 / 42 | A, dormant |
| 0x20800a9b, 0x20800a9d, 0x20800a1d fault and access-counter buffers; VA space flag ENABLE_PAGE_FAULTING | uvm.rs:182, 198, 216; shadow.rs:1114 | 0 / 0 | A, dormant |
| PTE bits READ_ONLY (6), PRIVILEGE (5), VOL (3) on a valid PTE, ATOMIC_DISABLE (7) | ptcache.rs:225-237 keeps valid, aperture, address and kind; hostmem.rs:1697 maps READ_WRITE always | not logged | A |
| PTE sparse (valid 0, VOL 1) | ptcache.rs:225-228 | see branch sparse-mirror-2026-10-13 | A; own branch |
| PTE of a compressible kind (0x08 to 0x0e) with compression off | shadow.rs:469-471: the leaf is refused and never mapped | 15494 leaves of kind 0x09 in one VA space [W gpu.log:603, trace 64170] / with the slice on: 14 refused, 264 downgraded | A |
| 0x20800a9a INTERNAL_PERF_BOOST_SET_2X | cuda.rs:95 "the host boost acts on it with its own duration" | 98 / 33 | A, applied in a bounded form |
| method 0x34 MEM_OP_D other than a TLB invalidate (L2_FLUSH_DIRTY 0x10) on software channels | channel.rs:3056-3080 "no cache to act on" | 16623 / 0 | B (inference) |
| 0x20800a70 BUS_FLUSH_WITH_SYSMEMBAR, 0x20800a6c L2_INVALIDATE_EVICT | ctrl.rs:3196, 3195 | 3, 4 / 113, 3 | B: NVIDIA's own virtual-function path does nothing either [615 tree: src/nvidia/src/kernel/gpu/bus/kern_bus.c:406-410; src/nvidia/src/kernel/gpu/mem_sys/arch/maxwell/kern_mem_sys_gm200.c:116-118] |
| 0xa06c0101, 0xa06f0103 GPFIFO_SCHEDULE and 0xa06c0103 SET_TIMESLICE before the host TSG exists | uvm.rs:304; ctrl.rs:2781 | 144, 141 / 94, 0 | B: applied at the first schedule (mirror.rs:1022-1038) |
| 0x20801111, no public name, Windows only: the KMD's runlist update for one engine | recorded.rs:410 "chip (pure emulation: TU106 facts)" | 443 / 0 | A for which of the guest's TSGs run and their timeslice; C for the engine's scheduler mode |
| 0x20801110 FIFO_CONFIG_CTXSW_TIMEOUT, 0x2080220d SET_RC_RECOVERY | recorded.rs:403 "acknowledged for the Windows KMD (nothing applied)" | 1, 1 / 0 | C: host-wide timeout and RC policy |
| 0x906f0102 RESET_CHANNEL | public.rs:342 | 3 [W trace 1171030] / 0 | C: resets the engine for every tenant |
| 0xa06c0110 MAKE_REALTIME, 0xa06f0111 RESTART_RUNLIST | public.rs:458 | 0 / 0 | C: shared runlist |
| 0x00802009, 0x00802004 PERF_CUDA_LIMIT_SET_CONTROL, DISABLE | cuda.rs:74 | 0 / 6, 1 | C: host clocks |
| 0x90960101, 0x90960102 SET_ZBC_COLOR_CLEAR, DEPTH_CLEAR with compression off; 0x0080200a SET_ZBC_REFERENCED | zbc.rs:40, 537 | 1, 1, 0 / forwarded, 0, 1 | C: shared host ZBC table |
| 0x20802a0d CE_UPDATE_PCE_LCE_MAPPINGS_V2 | ctrl.rs:3211 "mapping recorded, nothing programmed" | 1 / 1 | C: host engine mapping |
| 0x20800a37, 0x20800a39, 0x20800a3a FECS trace setters | dmodel.rs:90 | 251 each / 0 | C: the host trace is every tenant's |
| 21 controls under `CARAXES_ACK_UNANSWERED=1`: 0x2080b202 (106), 0x007302a5 (66), 0x00809908 (61), 0x2080a619 (29) and 17 more | ctrl.rs:2684 "NV_OK echo" | 289 / 0 | C (voltage, clocks, power, thermal) or display |
| 0x20800301 EVENT_SET_NOTIFICATION; 0xa06f0104 BIND; 0x90f10106 COPY_SERVER_RESERVED_PDES; 0x00801812 SET_DEFAULT_VASPACE; 0x00802046 BUG4208224_WAR; display setters | ctrl.rs:3183; uvm.rs:317, 290; ctrl.rs:2737; cuda.rs:74; display/mod.rs:483 | 27, 0, 73, 23, 2, 38 / 15, 78, 44, 0, 1, 64 | B |

- Refused, so outside this list: GR_CTXSW_PM_MODE, PM_BIND, SMPC_MODE, SETUP_BIND and the TPC partition setters [ver/v615/dmodel.rs; ver/v610/public.rs:256-261].
- The labels at ctrl.rs:2595 and cuda.rs:74 are this branch's corrected texts; W and L logged the older ones ("a 3D host TSG has GFXP from a slot ...", "no host channel before part 2").

### What each class A request costs and needs

- GFXP (the BIND's graphics part and the pool controls):
  - Loss: 57 GFXP_POOL binds were acknowledged while all 61 host GR TSGs read gfxp 0 at their build [W gpu.log:703]; L has 24 of 24 [L gpu.log:393]. A WFI context can hold GR up to 4.29 s per switch [gr-preemption-2026-09-29.md].
  - Applicable: the BIND is NON_PRIVILEGED (0x10248); the pool controls are kernel only (0x40), so the pool has to become a per-context GFXP bind [T].
  - Guard: see "Graphics preemption".
- GR_CTXSW_ZCULL_MODE: NON_PRIVILEGED (0x10248) [T]; same path as the zcull bind.
- GPU_PROMOTE_CTX:
  - Loss: none in execution, the host RM builds its own context. The guest's buffers stay unused in the slice (main 0xee000, patch 0x5000, two of 0x80000 per context [L:69380]) and the host context is host VRAM outside the slice.
  - Applicable: PRIVILEGED (0x10244) [T]: only inside the `CAP_SYS_ADMIN` window and on channels allocated with SKIP_CTXBUFFER_ALLOC.
  - Guard: the buffers mapped in the shadow and inside the slice before the first schedule; evict before an unmap.
- Runqueue, thread and context share:
  - Loss: every channel of a host TSG lands in the legacy sync subcontext on runqueue 0 [615 tree: src/nvidia/src/kernel/gpu/fifo/kernel_channel.c:705-709]. Channels the guest put on runqueue 1 cannot feed the engine in parallel [615 tree: src/common/sdk/nvidia/inc/alloc/alloc_channel.h:123-130]. The frame-rate effect is small (inference).
  - Applicable: these are allocation parameters of the device's own channel; no privilege.
  - Guard: the host context share exists under the host TSG, on the shadow VA space, before the channel; a TSG is legacy or explicit, not both.
- Interleave and promote setters:
  - Loss: none in these runs; a SET before the first doorbell is lost for good, because only the timeslice is replayed at the build.
  - Applicable: NON_PRIVILEGED (0x10028) [T].
  - Guard: replay at the first schedule as the timeslice does; keep the MEDIUM cap.
- DEBUG_SET_EXCEPTION_MASK:
  - Loss: CUDA's SM exception events do not follow the guest's mask (inference).
  - Applicable: NON_PRIVILEGED on an NV83DE object [T]; it needs a host debugger object on the mirror's compute object.
  - Guard: made after the compute object, freed before the channel.
- Fault method buffers, fault buffers, page faulting:
  - Loss: no replayable faults. A Linux guest is told UVM is off (ctrl.rs:3220-3227) and a GPU fault is an RC.
  - Applicable: no. The controls are internal or kernel only (0x14240, 0x400c0, 0xc0) [T], and the host has one fault buffer per GPU.
- PTE READ_ONLY and PRIVILEGE:
  - Loss (inference, not counted): a GPU write to a guest read-only page succeeds, and guest kernel-only pages are reachable from guest user work.
  - Applicable: READ_ONLY through the map flag ACCESS_READ_ONLY [615 tree: src/common/sdk/nvidia/inc/nvos.h:1977]. PRIVILEGE would need KERNEL_MAPPING; whether a user client may set it is not checked.
  - Guard: the leaf's identity includes these bits, so a change remaps.
- Compressible kind with compression off:
  - Loss: any GPU access to such a VA faults on the host. None was seen in W: its three Xid 31 are at VA 0.
  - Applicable: map the leaf with the uncompressed kind of the same format, as the slice mode's downgrade does (kind override, hostmem.rs:1706-1711).
  - Guard (inference): only while the guest PTE's comptag line is 0, which `ptcache.rs` does not read today.
- 0x20801111: see "Control 0x20801111".

### Graphics preemption

- State: `gfxpslot.rs:19` is `ENABLED = false`, on this line and on main (d11697fb; main.rs gates on it).
- It was on for 30 minutes on 2026-09-29: 2e1bbd7d (05:31) built it, 859ba374 (05:48) moved the slot window to 2^47, 1c581554 (05:57) reverted that after run P42, 9dffdabb (06:01) switched it off.
- Switched on, nothing would bind either: `SLOT_VA_BASE` is 2^48 (gfxpslot.rs:26), outside the shadow VA space of 2^47 (shadow.rs:1116).
- What the VA design lacks: five VAs per host GR TSG (0x6a0000 bytes on TU106) in the TSG's shadow VA space, which starts at 0, that meet three conditions:
  - below 2^47: at 2^47 the BIND took and the switch wrote to the VA with bit 47 dropped, host Xid 31 [1c581554; gr-preemption-2026-09-29.md, P42];
  - allocatable by the device's client, so outside the host RM's server-RM range [4 GiB, 4.5 GiB) [615 tree: src/nvidia/src/kernel/mem_mgr/gpu_vaspace.c:410-417];
  - never taken by a guest leaf.
- The only range a guest never maps is its own server-RM range, the same [4 GiB, 4.5 GiB) (shadow.rs:125-136). So the second and third condition exclude each other.
- The video layout escapes by moving the base (shadow.rs:209-221). GR cannot: Windows maps pushbuffers at 0x10000 (shadow.rs:168-171).
- Everything else exists behind the switch: the carve-out (main.rs:1263-1285, fb.rs:172), the slots (gfxpslot.rs:124-186), the reservation at the build (mirror.rs:4077-4089), map, BIND and GET (mirror.rs:784-862, called at 1930-1945), the teardown (mirror.rs:6834).
- Linux asks for no GFXP: 0 TSGs in both runs [W gpu.log:703; L gpu.log:393]. There GFXP is a host-isolation feature, not a guest request.
- The Windows KMD's GFXP_POOL bind names its own pool: vMemPtrs[5] (CONTEXT_POOL) 0x120800000 and vMemPtrs[6] (CONTEXT_POOL_CONTROL) 0x12011d000 in the capture of run C50-pool [`/mnt/vmstore/caraxes/alpha-2026-09-27/windows-plain/C50-pool/gpu-trace.log`; 615 tree: src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080gr.h:860-870]. W logged no payloads.

### Control 0x20801111

- Identity: a FIFO control on NV20_SUBDEVICE_0, between CONFIG_CTXSW_TIMEOUT (0x20801110) and GET_DEVICE_INFO_TABLE (0x20801112). It has no name in the 595, 610 and 615 open trees. 40 bytes, flags 0x40 (ROUTE_TO_PHYSICAL, kernel only) [T]. Only the Windows driver sends it.
- Parameters, 40 bytes:
  - u32 @0: handle of a class 0xB297 object of the caller;
  - u32 @4: a number handed to the submit step. In W it is 0 for one of an engine's two objects and 0 to 108 for the other; its meaning is open;
  - u32 @8: handle of a memory object of the caller;
  - u32 @12: number of 12-byte entries at the start of that memory;
  - u16 @16: byte offset, in the same memory, of a list of u16 entry indices;
  - u32 @20: length of that list;
  - u8 @24: non-zero means the runlist is built from the list;
  - u8 @25, u8 @26: flags, meaning open;
  - u64 @32: a value handed to the submit step, meaning open.
- Entry, 12 bytes: u32 @0 handle of a TSG or a channel; u32 @4 its client; u8 @9 the TSG timeslice in units of 100 us, applied when u8 @11 is set; u8 @8 a value in units of 100 that is written into each channel's graphics context when u8 @10 is set (inference: the GFXP wait-for-idle timeout in us).
- Class 0xB297: 12 bytes of allocation parameters (an engine type and two u32), no controls of its own. Allocating one puts that engine's runlist under a scheduler the KMD drives.
- What the card does with the control: it begins an update of that engine's runlist, sets the timeslice of each listed TSG where asked, puts the listed TSGs or channels on the runlist in list order, submits it, and on a graphics runlist writes the per-context value.
- It returns a status only. No parameter field and nothing in the memory is written, so the driver gets no value back.
- In W: six 0xB297 objects (two each for three engines) and three sysmem buffers of 32 KiB at start [W trace 16717-16765]; 443 calls, about three per TSG (145 TSG allocations). 142 calls fall into the benchmark's first 30 s and 39 into the next 179 s. None falls into the 83 s before the first host fault: the last call is at 396.3 s [W trace 977073], the first host RC event at 479.2 s [W trace 1165102].
- What the acknowledgement costs: the KMD's runlist (which TSGs run, in which order) is not applied; every enabled mirror TSG stays on the host runlist. The driver's later behaviour can differ only through that. The lists were read in a later run, see "What the KMD lists".
- Applicable: the scheduler mode of an engine is host-wide, so the allocation of class 0xB297 must stay recorded only. For the guest's own TSGs the device could read the list from guest memory and apply it to the mirror TSGs: membership as GPFIFO_SCHEDULE (NON_PRIVILEGED, 0x10008) and the timeslice as SET_TIMESLICE [T]. Order is not reachable for an unprivileged client.
- Source of the layout and the semantics: reverse engineering of the 615.71.09 GSP firmware, kept outside the repository (`/mnt/vmstore/caraxes/re/ctrl-20801111/NOTES.md`).

### What the KMD lists (run K1)

`K1` = one Windows session with the diagnostic of `kmdrunlist.rs` (binary kmdrunlist-80c964eb, trace on, Fire Strike once; `/mnt/vmstore/caraxes/alpha-2026-09-27/windows-plain/K1-fs-80c964eb/`, analysis under `/mnt/vmstore/caraxes/runs-2026-10-13/kmd-runlist/`). The trace was on, so its score (5728) does not compare with scored runs. No host Xid named the device.

- The layout holds: 573 calls, 22117 listed entries, every one a known guest handle (11621 channels, 10496 TSGs); no index outside the table, no list cut [K1 analyze.txt].
- Field facts the run adds:
  - u32 @12 counts the distinct entries; the list at u16 @16 (always 0x6000 of the 0x8000-byte memory) is longer, because entries repeat;
  - u8 @24 is 1 on every call with a list and 0 on every call with an empty list; u8 @25, u8 @26 and u64 @32 are always 0;
  - u32 @4 is 0 on an engine's second queue; on the normal queue it is always below the list length and changes with nearly every list (inference: a position in the list, not a count);
  - no entry set the timeslice flag or the per-context flag; u8 @8 is 1 on one TSG in 56 of 421 lists with u8 @10 clear, so there it is a mark, not a value (in graphics test 1 the benchmark's own context);
  - entries name channels for the KMD's own kernel channels and for copy-engine contexts, TSGs for graphics contexts;
  - the two 0xB297 objects of an engine have the same allocation words (engine type, 0, 0); engines 0x1, 0xc and 0xd have them.
- The normal list is an interleaved runlist: a favoured group repeated before each other entry. 373 of 375 non-empty normal lists have the length (repeated entries + 1) x (single entries) [K1 analyze3.txt].
- During both graphics tests the list does not change: no call in the 49.4 s of test 1 (405.4 to 454.8 s) and none in the 81.1 s of test 2 with its loading (458.0 to 539.1 s). A test change costs 8 calls: 2 per engine for the freed context and 2 for the new one.
- The graphics list in both tests: 88 positions, 18 entries (the KMD's 2 kernel channels and 16 TSGs), 7 of them repeated before each of the other 11. The copy list: 50 positions, 14 channels, 4 repeated before each of the other 10.
- One phase is different: from 63.7 to 77.6 s (the desktop came up at 41 s) the KMD submits the normal list empty and runs a short list on the engine's second queue: its 2 kernel channels and 1 to 4 TSGs, no repetition. 99 calls go to the second queues, none outside this phase. `W` has the same phase from 200 to 300 s (desktop up at 169 s), into the benchmark's start.
- In that phase 35 calls show a TSG with unfetched work on no list of its engine, 28 TSGs in all. Until the next call that lists it or finds it fetched: median 5 ms, longest 183 ms, 524 ms in total. The host ran these TSGs meanwhile. The resolution is the call times, and the work is read from the guest's USERD.
- Judgement: in steady state, both graphics tests included, the KMD does not run one context at a time; an always-on host runlist reproduces the membership and not the weights. The restricted phase is what the host cannot reproduce today.
- The smallest faithful mirroring (not implemented): per engine, a mirror TSG on neither current list gets GPFIFO_SCHEDULE off on its host TSG and on again when it is listed; a TSG that repeats in the list gets the higher interleave level within the MEDIUM cap. Whether the host runlist honours interleave levels in its current policy is not checked.

### Adjacent findings, outside the class

- The mirror creates every recorded engine object on the host channel with the guest's parameters (mirror.rs:1876-1878). L has 48 host GF100_DISP_SW (0x9072) objects [L:81380]. The host RM ties such an object to the host's head `logicalHeadId` and its vblank callbacks [615 tree: src/nvidia/src/kernel/disp/disp_sw.c:83-126]. Guest vblank semaphores would then follow the host monitor (inference; whether the guest uses these methods is not checked).
- 0x2080110b FIFO_DISABLE_CHANNELS fails 43 times in W with status 0x21: the KMD names a TSG handle [W trace 57406]. Answered since 2026-12-22 ([execution-mirror](../wiki/execution-mirror.md), Windows).
- SET_TIMESLICE is applied uncapped (400 to 16000 us asked in W), while the interleave level is capped at MEDIUM.

## Consequence for Leandro VFIO

- Expected effect on frame rate, largest first:
  - the zcull bind (the depth probe takes 77.2 us in the guest against 35.1 us native, `/mnt/vmstore/caraxes/re/NOTES.md`);
  - no surface compression on Windows (a declared refusal, not a silent one; the effect is inference);
  - the dropped runqueue and subcontext flags (inference, small);
  - PERF_BOOST applied only as the device's own hint.
  - GFXP gives no gain.
- Host isolation, largest first:
  - graphics WFI on every mirrored GR context (Xid 109, 4.29 s);
  - sparse entries;
  - host GR context buffers outside the slice, because promotion is not applied;
  - the uncapped timeslice together with WFI;
  - DISP_SW objects on host heads (inference).
- Correctness, largest first:
  - sparse entries;
  - leaves of a compressible kind never mapped with compression off;
  - no replayable faults, so no UVM;
  - PTE read-only and privilege dropped;
  - the runlist updates of 0x20801111 and the exception mask.
- The smallest design that makes guest 3D contexts preemptible again (inference; only run P17's Windows runs back it): drop the structural VA requirement and place the five buffers where the host context's own buffers already are.
  - Allocate the five virtual ranges without a fixed offset. The host RM then places them first fit beside its own buffers: at or above 4 GiB, below 2^47, outside its server-RM range.
  - Map the slot's pages there, add the ranges to the root's set-B exclusions (mirror.rs:379-449), BIND, and require GET = 1.
  - Make the fence the default for every GR shadow VA space (`Layout::fenced`, shadow.rs:196-201; today Windows only, by `CARAXES_SHADOW_FENCE`).
  - Residual: a later guest leaf on such a VA is refused and counted. The host context's own buffers carry that exposure already ("set-B exclusion cut short ... by a guest-mapped page", L gpu.log:102-107).
- A structural variant exists for Windows only: bind the host's five buffers inside the KMD's own pool mapping. That range is guest-reserved, backed by the slice, and sized by the device's own GR_GFX_POOL_QUERY_SIZE answer (recorded.rs:526). Guard: the range fully mapped in the shadow before the BIND, and BIND WFI at the KMD's bind with gfxp 0 before any unmap.

## Open

- 0x20801111: what u32 @4 and the mark at entry byte @8 mean; what starts and ends the restricted phase after the desktop comes up; whether the host runlist honours interleave levels.
- Whether a user client may set KERNEL_MAPPING on a map.
- Whether the guest uses GF100_DISP_SW methods on mirrored channels, and what the host does with them.
- The frame-rate effect of the dropped runqueue flag and of compression off on Windows: not measured.
- The L trace is gone; a new Linux trace is needed to recheck the `L:` line numbers.
