<!-- SPDX-License-Identifier: MIT -->
# The CUDA suite in four columns: native, Leandro VirtIO, Leandro VFIO, Leandro VFIO with `leandro_kvm`

Measured 2026-12-23, 12:06 to 12:40, on one RTX 2070 (driver 620.85.02) with the operator's
desktop on the card. Host quiet (CPU pressure avg10 below 3). The same programs in every
column, one column at a time, no new host Xid in any of them.

## Setup

| | |
|---|---|
| Guests | 8 vCPUs, 6 GiB RAM, 5 GiB of video memory, kernel 7.3.9, the host's own user space libraries |
| VFIO | device of `e4954fd8`, Cloud Hypervisor v55.0 with the series of `integ/ch55-linear` (`f728fd311`), `CARAXES_COMPRESSION=slice`, `CARAXES_BAR2_MEMFD=1`, `CARAXES_ALLOC_LAZY=1`, `CARAXES_DOORBELL_TOKENS=64`, `CARAXES_DISPLAY_PAGE=ro`, `CARAXES_USERMODE_PAGE=gpu` |
| VFIO + kvm | the same with `CARAXES_BAR2_MEMFD=0` and `LEA_KVM=1` |
| VirtIO | `vhost-user-nvrm` of the 620 port, Cloud Hypervisor v55.0 (`37fb43d91`), `LEA_MANAGED_COMPAT=1`, `LEA_MAX_PIN_TOTAL_MIB=16384`, `LEA_VRAM_LIMIT_MIB=5120`; two calls of `virtio_nvrm.c` adapted to kernel 7.3 (`nth_page`, `hrtimer_init`) |
| Programs | Leandro-Test `probe/`, `caraxes/tools/`, PyTorch 2.16.0 (CUDA 13.2), CuPy 14.3.0, llama.cpp `e9fa0781f` |

Median, with the range of three runs in brackets. Everything else is one run, so differences of
a few percent mean nothing: VirtIO beats native in the transformer.

## Results

| |native|VirtIO|VFIO|VFIO+kvm|
|---|---|---|---|---|
| cuInit, ms | 25.4 | 37.9 | 12.1 | 17.8 |
| context create, ms | 119 | 163 | 150 | 309 |
| launch 1000 cycles p50, µs | 5.62 (5.62-5.63) | 6.21 (6.17-6.91) | 8.71 (8.50-8.99) | 9.50 (8.85-9.70) |
| launch p90, µs | 5.83 (5.83-6.05) | 7.76 (7.74-8.41) | 9.12 (8.82-9.39) | 9.78 (9.16-9.97) |
| blocking launch p50, µs | 16.6 (16.5-19.9) | no result, see below | 22.1 (20.9-26.4) | 21.2 (20.9-24.7) |
| nvprobe 4 blocking, ms/launch | 16.09 | 100.25 | 16.21 | 16.34 |
| h2d pinned 256 MiB, GB/s | 13.1 (13.1-13.1) | 13.1 (13.1-13.1) | 13.1 (13.1-13.1) | 13.1 (13.1-13.1) |
| d2h pinned 256 MiB, GB/s | 13.2 (13.2-13.2) | 13.2 (13.2-13.2) | 13.1 (13.1-13.1) | 13.2 (13.2-13.2) |
| h2d pageable 256 MiB, GB/s | 9.4 (9.2-9.5) | 9.3 (8.6-9.5) | 9.0 (8.7-9.0) | 9.3 (9.1-9.4) |
| d2d 256 MiB, GB/s | 183 (183-185) | 182 (182-187) | 185 (184-187) | 190 (187-192) |
| alloc 1 MiB, µs | 35 (34-46) | 72 (67-119) | 142 (141-143) | 149 (135-164) |
| free 1 MiB, µs | 24 (24-25) | 40 (38-42) | 237 (230-254) | 244 (242-297) |
| alloc 64 MiB, µs | 72 (70-74) | 146 (146-180) | 533 (528-581) | 892 (807-893) |
| free 64 MiB, µs | 84 (84-87) | 117 (113-119) | 3805 (3429-3917) | 3711 (3475-3782) |
| RL transfers/s | 2449 (2361-2511) | 1986 (1936-2040) | 1578 (1201-1644) | 1527 (1267-1619) |
| torch step, ms | 0.695 | 0.862 | 1.140 | 0.937 |
| transformer, tokens/s | 103391 | 105501 | 103345 | 103000 |
| transformer AMP, tokens/s | 263277 | 271921 | 260846 | 260235 |
| ResNet-18, images/s | 537 | 540 | 538 | 538 |
| ResNet-18 AMP, images/s | 1170 | 1173 | 1152 | 1149 |
| PPO, steps/s | 112895 | 93754 | 70162 | 69174 |
| llama.cpp 0.6B, prompt, tokens/s | 12551 | 13408 | 11828 | 12315 |
| llama.cpp 0.6B, text, tokens/s | 367 | 369 | 340 | 330 |
| llama.cpp 3B, prompt, tokens/s | 3183 | 2848 | 3193 | 3196 |
| llama.cpp 3B, text, tokens/s | 127 | 128 | 125 | 126 |

## What passed and what did not

| Test | native | VirtIO | VFIO | VFIO + kvm |
|---|---|---|---|---|
| driver API stages, host registration, fork, copies with check | pass | pass | pass | pass |
| managed memory: allocate, prefetch, advise; CuPy `mallocManaged` | pass | pass | **not supported** (error 801) | **not supported** |
| managed memory beyond the video memory | not run | error 999 | not supported | not supported |
| 2000 blocking launches of a short kernel | pass | **over the limit of 20 s** | pass | pass |
| PyTorch: autograd, cuDNN, cuBLAS, attention, streams, 8 threads, pinned copies | pass | pass | pass | pass |
| CUDA graphs, 5000 events, IPC between processes, NVRTC | pass | pass | pass | pass |
| video memory filled to the end, then freed and used again (5 programs) | not run, the desktop needs its share | pass | pass | pass |

- `test_async_streams.py` prints `nan` as its checksum in every column, native included: it shows
  that the streams run, not that they compute the right thing. `streamprobe` checks that.
- RAPIDS (cuDF, cuML) was not installed, OpenCL and video were not part of this run.

## Findings

- **Training and token generation are native on both ways**, within the noise: transformer,
  ResNet-18, llama.cpp with the 3B model. The 0.6B model, which submits about 370 tokens per
  second, keeps 93 % on VFIO.
- **Many small steps still cost VFIO a third**: reinforcement learning 64 %, PPO 62 % of native,
  against 81 % and 83 % on VirtIO.
- **A short launch takes 8.7 µs on VFIO** (23 on 2026-09-30, `performance.md`), 6.2 on VirtIO, 5.6 native. A
  blocking one takes 22 µs (68 on 2026-09-30).
- **`cuMemFree` is now VFIO's largest gap**: 64 MiB take 3.8 ms against 0.08 native, and against
  2.1 on 2026-09-30. `cuMemAlloc` of 64 MiB went from 2.1 to 0.53 ms.
- **`leandro_kvm` brings nothing on Linux.** With BAR2 in host RAM the guest's writes do not
  leave it at all. With the module each one enters KVM: a context takes twice as long to create.
  The module is for Windows, see [leandro-kvm.md](leandro-kvm.md).
- **VirtIO's blocking wait is a poll of 100 ms** (known, `performance.md`): a 16 ms kernel takes 100 ms.
- **VirtIO keeps the registered pages of finished processes until the guest restarts**, on purpose:
  freeing the source object does not prove that no duplicate is left. The default budget of
  1 GiB per VM (`LEA_MAX_PIN_TOTAL_MIB`) was used up after about 25 programs, and every later
  `cuCtxCreate` failed with error 304. That run was discarded and repeated in three guests with a
  budget of 16 GiB, where 1.3 and 2.3 GiB were kept at the end.
