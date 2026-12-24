<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# The CUDA suite against native, 2026-12-24

Measured from 07:53 to 08:09, guest and host in turn (native, guest, native, guest; PPO and reinforcement learning
six runs), host load 1.3 to 2.8, no new host Xid. Medians. The programs are in
[tools/cuda-suite](../../tools/cuda-suite/README.md).

| | |
|---|---|
| Host | RTX 2070, driver 620.85.02, Ryzen 7 3800X, the operator's desktop on the card |
| Guest | 8 vCPUs, 7 GiB RAM, 4 GiB of video memory, kernel 7.3.9 |
| Device | `bd24f044` with `LEA_OWN_TABLES=1 CARAXES_ALLOC_LAZY=0 LEA_UVM=1 CARAXES_INVALIDATE_PAGE=1 CARAXES_USERMODE_PAGE=1`, `leandro_kvm` version 3 and `leandro_uvm` loaded |

| Work | native | guest | of native |
|---|---|---|---|
| transformer, tokens/s | 103,992 | 102,008 | 98 % |
| transformer AMP, tokens/s | 264,315 | 255,141 | 97 % |
| ResNet-18, images/s | 530 | 527 | 99 % |
| ResNet-18 AMP, images/s | 1,149 | 1,129 | 98 % |
| llama.cpp 0.6B, prompt / text, tokens/s | 12,163 / 361 | 12,072 / 349 | 99 / 97 % |
| llama.cpp 3B, prompt / text, tokens/s | 3,141 / 125.4 | 3,132 / 123.0 | 100 / 98 % |
| PPO, steps/s | 110,201 | 103,933 | 94 % |
| reinforcement learning, transfers/s | 2,476 | 2,304 | 93 % |

| Single steps | native | guest | of native |
|---|---|---|---|
| program that only makes a context, start to end, ms | 247 | 244 | 101 % |
| allocate / free 1 MiB, us | 60 / 42 | 50 / 43 | 120 / 96 % |
| allocate / free 16 MiB, us | 63 / 51 | 65 / 64 | 97 / 80 % |
| allocate / free 64 MiB, us | 70 / 85 | 98 / 114 | 72 / 74 % |
| launch, us per launch | 5.9 | 7.4 | 80 % |
| launch with a blocking wait, p50, us | 17.6 | 28.5 (12.5 to 52) | 62 % |
| managed memory, 256 MiB, first touch by the GPU, ms | 67 | 94 | 71 % |
| managed memory, 256 MiB, changed by the CPU, then by the GPU, ms | 78 | 171 | 45 % |

- PPO and reinforcement learning lose their 6 to 7 % on the CPU: the same Python code without the card is 3 to 5 %
  slower in the guest.
- The day before ([suite of 2026-12-23](cuda-suite-2026-12-23.md)) PPO stood at 62 %, freeing 64 MiB took 3.8 ms, and
  managed memory did not work.
- Missing: Windows, and a launch with a blocking wait that is steady from run to run.
