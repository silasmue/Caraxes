<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# ZCULL context-switch binding on the host context (2026-10-13)

Scope: the guest's `NV2080_CTRL_CMD_GR_CTXSW_ZCULL_BIND` applied to the mirrored host GR context. **State: built, off by default (`CARAXES_ZCULL_BIND=1` applies it).** With it on a Windows guest's Fire Strike ran into display-driver timeouts in three of five runs; its gain is not shown (Measurements). Code: `crates/vfio-user-nvgpu/src/zcull.rs`, the lease hooks in `shadow.rs`, the glue in `mirror.rs`. `O` = `/mnt/vmstore/caraxes/ogkm-615.71.09`. Earlier evidence: `windows-3dmark-2026-10-04.md` C147 to C155.

## Facts

- The control: 0x20801208 {hClient, hChannel, vMemPtr u64 @8, zcullMode @16}, 24 bytes; modes GLOBAL 0, NO_CTXSW 1 (tables reset at a context switch), SEPARATE_BUFFER 2 (tables and buffer saved and restored) [O: src/common/sdk/nvidia/inc/ctrl/ctrl2080/ctrl2080gr.h:575-620].
- NON_PRIVILEGED, ROUTE_TO_PHYSICAL, DUAL_CLIENT_LOCK on `hClient` (flags 0x90348) [O: src/nvidia/generated/g_subdevice_nvoc.c:9437-9450; src/nvidia/src/kernel/rmapi/rmapi_specific.c:133-161]. `hClient` must be the calling client for a non-kernel caller.
- The handler runs in GSP-RM; the open tree has no body for it. It takes a VA and a mode, no length. Nothing in the ABI lets RM check that the range is mapped.
- **Owner.** The binding is the GR context's: `kgrctxFromKernelChannel` gives a channel's own context or its TSG's [O: src/nvidia/src/kernel/gpu/gr/kernel_graphics_context.c:52-87]. The context keeps one ZCULL VA per VA space (`zcullCtxswBuffer.vAddrList`), dropped when the last channel of the TSG on that VA space goes; a client-mapped buffer is only forgotten, never unmapped by RM [same file :2294-2340, :2434-2479].
- **Size.** What FECS saves is the engine-context property of `GRAPHICS_ZCULL` (engine id 8) of `NV0080_CTRL_CMD_FIFO_GET_ENGINE_CONTEXT_PROPERTIES`: 0x78600 bytes, alignment 0x1000 on the TU106 [caraxes/reference/rtx2070/kmd-controls-2026-09-26.tsv:141]. The guest gets the same answer and sizes its buffer by it (native: 0x78600 asked, 0x80000 allocated, kind 0x6, mapped, then BIND mode 2 [matrix/traces/610.57.04/egl-xlib.tsv:1258-1278]).
- **Fault.** A save into a VA that is not mapped is a GR MMU fault of that context: host Xid 31 naming the device's pid, RC of the guest's channel. This is the risk of the change.
- Both guests bind on a channel that already runs, and unbind with {mode 1, VA 0} before they free it [C151, C155]. RM handles the running context itself; the device idles nothing.

## Design

- **Record** (server thread, registry): the last BIND per guest GR context owner (the guest TSG, or a bare channel), resolved from the embedded hClient/hChannel; dropped with that object. The guest is answered NV_OK as before.
- **Apply** (shadow worker, `zcull::Leases` in each `ShadowVas`): one lease per host TSG, as ordered jobs of the shadow root.
  - Bound only while every byte of `[va, va + size)` is a mirrored guest leaf of the shadow VA space (set A: VM-owned memory; never set B, the fence, a host-private page). Size and alignment are the host's engine-8 answer.
  - Host call: the same control, mode 2, the guest's VA, with the device's own client and host channel; confirmed by `GR_GET_CTXSW_MODES`.
  - Applied before the guest's control is answered: the boot model plans the root, hands the lease to the worker and waits. A range still not mapped then waits, and every applied plan looks again; the Windows KMD binds before the device sees the buffer mapped (86 of 100 binds in W5), and the bind follows 0.1 to 0.2 s later, before the ring that brought the mapping is forwarded.
  - **Before any unmap** that touches the range (a changed leaf, a refused split's whole run, a region freed whole, the teardown) the shadow takes the binding back: BIND {NO_CTXSW, VA 0}.
  - A refused host BIND, or one the GET does not confirm, is taken back and not retried for that request: NO_CTXSW as before, one WARN line.
- **Never onto a stale image.** In mode 2 a restore loads what the last save wrote. A context that ran in NO_CTXSW since that save, or another host context, must not load it. So one guest request is applied to one host context, once: a binding taken back before an unmap is not bound again, and a host context built anew (after its TSG's last host channel went, or a deferred eviction) is not bound to the same request. Only a changed guest BIND (another VA, or unbind then bind) is a new request; the buffer is then the guest's to have prepared, as on a real card.
- **Lifetime** (mirror):
  - host context not built yet: the record waits and the first build commit applies it; the channel's first ring waits for the job;
  - guest rebind: the new VA replaces the lease (the old range is taken back first);
  - guest unbind (mode 0 or 1): taken back before the control is answered (the worker is waited for): the guest frees the buffer next and may reuse its memory. The same for a rebind's old buffer. GLOBAL is never sent to the host;
  - several channels in one TSG: one lease; it names any live host channel of the TSG and moves to another member before its channel is freed;
  - host channel free: taken back before the TSG's last host channel is freed, the worker waited for;
  - ring migration (`FIFO_UPDATE_CHANNEL_INFO`): the host channel and its context stay, so does the lease.
- **Log**: one line per applied, refused or taken-back binding; the `preemption:` lines read the host's modes and show `zcull 0x2` once bound; an exit summary line.

## Measurements (2026-10-13)

Runs under `/mnt/vmstore/caraxes/zcull-2026-10-13/` (`W*`, `L*`; device logs in `alpha-2026-09-27/windows-plain/<run>/`). Windows: stock 617.14, the scored settings of C158. The host ran another project's builds all day (load average 6 to 37); the load is given where it was read.

### Depth probe (the unchanged `d3d11-depth-timing.ps1`, 1024², median of 8, us)

| layers, order | native | off, W1 (df30ffd3) | on, W2 (48483ef1) | on, W4 (09859adb) | off, W6 (cda3f57c) |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1, nearest-first | 6.4 | 6.688 | 6.560 | 6.192 | 6.672 |
| 16, nearest-first | 13.1 | 23.120 | 13.456 | 13.104 | 14.192 |
| 64, nearest-first | 35.1 | 77.296 | 35.440 | 35.104 | 35.152, 35.136, 35.216, 34.880 |
| 64, farthest-first | 338.9 | 339.968 | 339.760 | 339.840 | 339.888 |

- Every image and statistics gate passed in every arm.
- **The binding's effect is not shown.** W2 and W4 (on) had no slow sample in 32 (16 and 64 layers); W1 (off, 11:21) had 16 of 16 slow; but W6 (off, 16:25, the final binary) had only 2 of 40 slow (24.0 us at 16 layers, 76.4 us at 64). A sample is slow or fast as a whole: the gap appears when another context runs between the depth clear and the draw, and that happened always in W1 and almost never in W6. What ran then is not known (the host desktop, or the device's own TSG preempts at a BAR1 pool barrier: 64 to 108 barriers a session). The test needs the same forced context switch in both arms.

### Fire Strike (graphics score = 230 x harmonic mean of the two graphics tests)

| run | binary, binding | load | graphics | test 1 fps | test 2 fps | outcome |
| --- | --- | --- | ---: | ---: | ---: | --- |
| W1 #1 | df30ffd3, off | 12 to 15 | 5432 | 19.08 | 31.01 | complete |
| W1 #2 | df30ffd3, off | 12 to 17 | 5497 | 19.18 | 31.70 | complete |
| W3 #1 | df30ffd3, off | 6 to 8 | 5945 | 20.62 | 34.62 | complete |
| W6 #1 | cda3f57c, off | 16 to 19 | none | none | none | did not start: 3DMark hung in its system scan |
| W2 #1 | 48483ef1, on | 8 to 9 | 0 | 19.64 | none | test 2's process did not start |
| W2 #2 | 48483ef1, on | 7, then 18 to 21 | none | none | none | TDR 12:11:35, guest lost |
| W4 #1 | 09859adb, on | 10, then 28 | none | none | none | TDR 13:03:49 (47 s into the combined test), guest lost |
| W5 #1 | 571524ad, on, trace on | up to 22 | 5111 | 16.52 | 33.95 | complete, not scored (trace and recorder on) |
| W5 #2 | 571524ad, on, trace on | up to 10 | none | none | none | TDR 99 s into the run (in test 1), guest lost |

- No scored run with the binding on completed: its effect on the score is not measured. Off, the score moved 5432 to 5945 with the host load.
- Three TDRs in five runs with the binding, none in the three complete runs without. W5 #2 had no load spike. The binding causes or exposes them.
- W6 (off): 3DMark's SystemInfo timed out after 90 s at its start (16:31:33) and the run then sat in "Systemdaten werden abgerufen" from 16:37:51 until the session's end, 19 min; no TDR, no host line, the guest answered SSH and shut down cleanly. Other sessions on this image from 15:52 on, without this branch, logged a CANCEL after test 1, `monitoring failed to initialize` and a physics workload that `did not salute`. So 3DMark on the image is unreliable since about 15:50. Before that it took three unclean shutdowns from the TDR sessions (12:20, 13:17, 14:17); whether they are the cause is not established.
- TDR: `nvlddmkm` event 153 three times (Resetting, Reset, Restarting), then the KMD initialises GSP again; the guest then stops answering SSH (W2: four `WATCHDOG` live dumps, one a minute, 12:11 to 12:14). The session's stop was an unclean shutdown for Windows (Kernel-Power 41); the image booted again each time.
- **Cause: not found.** The W5 trace up to the reset (device time 683.30 s): no host Xid, no guest RC note, no control answered with an error in the last 25 s, no refused or taken-back binding; the test's context (chid 44, host TSG 0x80008b61) was bound at 648.04 s, 0.16 s after the guest's BIND. The reset sequence starts at 683.22 s (three `fifo 0x1111`, two FREE, display AUX). A mirrored channel with a private USERD leaves no submission in the trace, so the channel that timed out is not in it.
- W2 #1: 3DMark logged `Workload did not salute properly. Response: NO_RESPONSE` after 60 s; the device built no context between test 1's teardown and the physics test. Same signature as the abort of C174/C175 (`windows-aborts-2026-10-06.md`), whose cause is open; not shown to be the binding.

### Linux B (615 guest; `guest-smoke-graphics.sh`, 1280x720)

| run | binding | load | glmark2 build fps | vkmark, two runs | glmark2 |
| --- | --- | --- | ---: | ---: | ---: |
| L1 (df30ffd3) | off | about 8 to 11 | 2398 | 2070, 2509 | 2257 |
| L2 (cda3f57c) | on | 20 to 37 | 1240 | 1517, 311 | 82 |

- **Not a valid comparison:** L2 ran under three times the host load, and its frame times jump between scenes (0.4 ms to 18 ms). It needs a repeat on a quiet host, with a second run with the binding off beside it.
- L2: 19 binds, all at once (the buffer is mapped at the BIND: 8 leaves of 64 KiB at 0x4290000, as on a native card), all taken back before the channel's free; 0 guest Xid.
- The night's kick-smoke was not run.

### The guards on the card

- Coverage: 86 of 100 Windows binds waited for the mapping (W5) and were bound when it was complete (121 leaves of 4 KiB VRAM, kind 0x6); Linux binds found it mapped.
- Take-back before a shadow unmap: once (W5, chid 51, `[0x79ef000, 0x79f8000)` of `[0x797f000, 0x79f7600)`), 414 us.
- Take-back at the guest's unbind: 74 to 88 a session, 0.26 to 0.73 ms; before the last host channel's free: at every mirror reset and 19 times in L2.
- Host calls: BIND 0.29 to 1.0 ms, take-back 0.26 to 2.8 ms. Refused host calls and the stale rule were never seen on the card (unit tests only).
- Host: no kernel line of any device pid in W1 to W6, L1, L2. Host reads added: `FIFO_GET_ENGINE_CONTEXT_PROPERTIES` of engine 8 on the device's own host device (once), `GR_GET_CTXSW_MODES` on its own channels (after each bind).

### Before it can be the default

- The depth probe shows its gain with the same forced context switch in both arms.
- Fire Strike completes with it on, several runs in a row, and the TDRs' cause is known.
- Linux glmark2 and vkmark off and on, on a quiet host, show no loss.
- The four-guest gate passes with it on.
- Next looks: which channel stops progressing (host GPGet and fence of every mirrored channel at the first `fifo 0x1111`); the same test with only the benchmark's context bound; the contents of a recycled buffer at the bind (consecutive Windows contexts get the same VRAM for their buffers: one address 20 times in W4).

## Not covered

- `GR_CTXSW_ZCULL_MODE` (0x20801205, RM-owned buffer) stays recorded only; no guest trace has it.
- A ZCULL BIND inside a deferred API (class 5080) is not decoded; both guests send the control directly.
- A host context built anew for a guest context that keeps its binding stays in NO_CTXSW (the rule above); a real card keeps the context and its binding across the guest's evict and promote.
