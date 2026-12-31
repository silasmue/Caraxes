<!-- SPDX-License-Identifier: MIT -->
# Windows 3DMark investigation, 2026-10-04

- Goal: verify a complete Windows 3DMark workload, then reduce submission and completion overhead. Diagnose Steel Nomad separately when it faults.
- Leandro VFIO baseline: `dev` at `dff996e3`. Worktree: `/var/lib/leandro/vfio/wt-windows-3dmark`, branch `codex/windows-3dmark-2026-10-04`.
- Leandro v1 was reviewed first: clean `main` at `73eb298`. No v1 edits or VM starts.
- The original Leandro VFIO checkout contains unrelated work in the screenshot tool and diagnostic work in `grcapture.rs`/`mirror.rs`. The diagnostic patch was preserved and incorporated only in this worktree. Original patch: `/var/lib/leandro/vfio/windows-3dmark-2026-10-04/inherited-diagnostics.patch`.

## Evidence before changes

- Latest completed diagnostic run: `windows-plain/C134-gr-consumed-image`.
- Steel Nomad still causes host Xid 31: graphics GCC constant-cache virtual read at VA 0. This is not a completed performance baseline.
- Final macro 0 reads MME DMEM `0x57`/`0x56` and emits constant-buffer selector B/C (`0x2384`/`0x2388`). The trace does not establish the DMEM values or the pointer's origin.
- Capturing only direct `DMA_READ` methods misses macro-generated reads and `DWRITE` initialization.
- Private GPPut was published before capture. An active GPU channel could consume and release pushbuffer storage before it was recorded.
- Channel 58 migrated from 8192 to 65536 GPFIFO entries before the fault. The old `fwd_put` cursor was reused for capture of the new ring, skipping its prefix.
- Startup MME images can differ from the final image. The inherited diagnostic retained only 24 dwords per startup call, which can omit initialization instructions.

## Changes under validation

- Retain the installed startup macro image up to the next known macro start or first uncaptured word, within the existing 16K-word MME RAM bound.
- Snapshot direct DMA source payloads, at most 64 words each. These are CPU observations before publication; pending GPU producers can change them before DMA executes.
- Capture both private rings before publishing either sampled CPU submission. Each ring uses its own published cursor; publication reuses the captured snapshot.
- Mark fault cutoff uncertainty while a migration remains in flight. No production MME or constant-buffer initialization fix is justified yet.

## Lessons from v1

- V1 directly maps native host submission registers after setup. V2 can reduce mediation only after its shadow mappings and context state are ready.
- Preserve shared DMA aliases and explicit ownership. Never copy GPU-owned USERD fields into CPU submissions or vice versa.
- Measure interrupt/completion tails separately from host doorbell latency. V1's event delivery changes mattered substantially to desktop frame time.
- V1's historical 99% native offscreen glmark2 result excludes presentation and is not a Windows or 3DMark baseline.

## Validation and next steps

- Device tests: 863 passed, 1 ignored. Release binary `vfio-user-nvgpu-gr-before-publish-ff8a6bc5`, SHA256 `7725a9e9905671b4d5826fbc138f6a68cc0f781bdef9ccb3bf8c0b9c641b8258`.
- `CH_SCORED=1` selects a measurement configuration in `run44.py`: capture, profiling, launch timing, semaphore diagnostics, access trace and host-control recording off. `gpu-up.sh` accepts `WIN_GPU_TRACE=0` to omit the trace file. Diagnostic defaults remain unchanged.
- First performance A/B candidate: `LVFIO_INTR_DIRECT=1`. C118 measured raise-to-MSI p50 15.4 us and p99 4.53 ms; direct completion can remove a reactor wakeup, but delays awaiting guest ACK remain.
- Hardware testing: one host-backed Windows VM, host driver remains bound, existing RAM/VRAM/BAR1 floors enforced. Stop the backend on its first new host Xid.
- First establish exact startup/migration evidence and verify D3D12 compute/readback. Change GPU state only with a supported cause.
- Once Steel Nomad completes correctly: fixed workload, resolution, VRAM, vCPU count and driver; interleaved A/B runs with tracing, capture, profiling, semaphore diagnostics and launch histograms disabled.
- Record scores/FPS, frame-time tails, backend/guest CPU, traps, interrupts and host errors. A faster incomplete or incorrect render is not an improvement.

## C135 result

- `C135-gr-before-publication`: host-backed Windows booted; D3D12 compute gate exited 0 and verified all 256 readback words.
- The retained 3DMark input is `SteelNomadGt1LoopDXLT`, DX12, `gt1_light_stress.json`, windowed, 20 loops. It is a stress-test reproduction, not a normal score benchmark. The diagnostic used a 180-second process timeout.
- Steel Nomad reproduced GCC read VA 0 on channel 54. The watcher stopped the backend at its first observed Xid; three Xid 31 records arrived before teardown completed. Guest and backend are stopped; host FB returned to 809 MiB used / 6971 MiB free.
- Startup macro 27 received `[0x56, 0x7105000]` and `[0x57, 0]`. Windows supplied a nonzero CB address. The captured macro body has only two words, so its effect on MME DMEM remains unknown.
- 54 of 64 startup image lengths are incompatible with complete 96-bit groups. Raw instruction upload pointers and payloads must be retained before deciding pointer units or interpreting overwritten code.
- Added bounded raw uploads with their observed `SET_MME_VERSION`, plus recent root-table selector/data and visibility methods. Root tables are an additional constant-buffer path, separate from direct CB binds.
- `gr <chid>` written to the existing `device-ctl` file prints a retained capture snapshot. Requires `LVFIO_GR_CAPTURE=1`; no RC is needed. Use only in a diagnostic run.
- Added `tools/windows/d3d12-render.ps1`: offscreen root-CBV and descriptor-heap-CBV graphics, two colors and full pixel readback; hardware validation pending. This uses this repository's test conventions and verified Microsoft ABI declarations.
- No production GPU-state fix or performance improvement is claimed. The main checkout and Leandro v1 remain unchanged.

## C136 progress

- `C136-d3d12-cbv-raw`: stock Windows driver, host-backed RTX 2070, Cloud Hypervisor, 8 vCPUs / 8 GiB RAM / 4 GiB guest VRAM. Capture and profiling enabled; not a scored run.
- The graphics gate initially failed before submission because its descriptor-heap IID contained a typo. Fixed the IID and checked all interface IDs against Microsoft headers.
- The corrected gate exited 0: root CBV and descriptor-heap CBV each rendered two frames. All four readbacks contained exactly 1152 triangle pixels and 2944 clear pixels; updating the CB changed exactly 1152 pixels. No WARP or swapchain.
- Live desktop channel 22 raw uploads establish MME64 group units: pointer `0` / 30 dwords, `0xa` / 6, `0xc` / 9. Fixed capture normalization and bootstrap bounds to use three dwords per group. Raw pointers remain unchanged.
- Macro 27 is six dwords and writes `DMEM[LOAD0] = LOAD1`. C136 initialization supplies `0x56 = 0x14c50000`, `0x57 = 0`. The previous two-dword reconstruction was incomplete.
- Fixed C597 inference after an exact binding to another owned class. C5C0 Falcon methods and NV902D upload methods overlap graphics offsets and must not change retained C597 state.
- The ring migration keeps the existing host channel and TSG. C135 has no intervening channel free/rebuild; the trace does not support a context recreation as the cause.
- Latest device tests: 867 passed, 1 ignored; both integration tests passed. Release binary `vfio-user-nvgpu-mme64-a84fe706-cap`, SHA256 `70e7cc36acc3ce202d7fbdc0228e21f4e74ca3ef3e30289c22f31326fe3365de`.
- The normal 3DMark UI starts through Steam (`steam.exe -applaunch 223850`); direct execution showed a Steam connection error. Initial capability collection exceeded two 15-second timeouts before the UI appeared. This setup delay is separate from benchmark FPS.
- Scheduled test wrappers now hide their PowerShell windows to avoid obscuring the benchmark. Artifact UI helpers require the 3DMark window to own the foreground before clicking.
- First scored A/B: baseline versus direct completion only. Audit found coalesced exact-mode rearm writes currently count as one toward the 256-rearm host-hint storm guard; fix and validate that accounting before a rearm-eventfd A/B.

## MSI rearm accounting and installation checkpoint

- `900b4230` adds bounded `rearm_count(writes)`: one MSI decision per wake, actual coalesced write count for the host-hint storm guard, zero no-op, saturating counters. Trapped rearm remains count 1.
- Six tests cover batched withdrawal, threshold boundaries, real device vectors, zero/overflow, exact-mode direct completion ordering/races, and the exact eventfd callback while the Device mutex is held. Full suite: 873 passed, 1 ignored; both integration tests passed.
- Release binary `vfio-user-nvgpu-rearm-900b4230-cap`, SHA256 `fddde4fdf5c83815e9ffa5a97aa8448101431dfec88be86fa1436799c2ce5f8a`.
- C136 stopped cleanly after a D3D11 three-frame readback pass. `check-ch.sh`: all pass; no host Xid, no guest RC, no shadow collision/fence refusal. Host FB returned to 809 MiB used / 6971 MiB free.
- Fire Strike's files exist, but 3DMark reports the DLC as not installed. Installation was queued through its UI. Cloud Hypervisor's tap has no host NAT and DNS times out.
- `M137-3dmark-install` is a QEMU maintenance boot without the synthetic GPU, using the existing user-network NAT to finish Steam's installation. No host firewall/NAT changes. Windows updates paused until `2026-10-11T19:44:53Z`, automatic driver installation excluded, CBS and Windows Update have no pending reboot. Then return to Cloud Hypervisor for GPU measurements.
- No completed 3DMark score or measured speedup yet. Diagnostic corrections and successful graphics gates establish a narrower, reliable starting point.

## C138 Fire Strike baseline

- Steam completed the Fire Strike installation in M137. The maintenance VM was stopped before the host-backed Cloud Hypervisor boot.
- C138: same RTX 2070, stock 617.14 driver, 8 vCPUs / 8 GiB RAM / 4 GiB guest VRAM. Binary `900b4230` above; direct completion and rearm eventfd both off.
- `CH_SCORED=1` disables investigation features. Automatic scanout PNGs were manually disabled before measurement; later harness starts skip arming them in scored runs (`a89a67d9`). No GPU trace file.
- Fire Strike 1.1, preset P, 1920×1080, fullscreen, VSync off. Executed sets: GT1, GT2, Physics, Combined. The demo toggle was off. SystemInfo scan and monitoring were on.
- Completed local scores: overall **5888**, graphics **5590**, physics **11531**, combined **4413**. FPS: GT1 **19.665331**, GT2 **31.817068**, physics **36.609074**, combined **20.529837**.
- The UI warning says the score was not verified online. The guest has no Internet; this is not a failed workload. Do not present this as an online-validated score.
- D3D11 readback and root/heap-CBV D3D12 graphics gates passed before the benchmark. No host Xid during the run or clean shutdown. Trace-dependent health checks are unavailable in a scored run; `95cec5bc` reports them as SKIP and still rejects missing traces in diagnostic runs.
- Host samples include loading and unloading. GT1/GT2 mean GPU utilization was about 60%, peaks 97%/95%, boost up to 1860 MHz. Earlier low-utilization snapshots were primarily loading or Physics. These samples do not establish the render-only bottleneck.
- A separate host build was active before launch. No native Windows baseline exists. This single run establishes a reference, not a repeatable speedup.
- Artifacts: `/var/lib/leandro/vfio/alpha-2026-09-27/windows-plain/C138-3dmark-baseline/`. Result SHA256: `ddd20e3799bf5870338f1d222c76aee87ce620d81c2bfd0a103e0e580bf26f75`. Raw result archives contain machine/licensing metadata; publish only selected benchmark fields.
- Diagnostic fixes `41116bfa` / `151163c1` retain all 11 legacy COUNT_OLD bits and bounded raw provenance for unexpected graphics bindings. Full suite after these changes: **876 passed, 1 ignored; 2 integration tests passed**. C138 uses the unchanged `900b4230` binary for the flag A/B.
- C139 boots the same binary with direct completion alone. Next comparisons: direct completion, rearm eventfd, then monitoring on/off while preserving SystemInfo scanning. Read-only PMGR controls `0x2080a613`/`0x2080a612` accumulated about 41 s under the Device lock during the entire C138 session; this is a candidate, not yet render-only attribution.

## C139 and rendering checks

- C139 direct completion only completed all four Fire Strike workloads: overall 5941, graphics 5647; GT1 19.866365 FPS, GT2 32.135181 FPS. Compared with C138: about 1% higher graphics score, one sample each. This does not establish a repeatable gain.
- One host scanout snapshot was requested during GT1 but produced no image. The scored run has no trace explaining the refusal; record this probe as a measurement caveat.
- A separate DDA/NVENC recording started before another Fire Strike run. The encoder produced 1917 frames over 81.77 seconds, then DDA returned `0x887a0026` when the benchmark changed to exclusive fullscreen. This first clip is not proof of an animated 3D scene. The capture now restarts after display transitions and checks total recorded duration.
- That recording attempt's Fire Strike workloads still completed (overall 5890); this is a functional run with extra encode overhead, not a scored A/B sample.
- `f1a210b0` makes detailed Device-lock statistics optional (`LVFIO_DLOCK_STATS=0`), including software-part timers and per-piece aggregation. Default diagnostics stay on. Scored mode defaults off; an explicit `CH_DEV_EXTRA=LVFIO_DLOCK_STATS=1` permits a same-binary A/B. Validation: 881 device tests passed, 1 ignored; 2 integration tests passed. Release SHA256 `f79b419722611f4ec79eb1b340c1be592750c4ba81b943d234fd622064915182`.
- A later recording recovered from fullscreen transitions: six segments, 180.03 recorded seconds. GT1 shows changing camera positions and an advancing benchmark frame counter; GT2 also shows a rendered scene. Reviewed images show no obvious corruption, without a native pixel reference. Capture FPS is encoder delivery, not benchmark rendering FPS; transitions leave gaps.
- Motion artifacts: `/var/lib/leandro/vfio/windows-3dmark-2026-10-04/FireStrike-motion-20s.mp4`, `FireStrike-rendered-gt1.mp4`, `FireStrike-rendered-gt2.mp4`, and `FireStrike-rendered-segments.json`. These are real guest DDA captures encoded with NVENC.
- That functional run completed all four workloads: overall 5685, graphics 5455; GT1 19.32626 / GT2 30.695971 FPS. Recording adds work, so exclude it from performance comparisons. C139 stopped cleanly with no host Xid; available health checks passed, trace-dependent checks skipped. Its full-session log contains 23 ERROR lines; this is not a claim of error-free operation.

## C140 result and diagnostic savings

- Warm repeat: overall 5497, graphics 5453, physics 6905, combined 4419; GT1 19.835596 / GT2 29.468491 FPS. Graphics improved from the first C140 sample but stays below C139; CPU Physics changed substantially. No repeatable statistics-off gain is established. Host memory clock 7000 MHz; graphics boost reached 1860 MHz. The available samples include load/unload periods.
- C140 stopped cleanly with no host Xid. Available health checks passed; RC/other trace-dependent checks remain unavailable. Full-session backend log: 21 ERROR lines.
- `17c9c834` skips successful legacy RPC FNV fingerprints and normal receive/control/send descriptions when the device has no trace sink. Failures, reply bytes/cache flags, host calls and queue/continuation ordering are preserved. With lock statistics off, RPC timing/key setup is also skipped. Standalone models retain diagnostics; an initially enabled sink still formats notes if the disk-space guard later stops it.
- Validation: 885 device tests passed, 1 ignored; both integration tests passed. Release `vfio-user-nvgpu-rpcdiag-17c9c834-cap`, SHA256 `385567ee7e542350c7ebcc2da3eb7dbe9b71c4f4e11b1ce039490214bdaa1bbe`. Graph update completed. GPU qualification of this new binary is pending.
- C141 compares compression slice against C140 using the unchanged `f1a210b0` binary and other GPU settings. Host granted physically based compression coverage for all 4096 MiB; D3D11 and both D3D12 CBV pixel gates passed. Animated-render and scored results are recorded below. Coverage does not prove actual compressed PTE use or compression ratio.

## Compatibility follow-up

- ZCULL: guest separate-buffer mode 2 is acknowledged but dropped; measured C139/C140 host mode values remain 1 (no context save/restore). The current comment claiming GLOBAL mode is inaccurate. This is a compatibility discrepancy, without measured FPS causality. The bounded translation needs embedded client/channel ownership, host-sized aligned buffer coverage/access/kind, synchronization and lifetime proof.
- Internal TU106 memsys reports 8 LTCs × 2 LTS while public/native reference reports 32 total LTS. Corrected to 8 × 4 in `2951830f`; the regression compares the serialized internal reply against the tracked native public capture. The full audit and source/trace references are in `/var/lib/leandro/vfio/windows-3dmark-2026-10-04/zcull-capability-audit.md`.
- Windows BAR2 memfd stays off for the current comparison. C80 previously faulted on stale PTEs; the documented synchronization fix must be checked against current re-plan paths before another qualification. Its large trap count alone is not sufficient to enable it.

## External RTX 2070 orientation

- Public valid Fire Strike 1.1 results for desktop RTX 2070: [22409 graphics points](https://www.3dmark.com/fs/31401213) at 1845 MHz peak / 1750 MHz memory; [23663 graphics points](https://www.3dmark.com/fs/30795799) at 1860 MHz peak / 1750 MHz memory. These are independent systems, not a controlled native reference for this host.
- C139's 5647 graphics points are about 24–25% of those examples. The current Windows graphics gap is large; direct completion alone did not explain it.
- A [24650-point result](https://www.3dmark.com/compare/fs/18768236/fs/17442968) reports GT1 117.91 / GT2 98.23 FPS, with higher core and memory clocks (2010 / 2001 MHz); treat it as an overclocked example, not a stock target.
- Compare the graphics score for optimization; the overall score also includes CPU Physics and Combined. User priority: visible, correct motion and stable completion first. A later provisional goal of 18000–21000 graphics points is an optimization target, not a prediction or a native-speed claim.


## C141 compression result and shared fixes

- Release after both shared fixes: `vfio-user-nvgpu-bar2lts-aea21d77-cap`, SHA256 `177c299fc1d5572467d3a176f2f17fbee9b81880f2e65d693e4c11ac223b8f55`. Also includes `17c9c834` RPC diagnostic savings. Graph update completed: 38436 nodes / 67343 edges. C142 starts with BAR2 memfd off and the C141 compression/direct/rearm settings for initial hardware qualification.


## C147 depth qualification and recording cost

- Same scored C145 binary/settings, stock 617.14; device status OK / error code 0. Owned depth probe SHA256 `5bbf319251346893b9407ed83804baf9421634a7eadae116b6687a76e3b25e0e`; compile/ABI checks and all nine selected hardware cases passed, eight measured samples each. Every case first passes four full-image depth/order controls; pipeline statistics are a separate untimed pass.
- At 1024²/64 instanced layers: nearest-first LESS/write median **77.296 us**, 294912 PS invocations; farthest-first **339.888 us**, 18874368 invocations. Depth-disabled orders are **304.384/303.920 us**, also 18874368 invocations. The one-layer depth baseline is **7.664 us**. Early depth rejection works in this owned batch. These results do not measure hierarchical-Z retention across contexts or explain Fire Strike by themselves.
- C144's `LVFIO_RECORD_HOST` is inside the recorded control timing. The old encoder formats every request/reply byte with a temporary string before trimming zero tails, including all-zero large requests. Replaced it with zero-byte-tail scanning and direct hexadecimal output, preserving the exact table format. This reduces diagnostic work; scored runs already disable recording. No production FPS gain is claimed.
- Encoder tests preserve empty/all-zero data, both nibbles including a low zero nibble, all 256 final-byte values, and a 54352-byte zero request through the actual parser. Validation: 11 focused recorded tests; **890 device tests passed / 1 ignored**, both integration tests passed. Graph update: 38445 nodes / 67353 edges. Hardware binary is still `aea21d77`.
- Topology audit decodes the actual C144 replies: three active GPCs, 18 TPCs and 36 SMs, with all shared SM-order fields matching the native capture. No reduced topology or partition mismatch was established. Unsupported internal PPC masks remain a compatibility uncertainty; per-draw physical SM occupancy is unmeasured. Details: `windows-shader-width-audit.md` in the artifact directory.


## C148 completed attribution

- Same scored `aea21d77` backend/settings, stock Windows 617.14; device status OK / error code 0. Standard three-frame D3D11 pixel gate passed. Device creation took 477 ms, resource creation 17 ms.
- Complete Fire Strike with hardware monitoring off, SystemInfo scanning on, demo off: overall **6063**, graphics **5740**, physics **12109**, combined **4574**; GT1 **20.050035** / GT2 **33.055027** FPS. Interval: 02:53:43.927–02:56:53.768 CEST, Oct 5. Result SHA256 `be2e28c334a1641c45328da8c91a4f2f14fd81868258178342ea2b72a4268ebf`. No foreground automation, profiling or recording during rendering. Graphics differs by only **0.28%** from C145's monitoring-on 5724; this single pair establishes no convincing gain. Monitoring was restored, confirmed in `C148-systeminfo-monitor-restored.png`.
- Finished the missing 1024² zero-loop integer-PS baseline: **8.176 us**, 294912 PS invocations, all image/query gates passed. This completes the six heavy-shader cases across C147/C148.
- Owned dependent-texture probe: eight cases passed two independent full-image seed gates, depth/order controls, separately measured pipeline statistics and eight timed samples. SHA256 `19c1dd5d5ceb1edacd949cfdece5b858fcfa1dc82ca7484d5e84df06e9260c12`. R32_UINT, one nearest depth-tested instance; runtime loop count and loaded data control subsequent addresses. Allocation size is addressable capacity, not measured residency, unique bytes touched or peak bandwidth.

| Size | 4 MiB / 1 load | 4 MiB / 16 loads | 64 MiB / 1 load | 64 MiB / 16 loads |
| --- | ---: | ---: | ---: | ---: |
| 256² | 8.880 us | 26.624 us | 8.160 us | 123.392 us |
| 1024² | 40.960 us | 232.384 us | 131.072 us | 1805.264 us |

- Owned tessellation probe: six cases passed complete color/coverage gates, queries and separate actual HS/DS statistics. SHA256 `9f64f27cf1b630be731143e8fb844a14fcd8ec48bc5265bf3312814307d39b3c`. One three-control-point patch; factors 1/8/32 produce 3/90/1243 DS invocations and 1/96/1536 clipping primitives. GPU medians: 256² **3.696/4.064/4.976 us**, 1024² **8.320/9.472/10.304 us**. This proves this path works; a single patch does not measure dense-geometry throughput or explain Fire Strike.
- The display-name tool found `Leandro VFIO RTX 2070` already present; Apply preserved it. DriverDesc/CIM Name remain NVIDIA GeForce RTX 2070, as expected. No new branding change is claimed.
- Clean C148 stop at 03:05:56 CEST, no observed host Xid. Available general checks passed; trace-dependent checks skipped. Full-session backend: 18 ERROR notes. Summaries and exact outputs: `C148-texture-heavy-summary.json`, `C148-tessellation-summary.json`, and `windows-plain/C148-texture-monitoring/` in the existing artifact locations.

## C149 without the recorder confound

- Saved launch configuration confirms PROFILE on, trace/recording/automatic dumps off, same `aea21d77` binary and GPU settings. Standard D3D11 three-frame pixel gate passed. Private artifact launcher preserves the normal launcher; its two optional controls suppress recorder injection and auto dumps.
- Passive GT1 images at 03:20:12.608 and 03:20:27.595 CEST show changed camera positions and counters, frames 165→448 / time 8.77→23.77 s. GT2 at 03:21:12.599 shows frame 679 / time 15.74 s. Estimated render starts: GT1 03:20:03.83, GT2 03:20:56.86. Phase images support approximate interior intervals, without native pixel-reference validation.
- GT1 snapshots 17→18, 03:20:13.899–03:20:29.100: **513 calls each** of A612/A613, **3.514 s** enclosing control time versus **3.493 s** nested host time. GT2 20→21, 03:20:59.503–03:21:14.705: **541 calls each**, **2.911 s** control versus **2.751 s** nested host. Most of this cost survives disabling recording and occurs inside host RM. These groups overlap and must not be added as exclusive stalls.
- BAR2 synchronization costs 251.5 / 347.8 ms in those intervals. Posted-to-rung costs 78.8 / 136.7 ms; rung handling 110.9 / 240.6 ms. Host samples during GT1: GPU utilization 94–96%, graphics 1860 MHz; GT2 86–94%, 1845 MHz. Memory 7000 MHz. Utilization does not measure exclusive shader work or prove the cause of the FPS gap.
- GT1, GT2 and Physics completed at **19.594521 / 32.720882 / 34.423313 FPS**. Combined is absent; overall score is zero. Exclude the incomplete run from score comparisons. Result interval 03:19:24.641–03:22:26.303 CEST; SHA256 `1b6bbd5c192202a4be082f824bc0c3a28e6e6c73fe803dc4e35c34da45c528ad`. A second interactive capture task began at 03:22:24.542, just before termination; a focus effect is plausible but unconfirmed. Stage all interactive tasks before full-screen rendering. SystemInfo processes can coexist with rendering; their presence must not classify a phase as scanning.
- C149 stopped cleanly at 03:27:29, no observed host Xid, 19 backend ERROR notes. Original checker failed solely because this diagnostic intentionally omitted the trace. Updated it to honor explicit `WIN_GPU_TRACE=0` in saved launch metadata, reporting trace checks as SKIP. Archived C148/C149 checks pass; a diagnostic fixture requesting trace still fails without it. Preserve `checks-original.txt` and the original session log; this correction does not supply missing trace evidence.
- Off-lock host calls need a real deferred-RPC state machine and an ordered owner of the existing RM client, including L2 flushes and large-message continuations. Taking the client away would silently skip other uses; RPC ioeventfd receive credits need separate treatment. NVIDIA also holds its GPU-group lock during these calls, so moving the user-space ioctl does not remove all contention. No asynchronous forwarding change was applied. Review: `host-control-offlock-critical-plan.md`.
- Artifacts: `C149-GT1-17-18.md`, `C149-GT2-20-21.md`, `C149-profile-attribution-owned-summary.md` and corresponding JSON; first passive image packet `C149-phase-*`, second `C149B-phase-*`. Later intervals remain unclassified unless phase evidence supports them.

## Bounded depth-state diagnostics

- Opt-in graphics capture now retains 96 recent direct observations across 27 C597 depth/ZCULL, clear and draw methods. Each records capture sequence, GP index, subchannel and the accepted SET_OBJECT provenance at submission; another owned class cannot be interpreted by its matching numeric offset. Cutoff filtering uses capture sequence, including wrapped GP indices.
- Reports distinguish exact and inferred C597 bindings, count whole-capture evictions and state that macro-generated values and effective GPU state remain unknown. Existing dumps require a shadowed channel. Capture remains disabled in scored runs; no pushbuffer, register or host-control behavior changes.
- Validation: 12 focused capture tests; **893 device tests passed / 1 ignored**, both integration tests passed; release build passed. The three new regressions cover rebinding/class exclusions, bounded history with wrapped GP indices, and inferred/unbound provenance.
- C151 will use a separate non-scored capture run, recording/profile/automatic scanout dumps disabled. An artifact-only variant of the unchanged depth probe adds a bounded pause after all draw/image/query gates, before releasing its own resources. This permits channel inspection; its timings are excluded from scored comparisons.

## C152: depth rejection versus instance count

- Scored diagnostic flags all off; separate binary from `7ae5a130`, SHA256 `d9be5b0bb9d7b9e4d2c081f42a1adca35a9849bcea8eeadff58a13e99922e6af`. Stock Windows 617.14 on host 615.71.09. Unchanged Windows/native probes, no helper, no clock changes. Native sweep completed under the shared slot-A lock before Windows started. Each arm passed four image controls, actual separate statistics, two warmups and eight timing samples.

| Nearest-first instances, 1024² | Windows guest D3D11 median us | Native Linux Vulkan median us | Observed ratio |
| --- | ---: | ---: | ---: |
| 1 | 7.088 | 6.448 | 1.099 |
| 16 | 22.736 | 13.056 | 1.741 |
| 64 | 77.216 | 35.136 | 2.198 |

- IA vertices/VS invocations are 3N, primitives N, selected PS/FS invocations 294912 throughout. Increment per added instance: Windows **1.043/1.135 us**, native **0.441/0.460 us** for 1→16 / 16→64. These are finite differences within each measured pipeline, not a general linear performance model. Windows CPU issue medians remain 15.95/15.80/13.65 us, separate from GPU timestamps.
- The difference grows with submitted instances rather than staying at a fixed entry cost. It still does not distinguish coarse-Z behavior, context retention, primitive processing or compiler/driver state. Windows 617 D3D11 versus Linux 615 Vulkan is not a same-OS native control; per-draw clocks are unmeasured. No specific emulator defect or Fire Strike improvement is proved by these ratios.
- Detailed packets: `C152-depth-sweep/` and `owned-vk-instanced/depth/native/depth-sweep/`. Native returned to its 6937 MiB free baseline after every arm. Windows D3D11 three-frame gate passed, create 506 ms / render 21 ms. C152 stopped cleanly at 04:15 CEST; available checks passed, trace-dependent checks skipped, no observed host Xid, 15 backend ERROR notes.

## Verified cleanup and MME shadow diagnostics

- Fixed optional owned-GFXP failure cleanup: require successful idle when scheduling may have occurred, BIND to WFI and GET confirmation on the exact live channel before releasing backing. Unknown results retain the channel, USERD/pages, TSG, remaining buffers, slot and exclusions. Missing channel/TSG cannot stand in for successful detach. Partial release keeps its ledger for retry.
- A failed build remains teardown-only even after later buffer cleanup succeeds. Channel readiness, USERD polling, doorbells, scheduling-enable and deferred promotion respect this quarantine. Successful ordinary engine-object cleanup restores prior readiness. Earlier GFXP builds are absorbed before another member of their TSG schedules.
- GFXP remains disabled; no new VA scheme or ZCULL translation was enabled. Six regressions exercise the shared cleanup/readiness gates with injected idle, BIND, GET and release failures. Hardware has not qualified the optional path.
- Added raw `SET_MME_SHADOW_RAM_CONTROL` (0x0124) to the existing 96-event capture history: 28 scalar methods. Chronology, class binding and capture cutoff remain explicit. TRACK/PASSTHROUGH/REPLAY observations do not reconstruct tracked values or effective GPU state. No command rewriting.
- Validation: 11 GFXP-related and 13 capture tests passed; **901 device tests passed / 1 ignored**, both integration tests and release build passed. AST graph refresh completed: 38493 nodes / 67495 edges; existing header extraction limitations remain.
- Commits: `d75714d9` (diagnostics), `86a31e85` (cleanup). C153 uses a separate immutable binary, SHA256 `14d39849df55dcfebc48fb5dfd07b1aedce8cffad261e3a23235824f7ab69179`, capture/trace enabled and recording/profile/automatic scanout dumps disabled. Timings from this run are excluded from scored comparisons.


## C153: initialization shadow control

- Fresh Windows boot and three-frame D3D11 pixel gate passed: create 512 ms / render 21 ms. The diagnostic depth probe passed four full-image controls, actual IA/VS/PS statistics and timestamp completion. Its timing is not scored evidence.
- Probe channel 44 / client `c1d000ac` retains 46 observations without eviction through capture sequence 87. At sequence 17, direct MME shadow control is 0 (TRACK), followed by initial depth-test/write zeros and function 1, then shadow control 1 (TRACK_WITH_FILTER). All C597 bindings are inferred; tracked values, macro-emitted methods and effective GPU state remain unknown. This closes an observation gap, not the depth-performance diagnosis.
- C153 stopped cleanly at 04:36 CEST. Available harness checks passed, no observed host Xid or guest RC note; 15 backend ERROR notes. Probe-only evidence: `C153-probe-depth-scalar-summary.json`. Aggregate capture count includes desktop channels. A manifest-name preflight refusal occurred before any VM started and was retained separately.


## C154: same Vulkan code and shaders on Windows

- Ported the owned native probe to Windows outside the repository. Only the monotonic CPU clock and Windows include/macros differ; Vulkan commands, SPIR-V, image/statistics gates and timestamp scopes are unchanged. Cross-build with warnings-as-errors, POSIX CPU self-test and Windows CPU self-test passed. PE SHA256 `6d7749009e7550a29005976b8c4cf529f67dd7806839d59c634753b5942a73ae`; no guest helper or host package installation.
- Scored diagnostics off; backend `86a31e85` / SHA256 `14d39849...`. The 256² qualification and 1024² instance sweep passed all four full-image controls, actual separate statistics and eight measured samples per arm. Windows Vulkan exposes `Leandro VFIO RTX 2070-4G`, hardware 10de:1f02, NVIDIA driver 617.14. This is Vulkan's reported name, not a new Device Manager/Task Manager check.

| Nearest-first instances, 1024² | Windows guest Vulkan median us | Native Linux Vulkan median us |
| --- | ---: | ---: |
| 1 | 6.448 | 6.448 |
| 16 | 13.696 | 13.056 |
| 64 | 35.056 | 35.136 |

- IA/VS are 3N, primitives N, FS 294912. Readback memory is cached/coherent/host-visible, type 4 / heap 1 on both observed platforms. Windows finite differences are 0.483/0.445 us per added instance. Same-session unchanged D3D11 N64 repeats at **76.832 us**, with matching image and IA/VS/PS gates. This substantially weakens a general emulator-wide depth-rejection slowdown hypothesis. API/compiler/state, OS and driver differences still remain; no native Windows D3D11 control exists.
- These microtests do not establish Fire Strike performance, native game speed or the cause of D3D11's difference. The last complete scored Fire Strike graphics result remains **5740**. Next diagnostic compares submitted Vulkan versus D3D11 state and BIND requests without rewriting commands.
- C154 stopped cleanly; available harness checks passed, trace checks skipped, no observed host Xid, 15 backend ERROR notes. Packets: `C154-vk-depth/`, `C154-d3d64-control-summary.json`, `owned-vk-instanced/depth/windows-port/` and its independent read-only review.


## C155: Vulkan submission state and the same ZCULL discrepancy

- Unscored trace/capture run, same C153 backend. Artifact-only Vulkan derivative pauses 30 s after the first fenced full-image control; remaining controls, statistics and eight samples still passed. All diagnostic timing is excluded. Held PE SHA256 `2a1dbeac9b84060738f6d0a3ef83e3503040b61e3d01a76a53873d2cf751f9a4`; GPU commands/shaders unchanged.
- Graphics channel 48 / client `c1d000cf` / channel handle `ff04002d` is scoped separately. It retains 53 observations without eviction, with an exact C597 SET_OBJECT at sequence 15. Later direct shadow modes include PASSTHROUGH/TRACK_WITH_FILTER/REPLAY/TRACK_WITH_FILTER; depth-write 1, function 0x201 and depth-test 1 are visible. Tracked and macro-generated values remain unknown; this is not a reconstructed effective-state comparison with D3D11's inferred initialization capture.
- Vulkan also requests ZCULL BIND mode 2, VA `0x1e6000`, acknowledged without host translation. Its owned host reports mode 1 at build, after compute binding and teardown. Mode 1 / VA zero is requested at cleanup. Thus the BIND/GET discrepancy exists alongside C154's near-native Vulkan GPU timing; it is a compatibility gap, insufficient alone to explain D3D11's timing difference.
- The first capture controller refused 33 total live channels before taking GR snapshots; its actual probe completed successfully. Preserved that attempt and repeated with snapshots limited to at most 16 newly created channels, plus a 64-total guard. Five new channels were inspected; the unrelated new channel 43 must not be counted as probe graphics state.
- C155 stopped cleanly at 05:01 CEST; available harness checks passed, no observed host Xid or guest RC note, 15 backend ERROR notes. Evidence: `C155-probe-depth-scalar-summary.json`, scoped BIND/host mode files and preserved first-attempt packet. No ZCULL override, new mapping exception or command rewrite was applied.

- Separate root/games overlays on the stopped stock packet; unchanged backend SHA256 `177c299f...`, stock kernel 6.8.0-136 / open driver 615.71.09, 12 GiB RAM, eight vCPUs and a 5120 MiB GPU reservation. GPA registration, compression slice, BAR2 memfd and direct/rearm completion preserved. No guest helper or patched NVIDIA module. GNOME Wayland and Sunshine HEVC/NVENC to the host Moonlight hardware Vulkan decoder produced a visible desktop.
- The first game launch exited because SteamAPI was not ready. The second reached the temple loading screen, but no completed benchmark or moving gameplay scene was qualified. A UUID-derived 5G graphics profile was prepared with requested 720p/zero numeric quality settings. The game rewrote these to 1080p, AA 2, texture/shadow/LOD 2 and Defaults Preset 3. These numbers do not establish a named preset; this is neither a qualified lowest-settings run nor an isolated VRAM-size comparison.
- Stock kprobes in an owned trace instance captured Xwayland TID 2702 requesting **8,847,360 bytes**, flags 0, block-linear 1, compressible 0, at guest uptime 560.343105. Its paired return is **-22** at 560.346586; the NVKMS GEM allocation error appears at 560.465775. The first subsequent memory snapshot reports total/reserved/used/free **5120/209/4871/41 MiB**; later snapshots show 4908/5 and 4910/3 MiB used/free. Memory pressure is observed. Free bytes at the precise failed allocation, fragmentation and allocator overhead remain unmeasured; no allocator defect is proved.
- The failed pair's qualification snapshot reports 106 entry and 106 return hits, zero probe misses. All eight CPU buffers report zero overruns/drops. The final profile filter incorrectly expected group names; the kernel lists event names alone, so its empty output must not be treated as final zero misses. Preserve the earlier qualification evidence and fix the filter before reuse. Kprobes record the DRM handler result, not the underlying RM allocation status. Interface reference: [kernel kprobe event documentation](https://docs.kernel.org/trace/kprobetrace.html).
- Stopped the owned game scope, removed the two probes and trace instance, restored the original preferences byte-for-byte (`a821e2df...`), stopped streaming/VM/backend and removed the three exact owned forwarding/NAT rules and temporary tap. Host VRAM returned to **6937 MiB free**, with no observed host Xid; 11 backend ERROR notes remain. The initial comment-extension firewall error occurred before VM startup and was preserved; the corrected launcher removed only rules it had added.
- Packet: `linux-stock-5g-oct05/stop-summary.json`, `guest-evidence-private.tar`, settings/profile observations and decoded-window captures. Next Linux step: qualify effective settings after first device initialization, then repeat in a fresh bounded session. Windows remains first: ordinary D3D11 fully occluded draws with depth writes off/on are being prepared outside the repository to narrow the API-dependent cost. No new Fire Strike improvement is established.

## C156: fully occluded D3D11 draws

- Same scored GPU settings/backend as C154, Windows 617.14, recording/profile/capture/trace off. Owned artifact source SHA256 `68b95f6b...` adds a completed, independently validated seed at depth .05 before one hidden instanced draw. LESS depth writes off/on are ordinary API states; seed, validation and selected state bindings precede timestamps.
- Independent review caught a false-positive oracle: a broken write-zero state could reject everything and pass the hidden test. Added two fresh depth=1 positive write-zero controls, both orders, requiring last-layer images and exact PS counts. All six full-image/statistics controls pass for every GPU arm; separate hidden counters are IA/VS 3N, primitives N, **PS zero**. Two warmups and eight timestamped samples per arm pass. A CPU-only child-wrapper exit-code bug was corrected and its failed attempt retained before GPU execution.

| Fully hidden instances, 1024² | Depth writes off, median us | Depth writes on, median us |
| --- | ---: | ---: |
| 1 | 3.616 | 3.712 |
| 16 | 20.576 | 20.592 |
| 64 | 74.720 | 75.296 |

- The 256²/N1 qualification is 1.920 us. These results retain substantial instance-dependent cost with zero PS invocations; changing the write mask has little observed effect. There is no matched native Windows D3D11 baseline, so this does not establish an emulator defect, rejection stage or Fire Strike cause. A matched preseeded Vulkan derivative is being prepared; C154's existing Vulkan workload must not be substituted for this changed workload. Last complete Fire Strike graphics remains **5740**.
- C156 stopped cleanly with no observed host Xid and host VRAM back to **6937 MiB free**; 15 backend ERROR notes. The harness checker reports a failure because this session omitted its separate `probe start/status` three-frame fixture. The seven owned GPU arms passed their gates, but they do not retroactively supply that missing fixture; record the harness limitation and run the standard fixture in the next Windows session.
- Packet: `C156-d3d-occlusion/`, `owned-d3d-occlusion/` with source/schema/review/runtime hashes, controller and bounded child wrapper. Individual shaders are exported and hashed; actual GPU machine code and in-scope clocks remain unmeasured. Before/after clocks are 1410/7000 MHz outside timing. No emulator GPU-state change was applied.


## Compatibility correction: sparse GPC masks

- Commit `c3f6e0bf` separates physical TPC/ZCULL/PES queries from logical TPC-count indices. The shared TPC-to-PES map is copied from the first enabled physical GPC, including when physical GPC 0 is disabled. Current TU106 mask `0x7` is unchanged; this is a portability fix, not a measured performance improvement.
- Regression covers sparse `0b101`, dense `0x7`, bit 31, mixed high bits, all bits and zero across 610/615 host and guest layouts. Independent source review passed; full device suite **902 passed / 1 ignored**, both integration tests passed, release build passed. Graphify AST refreshed; existing vendor-header extraction warnings remain. Further capability-response issues are recorded in `graphics-capability-readonly-audit.md`, with no demonstrated link to current D3D11 timing.

## C157: matched fully hidden Vulkan and area controls

- Root built one owned C/SPIR-V workload for native Linux and Windows: final C SHA256 `5d603377...`, native ELF `a7ec7248...`, Windows PE `32ca26c5...`. An explicit depth-write visibility barrier completes before the timed LOAD pass. Six positive full-image/statistics controls include write-zero states; a separate hidden pass requires IA/VS 3N, primitives N and FS zero. Every arm validates two warmups and eight timed images. Source, raw output, hashes and interpretation received independent review.
- Same `86a31e85` / `14d39849...` backend and scored diagnostics off. The standard three-frame fixture and Windows CPU self-test passed before GPU tests, resolving C156's missing fixture for this new session. Eleven Windows Vulkan arms, eleven native Vulkan arms and five unchanged D3D11 area/repeat arms passed. Native Linux 615 and Windows 617.14 retain distinct OS/driver/compiler/CPU pacing; no native Windows D3D11 baseline exists.

| Fully hidden instances, 1024² | Windows Vulkan off / on, median us | Native Linux Vulkan off / on, median us |
| --- | ---: | ---: |
| 1 | 1.888 / 0.896 | 0.880 / 1.216 |
| 16 | 9.008 / 8.832 | 9.552 / 9.456 |
| 64 | 32.480 / 32.640 | 32.304 / 32.672 |

- N64 ranges overlap; medians differ by at most 0.55%. Tiny N1 intervals vary strongly and must not support a write-mask gain claim. This further weakens a generic emulator-wide hidden-draw slowdown hypothesis. C156's D3D11 N64 result remains about 2.3× this Windows Vulkan interval, with API/shader/state/query-placement differences unresolved. It does not identify an emulator defect or Fire Strike cause.
- Unchanged D3D11 1024²/N64/off repeats at **74.416 us**, range 74.176–75.296, within 0.41% of C156. At 256²/N64, both write states split into four samples near **5–6 us** and four near **17–18 us**; midpoint medians 11.632/11.616 describe neither cluster. The same five compiled shaders match across area choices. Target/viewport area and completed seed/readback CPU pacing change together, so this is not an isolated ROP or coarse-Z measurement.
- Matched Vulkan 256²/N64 medians are Windows **4.880/6.144 us** versus native **4.352/5.808 us** off/on, with overlapping ranges. Source and shaders are unchanged. All image/statistics gates still pass. A later ordinary-API repeated-draw/pacing control is documented outside the repository; no GPU-state override was applied.
- C157 stopped cleanly at 06:28 CEST. Available harness checks passed; trace checks skipped, 15 backend ERROR notes, no observed host Xid, host VRAM back to **6937 MiB free**. Read-only PnP confirms the existing FriendlyName **Leandro VFIO RTX 2070** with status OK; DeviceDesc remains NVIDIA GeForce RTX 2070. This is not a Task Manager label check or a new naming edit.
- Evidence: `C157-closeout.json`, `C157-hidden-vulkan-comparison.json`, `C157-vk-occlusion/`, `C157-vk-area/`, `C157-d3d-area/results/`, `owned-vk-occlusion/native{,-area}/` and critical review files. Last complete Fire Strike graphics remains **5740**. Next common-path candidate caches only sorted BAR2 live membership while preserving all comparisons, aliases and barriers; measured savings remain unknown.


## C158: stock Windows application qualification

- Candidate `e41b3551` / `521cae12...`, unchanged stock 617.14 driver, 4G/8G/8CPU, compression slice, BAR2 memfd/direct completion/rearm/pool32. Profile, trace, capture, recording and foreground automation off during scored rendering. Standard three-frame D3D11 fixture and two Vulkan six-control/statistics arms passed before Fire Strike.
- Two complete locally validated Fire Strike P runs: graphics **5754 / 5733**, GT1 **20.043587 / 19.822844** FPS, GT2 **33.287777 / 33.579170** FPS; benchmark intervals 190.356 / 200.880 s. Average graphics **5743.5**, approximately the previous C148 5740 level. No relevant FPS gain is established. Exact pre-change C159 comparison remains pending.
- A separate stricter artifact parser verifies four unique positive finite workload results, four scores, global preset/resolution/scan-on/monitor-off configuration, timestamp order, scored flags and actual backend bytes. Root accepted the real complete C148 archive and rejected incomplete C147 and monitoring-on C145. Raw ZIPs remain private; these are local checks, not online validation or native pixel comparison.
- Present NVIDIA display device reports status OK, problem code zero and existing FriendlyName Leandro VFIO RTX 2070. System event log was readable and contains zero Display 4101 events since launch. Initial PnP query included disconnected devices and failed cardinality; the qualified query uses PresentOnly. Task Manager name remains unverified. Monitoring/scanning restored ON through observed UI; the online-verification setting was unchanged and appeared unavailable.
- C158 stopped cleanly at 07:18 CEST: owned processes absent, host NVIDIA bound, **6937 MiB FB / 232 MiB BAR1 free**, no observed host Xid. Available checks passed; trace and guest-RC checks skipped. **19 backend ERROR notes** remain, including held status-queue retry notes; do not equate a complete score with a clean log. Initial manual driver check used the NVMe BDF; NVIDIA-reported physical GPU `0000:2d:00.0` corrected that verification.
- Evidence: `C158-closeout.json`, `C158-guest-health.json`, `C158-FireStrike-run{1,2}-validated.json`, immutable binary manifest, bounded root controllers and score/result archives under the Windows run directory. Moving Fire Strike footage exists from C145; no new C158 recording was mixed into these scores.


## C159 parent BAR2 control, first complete run

- Exact pre-cache parent `6ade0bf6`, freshly built immutable backend `ba684aab...`; C158 behavior/resource flags and stock Windows driver preserved. Standard three-frame D3D11 fixture and both Vulkan control/statistics arms passed. GPU medians were 2.048 us (256/N1) and 32.320 us (1024/N64).
- Fire Strike P completed all four scored workloads; strict local archive checks passed: graphics **5587**, GT1 **20.025030**, GT2 **30.878220**, Physics **34.126278**, Combined **21.121222** FPS; archive duration **196.545387 s**. Monitoring off/scanning on, diagnostics and capture off. This single baseline run does not establish a BAR2 speedup against C158's 5754/5733; repeat control is pending in C159B.
- C159 ended before its 30-minute bound instead of starting a second run without enough collection/restore time. Monitoring restored on; present NVIDIA adapter status OK/problem code 0, qualified System-log query found zero Display 4101 events since this boot. Owned processes absent after stop; physical GPU `0000:2d:00.0` stays bound to NVIDIA; 6937 MiB FB and 232 MiB BAR1 free. No observed new host Xid; available checks passed, trace/RC checks skipped; 18 backend ERROR notes retained.
- One UI-task launch exceeded the caller's 20-second timeout. Existing task output was retained and a fresh screenshot checked before retrying the unselected DX11 filter. New artifact-only caller uses 45 seconds; no repeated Run click. Scores were collected without foreground actions during rendering.
- Trap follow-up: C149 is an incomplete profile-only run with qualified estimated GT1/GT2 interiors, not a full current event trace. Routed access totals omit per-register identity. A complete candidate census and profile-only routed display counters are next; no Windows tagged-tree/display-page flag was promoted.
- Evidence: `C159-closeout.json`, `C159-guest-health.json`, `C159-vk-qualification/summary.json`, current run's `FireStrike-run1.owned-validation.json`, and `windows-trap-elimination-critical-next.md`. Private result archives/logs retain account and machine metadata; publish curated evidence only.


## C159B repeated parent control

- Same immutable pre-cache parent as C159, fresh bounded boot. Standard D3D11 fixture passed; Fire Strike P completed and strict local archive checks passed: graphics **5756**, GT1 **20.032911**, GT2 **33.341473**, Physics **37.045277**, Combined **20.590214** FPS; duration 191.676330 s. Scored diagnostics/capture off, monitoring off/scanning on.
- Parent scores 5587/5756 overlap candidate scores 5754/5733. The parent repeat matches the candidate; **no Fire Strike improvement is established**. Two scores per arm, unequal boot grouping, no randomized order or matched physical clocks; descriptive means must not be called an optimization gain. Evidence: `bar2-windows-scored-comparison.json`.
- Monitoring restored on; present adapter OK/problem code 0, qualified query found zero Display 4101 events since boot. Owned PIDs gone, no observed host Xid, physical NVIDIA binding retained, 6937 MiB FB/232 MiB BAR1 free. Available checks passed with trace/guest RC checks skipped; 18 ERROR notes retained. Evidence: `C159B-closeout.json` and `C159B-guest-health.json`.

## Routed display register observations

- Existing successful routing bypasses ordinary access tracing. Added bounded profile-only count/time subrows for 52 modeled display addresses, read/write direction and overflow; reused the existing route timer. Dispatch, data, writes, locks and ordinary access accounting unchanged. Fixed atomic storage: 3552 bytes; labels created once at dump. `LVFIO_PROFILE=0` does not execute the new hook.
- Subrows are **nonadditive** to their original parent counters. Concurrent relaxed snapshots are not transactional; exact parent/subrow reconciliation is valid only when writers are quiescent. This change removes no trap and qualifies no memory-page option.
- Independent source review passed. Root's 6 focused routed tests passed; full device suite: 906 passed/1 ignored, plus 2 integration tests passed; release and AST update passed. Coverage independently checks `Engine::handles`, both directions/parents, overflow/shared time, disabled profiling and existing routing without the Device lock.
- Frozen interval tools retained. A separate derivative consumer pairs count-column nanoseconds, separates display subrows from callback totals and does not invent a mean for duration-only deltas. Root's 22 synthetic-schema cases passed; both original C149 intervals reproduced their exact tree counts/times. Missing raw partners remain unqualified, including exporter-elided zero-time ambiguity.
- Evidence: `routed-display-root-qualification.json`, `routed-display-profile-critical-review.md`, `routed-display-consumer-root-qualification.json`, `routed-display-consumer-backcompat-root.json`. The C161 packet is preparation only; the complete instrumented census is planned as C162, with its score excluded from A/B. No Windows tree/display-page behavior flag was promoted.


## C162: complete current trap census

- Immutable instrumented source `4a2a6a47` / backend `532b1062...`, stock Windows 617.14, unchanged resources and fast paths. Standard three-frame D3D11 readback passed. PROFILE on; trace, capture, recording and automatic display dumps off. All four Fire Strike P workloads passed strict local archive checks. The score is excluded from A/B.
- The complete profile bracket contains **1,678,470 backend callbacks in 275.808451 s**. The archive interval is 191.566562 s; scanning, loading, UI and collection remain in the bracket. Phases are unclassified. These counts are not all hardware VM exits.

| Callback category | Count | Share |
| --- | ---: | ---: |
| Interrupt-tree writes | 956,769 | 57.00% |
| Display-status reads | 418,900 | 24.96% |
| Display-status writes | 31,072 | 1.85% |
| Other region callbacks | 271,729 | 16.19% |

- All positive display-read deltas are on `[0x611000,0x612000)`: dispatch `0x611ec0` **332,156**, control status `0x611c30` **38,355**, head event `0x611800` **21,874**, enable `0x611d80` **13,791**, and head status `0x611c00` **12,716**, plus eight AWAKEN reads. They use the existing status route; the separately named FE-page route has zero delta. Parent/child counts and times reconcile in these snapshots; live relaxed snapshots remain nontransactional and children nonadditive. No positive overflow delta.
- First candidate is an **exact read-only FE view with trapped transactional writes**. The observed address coverage offers up to 418,900 fewer callbacks in a comparable invocation, not an FPS prediction. Preserve W1C causes, publication before MSI, non-FE routing, ticks and reset ordering. The existing tagged/writable FE mode remains unqualified. The new exact mode and required reset barrier are plans, not implemented fixes.
- Interrupt-tree writes remain the largest bucket. Preserve repeated enable/retrigger stores and each acknowledgement; final memory values cannot replace transactions. PTIMER and usermode timer reads total **172,272 / 10.26%** of callbacks; static page values would break time progress and waits.
- Current A612/A613 control rows are **352 / 142.917 ms** and **355 / 1320.943 ms**. Nested host rows are 135.909 / 1313.683 ms and overlap those wrappers. C149 raw differences remain valid, but its estimated interiors of an incomplete run do not establish the present host fraction or explain this FPS gap. Different cache, phase or OS causes are unproved. BAR2 sync work is **73,022 operations / 3201.197 ms / 751 dirty-page units**, not additional callbacks. Handler timers exclude the full guest/VMM round trip; overlapping scopes must not be added.
- Root guards checked process/config identities, resources and Xids within bounded collection/sampling. The complete-archive marker uses atomic create-only publication. An initial UI wait was too short and a window task failed before sampling; both are retained and corrected, with one observed Run click. Monitoring/scanning restored on; present NVIDIA adapter OK/problem zero, qualified System log reports zero Display 4101 since boot. Existing FriendlyName remains Leandro VFIO RTX 2070.
- Clean stop: owned processes absent, host NVIDIA remains bound, **6843 MiB FB / 232 MiB BAR1 free**, no observed host Xid. Available checks passed; trace/guest RC checks skipped; **18 ERROR notes** retained. No new moving-render recording was included. Main and Leandro v1 remain untouched.
- Evidence: `C162-trap-report.{md,json}`, `C162-closeout.json`, `C162-guest-health.json`, `C162-runtime-freeze.json`, completed run's sampler/summary/validation files, `C162-controller-critical-review.md`, and `exact-readonly-fe-implementation-plan.md`. Raw archives and logs remain private.


## Exact read-only FE candidate, 2026-10-05

- New opt-in `LVFIO_DISPLAY_PAGE=exact-ro` publishes ordinary values in the existing FE page. Guest reads use the read-only mapping; trapped writes preserve W1C and partial-lane semantics. Independent AWAKEN causes remain independent. No markers, FE watchdog or automatic kick page.
- Exact operations retain current-engine ownership through publication and interrupt delivery. Reset drains them; the ticker cannot deliver an old result after releasing that ownership. Non-FE display status and clock progress retain their routed paths.
- Windows launcher configures both tree and FE read-only areas. The pinned VMM must retain protection after BAR relocation. Linux launcher explicitly rejects this mode until it supports that contract. Defaults and legacy mode remain unchanged.
- Independent source review found no remaining blocker. Root ran all eight new regressions, the full suite (**914 passed, one ignored, two integration tests passed**), release build and AST update. A subsequent rebuild removed one unused main.rs binding; library and tests stayed byte-identical. Final build has no warning.
- Source qualification is complete. The first Windows run is recorded below; callback reduction and FPS improvement remain unproved. New recordings remain deferred until a clear performance gain.
- Evidence: `exact-readonly-fe-independent-review.md`, `C163-exact-fe-qualification.json`, `C163-exact-fe-final-qualification.json`, `C163-launcher-contract-offline.json`, and final source manifest in the private artifact directory.

## C163: exact FE first Windows run

- Immutable `aa853b48` backend `0d61a71e...`, pinned readonly-aware VMM, stock Windows 617.14 and unchanged resource/fast-path configuration. Standard three-frame D3D11 readback passed. All four Fire Strike P workloads passed strict local archive validation: graphics **4612**, GT1 **16.934618**, GT2 **24.580130**, Physics **18.986990**, Combined **6.661731** FPS; duration **245.159339 s**.
- This is below earlier graphics scores around 5750. It is an unmatched adverse result, with no render-phase clock samples and a longer SystemInfo/UI startup. It does not establish an FE regression. The same binary with FE mode off is the next control. Do not promote exact FE or record new footage from this result.
- Exact FE recorded zero marker scans, watchdog raises, post-ack raises and inconsistent status observations. Whole-session clock firings and raises per vblank are close to C162. Both modes already signal catch-up and reassert a pending level. Different session lengths and unbracketed GR/CE/tree totals do not prove a new display interrupt storm. The ticker's “MSIs” label is not an actual eventfd-write count.
- Host boost counted **1696 accepted renewals**, including 66 from guest requests, with zero refusals. Acceptance requests a P-state; it does not prove achieved MHz. A post-render P0/1410 MHz snapshot is outside the workload and cannot establish loaded boost behavior.
- Monitoring/scanning restored on. Present adapter OK/problem zero, qualified System log reports zero Display 4101 since boot. Clean stop: owned PIDs absent, NVIDIA remains bound, **6897 MiB FB / 232 MiB BAR1 free**, no observed host Xid. Available checks passed; trace/guest RC checks skipped; **18 ERROR notes** retained. No recording.
- Evidence: completed run's `FireStrike-run1.owned-validation.json`, `C163-closeout.json`, `C163-guest-health.json`, `C163-exact-fe-performance-triage.md` and `host-boost-policy-audit.md`. Raw archives/logs remain private.

## C164: same binary, FE off, actual clock diagnostic

- Same immutable `aa853b48` / `0d61a71e...` backend and VMM, FE off, stock Windows, unchanged resources and fast paths. Three-frame D3D11 readback passed. One actual Fire Strike P invocation completed all four workloads: graphics **5133**, GT1 **18.003508**, GT2 **29.351486**, Physics **33.946331**, Combined **15.929996** FPS; duration **203.382962 s**. Scored backend diagnostics and recording were off; additional read-only host clock monitoring makes this a diagnostic comparison, separate from unmonitored performance qualification.
- The global benchmark window contains **194 P0 samples** with graphics/SM **1410–1860 MHz**, median **1830 MHz**, and memory **7000 MHz** throughout. At physical GPU utilization >=90%, 76 samples have graphics/SM **1815–1860 MHz**, median **1845 MHz**. An additional process snapshot assigns 91% SM to the owned backend. Actual higher boost clocks are observed during guest work; an accepted hint or P0 alone remains insufficient. Intermittent software power limiting was observed. No global clock, memory, voltage or power-limit policy was written.
- Neither result archive contains reliable individual workload time boundaries. These are global-window physical-device distributions, including loading/transitions and host work. Host/guest wall-clock offset was not measured; host Firefox activity changed during preparation. C163 has no matching clock series. The scores do not establish an FE regression or improvement. Exact FE stays opt-in; no new footage.
- Turn interruption left the VM alive but ended the outer wrapper and sampler. Root rechecked immutable process identities, reacquired both existing locks and retained the original session deadline. Sampling gap was before rendering; the completed benchmark window has no internal gap over two seconds. A cached scheduled-task result after the interrupted selection upload came from C163. The wrong-page attempt was stopped before rendering and retained as unqualified; a fresh observed Fire Strike detail page preceded the actual invocation. Future recovery must verify fresh task launch identity and current UI before Run.
- Monitoring/scanning restored on; adapter OK/problem zero, readable System log and zero Display 4101 since boot. Clean stop: owned PIDs absent, NVIDIA remains bound, **7031 MiB FB / 231 MiB BAR1 free**, no observed host Xid. Available checks passed; trace/guest RC skipped; **18 ERROR notes** retained.
- Evidence: completed run's `FireStrike-run2.owned-validation.json`, `C164-closeout.json`, `C164-guest-health.json`, `C164-clock-root-crosscheck.json`, `firestrike-phase-clock-analysis.md`, private phase/clock report, recovery ownership and interrupted-task notes. Raw artifacts remain private.

## C165: continuous finite host boost, Windows smoke

- Commit `eb573dec` makes `LVFIO_HOST_BOOST_POLICY=vm` the host-execution default. The separate worker requests flags exactly 2 for three seconds immediately and renews through backend lifetime; guest CLEAR or downgrade flags cannot lower that request. `activity` preserves the earlier behavior. Refusal backoff now starts after actual RM-call completion. No global clock or power setting is written. See [host-boost-vm-policy.md](host-boost-vm-policy.md).
- Independent review, 13 host-boost tests, registry test, full suite **921 passed / one ignored / two integration tests passed**, release build and AST refresh passed. Five invalid-policy CLI cases were rejected before socket/host setup.
- Immutable backend `27800eef...`, same VMM and stock drivers, FE off. Three D3D11 frame readbacks passed; adapter OK/problem zero, readable System log with zero Display 4101 since boot. First boost request accepted at +0.000 s; **518 renewals / zero refused**. Quiet samples were P0/1410 MHz at 2–3% utilization. This is a boot/image/request smoke test, not an application performance result. `CH_SCORED=1` only stripped diagnostics; no Fire Strike was run.
- Clean stop: owned PIDs absent, NVIDIA bound, **7037 MiB FB / 231 MiB BAR1 free**, no observed host Xid. Available checks passed; trace/guest RC skipped; **15 ERROR notes** retained. No new recording, no FPS gain or driver-side expiry claim.
- Evidence: `C165-vm-boost-smoke-root-qualification.json`, offline qualification, invalid-policy CLI checks, immutable binary/runtime manifests, guest health, quiet clock samples and closeout. Windows trap/performance qualification remains next, then stock Linux display and CUDA.

## C166: full regular boost, two complete Windows runs

- Same qualified `eb573dec` / `27800eef...` backend and VMM, stock drivers and resources, FE off. Explicit VM policy keeps finite flags-2 BOOST_TO_MAX requests active throughout backend lifetime. No fixed MHz, memory, power or voltage policy was written. Backend scored diagnostics/capture off; separate read-only physical clock sampling makes this a monitored diagnostic comparison.

| Fire Strike P | Run 1 | Run 2 |
| --- | ---: | ---: |
| Graphics score | 6015 | 6040 |
| GT1 FPS | 20.800571 | 20.919754 |
| GT2 FPS | 35.222275 | 35.279179 |
| Physics FPS | 37.230495 | 35.984425 |
| Combined FPS | 22.113710 | 20.964476 |
| Global benchmark seconds | 197.177185 | 200.631248 |

- Both archives passed strict local validation for all four workloads. Graphics mean **6027.5**, within-boot range **0.415% of the mean**. This is descriptively **4.94% above C158's 5743.5 mean**; different boot grouping, clock policy and monitoring prevent a causal boost-policy estimate. No matched old-policy control or new moving-render footage.
- Global benchmark windows contain **188 / 190 P0 samples**, memory **7000 MHz** throughout. At physical utilization >=90%, **82 / 78 samples** have graphics/SM **1770–1860 MHz**, median **1830 MHz** in both runs. Maximum temperatures 78/79 C, zero sampled hardware thermal slowdown, intermittent software power limiting. These are physical-device/global-window observations, not guest-only or individual GT clocks. A pre-run guest/host timestamp bracket was recorded; precise continuous alignment remains unavailable.
- Host boost: **1338 accepted renewals / zero refused**, first at +0.000 s. Three D3D11 readbacks passed; present adapter OK/problem zero, readable System log with zero Display 4101 since boot. Monitoring/scanning restored on. Clean stop before the original 30-minute bound: owned processes absent, NVIDIA bound, **7034 MiB FB / 231 MiB BAR1 free**, no observed host Xid. Available checks passed; trace/guest RC skipped; **19 ERROR notes** retained.
- The automatic clock recorder raced the VMM's initial process rename and exited before creating output. Root restarted the identical frozen recorder after identity checks, before both benchmark windows. Neither completed window has a sampling gap over two seconds. The detached session owner retained the original locks/deadline and exited with status zero.
- Read-only research prioritizes submission/completion tails, exact interrupt transport and unused trace formatting. USERD cadence/CPU placement and resource state remain hypotheses. See [the next performance measurements](windows-performance-next-2026-10-05.md). D3D12 Xid 31 remains unfixed; no exact-FE promotion.
- Private evidence: `C166-full-boost-root-qualification.json`, complete archives/sidecars, guest health, closeout, frozen runtime/owner records, clock CSV and per-run analysis, and `windows-performance-research-2026-10-05.md`. Raw archives and logs remain private.


## C167: trace consumer candidate, no performance gain

Source `efc62e17` skips trace output formatting without an event sink. Notes still drain; USERD execution, FLR, MSI, counters and enabled tracing keep their behavior. Independent source review found no blockers. Root qualified 924 unit tests (one ignored), two integration tests, release build and AST update. See [trace consumers](trace-consumers.md).

Fresh stock Windows 617.14 / Cloud Hypervisor session, same 4 GiB FB, 8 GiB RAM, eight vCPUs, full regular VM boost policy and FE off as C166. Backend diagnostics/capture were off; read-only physical clocks sampled at 1 Hz. Both complete local Fire Strike P archives passed strict configuration/completion checks:

| Case | Graphics score | GT1 FPS | GT2 FPS | Physics FPS |
| --- | ---: | ---: | ---: | ---: |
| C166 parent 1 | 6015 | 20.8006 | 35.2223 | 37.2305 |
| C166 parent 2 | 6040 | 20.9198 | 35.2792 | 35.9844 |
| C167 candidate 1 | 5917 | 20.3863 | 34.8658 | 35.3144 |
| C167 candidate 2 | 5150 | 18.6792 | 27.9536 | 31.4410 |

Performance is **not accepted**. The second candidate repetition loses 13.0% graphics score relative to its first run. No cause is established. Both high-utilization subsets had 1830 MHz SM median, memory stayed at 7000 MHz, all global-window samples were P0, maximum temperatures were 78/79 C, and no hardware thermal slowdown appeared. The archive has no reliable individual workload boundaries; physical utilization includes host work.

Whole-session doorbell-to-host p99 rose from 2250 to 3025 us, maximum from 50.5 to 160.0 ms; boost RM-call maximum rose from 68.5 to 305.3 ms. These are not phase-correlated. Poller CPU placement differed (15 versus 11), and automatic pinning does not guarantee isolation from later vCPU migration or SMT siblings. A post-benchmark process snapshot cannot attribute contention during rendering. Repeat the unchanged parent before another code candidate.

Three D3D11 frames verified. Guest adapter status OK/problem 0, no Display 4101 since boot. Monitoring restored, owned processes stopped, NVIDIA stayed bound, no host Xid; 6797 MiB FB/231 MiB BAR1 free. Nineteen backend ERROR notes retained; trace/guest RC checks skipped. D3D12 Xid 31 remains unresolved. No new recording.

Private root qualification: `/var/lib/leandro/vfio/windows-3dmark-2026-10-04/C167-trace-consumers-root-qualification.json`. Candidate SHA256 `92734242c61b421c410bd6586709ed3f7f6a3008b15df85491e3fd74335b5534`. The pinned parent control is recorded below.

## C168: unchanged parent also slower

Exact C166 parent source `eb573dec`, backend `27800eef...`, with the same stock drivers, resources, VM boost policy, FE off and read-only clock sampling. Three D3D11 frames verified. One complete Fire Strike P archive passed strict local validation:

| Metric | C168 parent |
| --- | ---: |
| Graphics score | 5382 |
| GT1 FPS | 18.859163 |
| GT2 FPS | 30.834635 |
| Physics FPS | 27.321795 |
| Combined FPS | 19.668446 |
| Global benchmark seconds | 201.036666 |

The unchanged parent also falls below C166's 6015/6040. The trace consumer change cannot alone explain all observed loss. Its performance remains unaccepted; neither a gain nor a regression is attributed. CPU Physics also falls, but this does not establish host contention or any specific cause.

The global window contains 191 P0 clock samples with memory at 7000 MHz. At physical utilization >=90%, 77 samples have SM clocks 1800–1845 MHz, median 1845 MHz. Maximum temperature 79 C, power 160.56 W, 19 software power-cap samples and zero sampled hardware thermal slowdown. These are physical/global observations. Boost reaches high clocks while performance is weaker.

A second attempt was stopped before the original 30-minute deadline, with no complete archive or accepted score. Its rendering phase remains unqualified. Earlier notes inferred a scan-only phase from the FMSIScan process name; C169 shows that this process can remain alive during rendering, so that interpretation is withdrawn. Monitoring restoration and guest post-health were not collected. The armed marker and failed collection evidence remain private. Do not count this as a second benchmark result.

Owned VM, backend and clock sampler stopped; NVIDIA stayed bound, no new host Xid, 6895 MiB FB/231 MiB BAR1 free. Available checks passed; trace/guest RC checks skipped, 19 ERROR notes retained. No new recording. Whole-session rearm and doorbell timing totals remain unqualified for individual workloads. Next: a separate bounded parent diagnostic of thread scheduling, SMT placement and interrupt processing before another code candidate.

Private evidence: `C168-parent-control-root-summary.json`, `C168-run2-unqualified.json`, `C168-closeout.json`, the complete first archive/sidecar/marker, frozen clock CSV and independent cross-check. Raw machine and licensing data remain private.

## C169: unchanged parent with host scheduler observations

Same immutable parent and VM settings, with additional read-only host task sampling at 1 Hz. No CPU affinity, governor, fixed clock, power or voltage changes. One complete Fire Strike P archive passed strict local validation; additional monitoring makes this a diagnostic, not an unmonitored A/B arm.

| Metric | C169 parent |
| --- | ---: |
| Graphics score | 5281 |
| GT1 FPS | 18.540348 |
| GT2 FPS | 30.152102 |
| Physics FPS | 31.064182 |
| Combined FPS | 18.645399 |
| Global benchmark seconds | 199.124461 |

Physical clocks: 190 global-window P0 samples, memory 7000 MHz. At utilization >=90%, 79 samples show SM clocks 1800–1845 MHz, median 1830 MHz. Maximum 79 C/159.69 W, 14 software power-cap samples, zero sampled hardware thermal slowdown. A later 1410 MHz/2% utilization reading was after benchmark completion. Continuous finite BOOST_TO_MAX hints retain dynamic clock selection.

The CPU sampler has 199 global-window observations without missing intervals or errored task rows. Adjacent counters show 37.629 s execution and 12.128 s runnable delay for the doorbell thread; host-events has 1.407 s execution and 5.266 s runnable delay. Both affinity masks are CPU 10; vCPUs may use CPUs 0–15. Source `eb573dec` pins the reader before callbacks and lazily spawns host-events without changing its inherited affinity. No intentional co-location policy or lock cycle was established. These observations support a scheduling investigation, not a causal FPS estimate.

Archive alignment assumes zero host/guest clock offset; request brackets remain imprecise and individual GT boundaries unavailable. Runnable delay is not lock wait or a latency percentile. Whole-session ring-to-host p99 3175 us/max 104.0 ms includes setup and collection. The sampler consumed 8.434 CPU seconds over 1110 observations; median snapshot 7.209 ms, maximum 42.359 ms. Frequencies describe brief hardware intervals; CPU throttling remains unknown.

FMSIScan presence is not a rendering boundary. The archive places the benchmark at 14:28:47–14:32:06 CEST while passive logs still list that process. Preserve the phase correction in `C168-C169-phase-erratum.json`.

Fresh three-frame D3D11 readback and pre/post guest health passed: stock driver 617.14, adapter OK/problem 0, readable System log, no Display 4101 since boot. Monitoring/scanning restored on through observed UI. Owned VM and both collectors stopped before the original bound; NVIDIA stayed bound, no new host Xid, 6838 MiB FB/231 MiB BAR1 free. Available checks passed; trace/guest RC checks skipped, 18 ERROR notes retained. No new recording. Work paused at the user's request; no further test launched.

Next: controlled hybrid versus spin with the same explicit CPU placement, then GPU work/state and memory traffic. See [the prioritized measurements](windows-performance-next-2026-10-05.md). Private evidence: `C169-scheduler-parent-root-qualification.json`, complete archive/sidecar/marker, CPU/clock data, independent cross-checks, health, closeout and final Claude handoff.

## C170–C176B: resumed overnight investigation

Work resumed after the pause. C170 exposed a GPA/IOVA namespace collision during
initialization, fixed in `514be02c`. The immutable candidate booted C173/C174/C175
with stock Windows and fresh D3D11 readbacks. Subsequent high IOVAs did not
recreate C170's collision on hardware; regression tests cover it.

C173 completed two hybrid Fire Strike runs, graphics 5472/5570. Combined FPS
fell from 20.1561 to 10.9797. C174 spin and C175 hybrid control both produced
incomplete archives rejected by strict validation. There is no qualified polling
comparison or accepted performance improvement. A GPU-free maintenance boot
confirmed that the rejected result bytes were not subsequently rewritten; it
found no matching current 3DMark crash or Display 4101 in the searched interval.

See [the overnight report](night-performance-2026-10-06.md) for CPU placement,
clock observations, qualification gaps and the stock Linux timing investigation.
