<!-- SPDX-License-Identifier: MIT -->
# Guest support

## December 30, 2026

The [four-guest gate][G2] used an RTX 2070 and Cloud Hypervisor.
See [CUDA check results](../../../tools/cuda-check/README.md#results) for Linux 620.85.02
and Windows 621.47. Windows also completed Time Spy. With nouveau on Linux 7.3.9,
three offscreen Vulkan tests, three compute tests and page flips passed.
`vkinfo` and `vkrt` returned 1. The gate did not settle [vkmark][KI].

In pure emulation, [nova-core and nova-drm](nova-guest.md#linux-74) bound on six chips.
On [GB206](blackwell-gate.md#4-status), driver 620.85.02 reached UVM registration
and reload. CUDA initialization still failed. These tests ran no GPU workloads.

On emulated TU106, [nvdriver 0.4.0](nvdriver.md) with GSP-RM 580.178.04
reached `nvidia-smi`. The [December 22 boot tests](../../research/guest-boots-620-2026-12-22.md)
also cover Windows and the Nova self-tests.

## TU106 by driver

The [September gate][G] covered Linux 615.71.09 and Windows 617.14.
The newer driver versions below refer to the December tests only.

| Guest driver | Probe, bind | Unbind, rebind | Display, desktop | Vulkan, GL, D3D | CUDA | NVENC, NVDEC | Streaming | Reboot, reset |
|---|---|---|---|---|---|---|---|---|
| NVIDIA 617.14, 621.47 (Windows 11) | pass ([gate][G]) | not tested | WDDM desktop on the device's scanout ([gate][G]) | D3D11 stages 12 of 12, Heaven, Superposition ([gate][G]); 3DMark Time Spy and Steel Nomad ([performance](../performance-records.md)) | [CUDA check](../../../tools/cuda-check/README.md#results), managed memory, llama.cpp, PyTorch ([findings][WF] P29 to P31) | encode runs; H.264, HEVC, VP9 decode bit-exact ([codecs][C]) | Sunshine with NVENC or x264 ([codecs][C]) | guest reboot pass ([gate][G]); TDR recovery after an FLR ([findings][WF] step 13) |
| nova-core (Linux 7.2.7, GSP-RM 570.144) | 5 probes pass ([nova log][N]) | 3 unbind and bind cycles, a module reload ([nova log][N]) | n/a | n/a | n/a | n/a | n/a | not tested |
| nouveau (r570, GSP-RM 570.144) with Mesa NVK | pass ([nouveau log][V]) | unbind pass ([nouveau log][V]); rebind not tested | headless Weston ([nouveau log][V]) | Vulkan, GL through zink, glmark2 ([nouveau log][V]); vkmark cube loses the device ([issue 8][KI]) | n/a | not tested | not tested | not tested |

- n/a: the driver has no such part. nova-core boots the GSP and stops; it has no channel,
  display or video code. nouveau has no CUDA.
- September nouveau run: the device reports the display fused off, so nouveau drops its
  display before any display call ([open-render][OR]).

[G]: ../../runs/gate-2026-09-30/stack/RESULT.md
[G2]: ../../runs/gate-2026-12-30/RESULT.md
[N]: ../../runs/gate-2026-09-30/stack/RESULT.md
[V]: ../../runs/gate-2026-09-30/stack/RESULT.md
[C]: ../../runs/codec-2026-09-30/matrix.md
[DG]: ../../design/vfio/display-e.md
[W]: ../../design/vfio/workload-gate.md
[KI]: known-issues-2026-12-30.md#open
[WF]: ../../research/windows-findings.md
[OR]: ../../research/open-render-2026-09-29.md
