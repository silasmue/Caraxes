<!-- SPDX-License-Identifier: MIT -->
# Known issues

Open defects and limits of Leandro VFIO as of 2026-12-30, with the evidence for each. A
fixed issue leaves this page; its record stays in the research note it names. The closed
issues at the end are listed because their symptoms are easy to mistake for an open one.

## Open

| # | Issue | Evidence | State |
|---|---|---|---|
| 4 | Two VMs at once can exhaust host VRAM: a shadow map is refused with NO_MEMORY, the leaf stays unmapped (fail closed), the guest's channel faults (host Xid 31, then a guest TDR or RC). The shadow VA space's page tables are host VRAM outside the VM's slice. The September gate ran one GPU VM at a time | `llm/runs/codec-2026-09-30/matrix.md` (Linux B l2 beside the Windows VM), [host-resources.md](host-resources.md) | [Two VMs ran in December](../performance-records.md#one-and-two-at-a-time-2026-12-26). Budget for shadow tables outside the slices |
| 5 | Host disk full: on 2026-09-29 a failed virtio-blk write damaged the Windows guest's NTFS; autochk and `sfc /scannow` repaired it. The Windows kit refuses a start below 30 GiB free and the trace stops below 10 GiB | [windows-findings.md](../../research/windows-findings.md), step 22 | keep 30 GiB free on the VM store |
| 6 | CUDA managed memory in a Linux guest needs the host module `leandro_uvm` and `LEA_UVM=1`, off by default. Without them `cudaMallocManaged` ends in a host Xid 31, because the device cannot forward the replayable faults the guest's nvidia-uvm expects | [managed-memory.md](managed-memory.md) | works with the module; without it open |
| 7 | Trapped BAR accesses | [September census](../../research/trap-census-2026-09-30.md), [QEMU transport](../../../docs/qemu.md#leandro-vfio) | No comparable December trap count here |
| 8 | nouveau with NVK (vm10): vkmark's cube scene under Weston ends in `vk::DeviceLostError` (nouveau: "job timeout, channel 7 killed") and the device logs 16 BAR1 pool remap refusals ("barrier failed: chid busy"). The lf16 gate of 2026-09-29 passed with vkmark 4790 and no errors; final1 failed | `llm/runs/gate-2026-09-30/stack/RESULT.md` | The [December gate](../../runs/gate-2026-12-30/RESULT.md) reports offscreen tests, not this scene |
| 9 | Windows: during the NVENC/NVDEC matrix of 2026-09-30, Windows Error Reporting filed six LiveKernelEvent 141 (GPU engine timeout) reports; the System log has no Display or nvlddmkm event and the matrix passed | [performance.md](../performance-records.md), the run records under `/var/lib/leandro/vfio/runs-2026-09-30/bench/` | source open: read the reports' engine field |
| 10 | Windows: the NVIDIA Control Panel opens and closes at once, with no window and no crash in the event log (2026-09-30 showcase session); the NVIDIA App is not installed in the guest | `llm/runs/win-2026-09-30/README.md`, `tools/windows/showcase.ps1` | cause unknown |
| 11 | Graphics WFI: every mirrored host GR context runs in graphics wait-for-idle mode, because owned GFXP is switched off (`gfxpslot::ENABLED`); the Windows KMD's GFXP binds are acknowledged without effect. A guest context whose work does not drain holds the shared GR engine until the host's 4.29 s context-switch timeout: host Xid 109, and the host desktop waits that long | 61 of 61 host GR TSGs read gfxp 0 at their build and the exit summary says "gfxp slots: none" in the Steel Nomad run of 2026-10-13 (`/var/lib/leandro/vfio/runs-2026-10-13/steel-nomad/S5-pool0`); host Xid 109 CTX SWITCH TIMEOUT on 2026-10-13 at 11:04:02 on the device's pid, channel 0x32, Info 0x5c036 (from TSG 54 to host TSG 5, state SWITCH), run `/var/lib/leandro/vfio/runs-2026-10-13/sparse/L1-before-e3560c64`. In that run the work that did not drain was a copy from an unbound sparse range, so it shows the timeout path, not that GFXP would have bounded it; 3DMark Time Spy Extreme ended the same way in the guest in two of five runs (2026-12-22), both with `LVFIO_SYSMEM_GPU_CACHE=1`, about ten seconds into graphics test 1; two runs with the switch and one without it passed that test, cause open; [silent-acknowledgements-2026-10-13.md](../../research/silent-acknowledgements-2026-10-13.md), [gr-preemption-2026-09-29.md](../../research/gr-preemption-2026-09-29.md) | open: the GFXP buffers need VAs below 2^47 that no guest leaf can take; the smallest design is in the first note |
| 12 | Windows: a misaligned address, a trap and an `assert` in a shader come back as `CUDA_ERROR_ILLEGAL_ADDRESS` (700); on Linux each has its own code. The Windows driver asks the device for none of the shader's error registers | [gate of 2026-12-30](../../runs/gate-2026-12-30/RESULT.md) | native Windows has to tell which codes are right |
| 13 | Windows: a kernel that never ends is not stopped after two seconds (no TDR); it runs until its process is killed, and the card works afterwards | [December gate](../../runs/gate-2026-12-30/RESULT.md) | open |
| 14 | Windows stood still once in the full CUDA check, after the second deliberate MMU fault; three repeats passed | [December gate](../../runs/gate-2026-12-30/RESULT.md) | cause unknown |

## Limits by design, for now


- One VRAM slice per VM, fixed at start; upper limits per VM for channels, time slices and host
  driver time ([host-resources](host-resources.md) §8), but no QoS for GPU time between VMs
  ([performance-shape](../../../docs/wiki/performance-shape.md)).

- Execution only for Turing identities on the RTX 2070; see [guest support](guest-support.md)
  for tests in pure emulation.

- Every isolation run used a stock driver; no adversarial guest has been tested
  ([isolation-rules](../../../docs/wiki/isolation-rules.md)).

- TU106 has no AV1 encoder or decoder, natively too; both fail cleanly in the guest.

## Closed recently


- CUDA in a Linux guest with managed memory (`LEA_UVM=1`) hung in the seventh context of a process. CUDA has 20
  channels per context, all in one VA space, and `leandro_uvm` kept 128 per VA space, so the 129th got no context
  buffers on the host and its work never ran. Since 2026-12-30 the module keeps 1,024, and a channel beyond them ends
  in an error for the guest instead of a hang.

- Shader errors in a Linux guest all came back as `CUDA_ERROR_LAUNCH_FAILED`. What the shader cores report now comes
  from the host's debugger session for the guest's own compute object (`smdebug.rs`), and the events CUDA registers on
  that object are heard on the host (`objevents.rs`), so it learns of a failed `assert` in time. A misaligned address,
  a trap and an `assert` have the codes they have under Leandro VirtIO, where the host driver answers (2026-12-30).

- A Linux guest that started without its card, 2 of about 640 starts (`osVerifySystemEnvironment failed`,
  `RmInitAdapter failed! (0x11:0x45:2323)` after 5 s). The scan of the interrupt page read the trigger last, so it
  could see the self test's trigger without the acknowledge before it; the next scan applied that acknowledge and
  cleared the vector. Fixed on 2026-12-27: the trigger is read first (`intr_page.rs`, unit test). Both failed starts
  show it in their counters: one trigger, one MSI, one acknowledge where a good start has two, and no repeat by the
  watchdog in the 5 s, so the vector was gone, not its MSI. Not reproduced on purpose: 1,450 further starts of the
  adapter in one VM with the old order and 1,530 with the new one all passed. Both failures were a VM's first start.

- 3DMark's DX12 tests ended in a host Xid 31. Four causes, all fixed on 2026-12-22 and 23: the
  mapping budget was too small where guest RAM is mapped GPU cacheable
  ([mapping](mapping.md) §2); a leaf with a compressible kind was refused instead of
  mapped with the uncompressed one ([isolation-rules](../../../docs/wiki/isolation-rules.md), D16);
  the Windows KMD's stop of a whole channel group was only acknowledged; all queues of a
  process ran in one host subcontext ([execution-mirror](../../../docs/wiki/execution-mirror.md),
  "Subcontexts").

- The Windows Sunshine latency report used a static desktop. See the
  [moving-scene measurements](../performance-records.md#video-and-streaming).

- Guest reboots under Cloud Hypervisor killed the VM: CH drops the vfio-user client and
  connects a new one about 0.7 s later, and the device exited on the first disconnect. The
  device now keeps its socket, resets to power-on state for the next client and releases the
  old client's memory and IRQ eventfds; validated in C119 and the gate's Windows leg
  ([windows-findings.md](../../research/windows-findings.md), step 23).

- Windows crashes and hangs beside a second GPU client (Steam, Edge), KNOWN BUG #1: WDDM
  migrates a busy channel to a 65536-entry GPFIFO and a new USERD through a deferred
  `NV2080_CTRL_CMD_FIFO_UPDATE_CHANNEL_INFO` (V2 layout), which the device refused. Fixed
  on 2026-09-30: the host RM migrates the host channel in its own stream; 11 of 11 runs
  passed, every migration switched at the old ring's end
  ([windows-findings.md](../../research/windows-findings.md), step 23;
  [channel-migration-and-deferred-api](../../../docs/wiki/channel-migration-and-deferred-api.md)).

- Windows VSync-timeout TDRs: the flip notifier read FINISHED at the KMD's check; the model
  now reports NOT_BEGUN until the latch, BEGUN at the latch and FINISHED when displaced
  ([windows-findings.md](../../research/windows-findings.md), step 16).
