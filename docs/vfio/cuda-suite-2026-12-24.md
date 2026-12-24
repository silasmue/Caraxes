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
| launch with a blocking wait, mean of 6,000, us (device `7517db42`, native after the guest) | 19.8 (17.8 to 21.9) | 21.5 (17.0 to 30.0) | 92 % |
| managed memory, 256 MiB, first touch by the GPU, ms | 67 | 94 | 71 % |
| managed memory, 256 MiB, changed by the CPU, then by the GPU, ms | 78 | 171 | 45 % |

- PPO and reinforcement learning lose their 6 to 7 % on the CPU: the same Python code without the card is 3 to 5 %
  slower in the guest.
- The day before ([suite of 2026-12-23](cuda-suite-2026-12-23.md)) PPO stood at 62 %, freeing 64 MiB took 3.8 ms, and
  managed memory did not work.
- The blocking wait took 29 to 33 us with `bd24f044`. The thread that hands completions to the guest had been
  started by the one that rings and shared its CPU, which that one never leaves, and at most 10,000 completions per
  second were handed on at once. Both are fixed; the other rows were not measured again.
- Allocating and freeing without a pause (512 MiB per round) is as fast as natively: 8.5 and 10.4 ms per round,
  natively 8.2 and 10.3. Both wait for the card to clear what was freed.
- `7517db42` passed the gate on Linux, nouveau with NVK and nova, with the trapped doorbell and with the doorbell
  page. Missing: Windows.
