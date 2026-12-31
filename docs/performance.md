<!-- SPDX-License-Identifier: MIT -->
# Performance

Measured from 2026-12-26 to 31 on one machine: RTX 2070, Ryzen 7 3800X, Linux 7.3.11, driver 620.85.02 (Windows guest
621.47), patched Cloud Hypervisor, 8 vCPUs. **A desktop on two monitors with 2560x1440 ran on the same card in every
run**, on the host or, natively, in Windows itself. Native Linux runs differ by up to 15 % among themselves, so a few percent
above native are no gain.

## Compute, one VM

| | native Linux | VirtIO | VFIO Linux |
|---|---:|---:|---:|
| Transformer training, tokens/s | 100,962 | 104,546 | 103,774 |
| ResNet-18 mixed precision, images/s | 1,151 | 1,172 | 1,189 |
| llama.cpp 0.6B, prompt, tokens/s | 14,584 | 14,812 | 14,674 |
| llama.cpp 0.6B, text, tokens/s | 356 | 365 | 352 |
| PPO, steps/s | 104,377 | 94,948 | 103,020 |
| Launch and wait, us | 4.8 | 5.4 | 5.8 |
| Allocate and free 1 MiB, us | 46 | 76 | 48 |
| Allocate and free 64 MiB, us | 94 | 122 | 105 |
| Managed memory, 128 MiB to the card, ms | 36 | - | 84 |
| Managed memory, 128 MiB back, ms | 41 | - | 38 |

## Windows with and without a VM

The same programs on Windows 11, without a VM (2026-12-30) and in a guest of Leandro VFIO (2026-12-31). Two values are the
lowest and highest of two or three runs.

| | native Windows | VM |
|---|---:|---:|
| Transformer training, tokens/s | 112,782 | 106,889 |
| Transformer, mixed precision, tokens/s | 281,298 | 268,293 |
| ResNet-18 mixed precision, images/s | 961 | 891 |
| the same, channels-last | 157 | 152 |
| llama.cpp 0.6B, prompt, tokens/s | 15,930 | 15,104 |
| llama.cpp 0.6B, text, tokens/s | 352 | 324 |
| PPO, steps/s | 38,850 to 43,462 | 43,241 to 45,643 |
| Launch and wait, us | 8.4 to 37.6 | 13.3 to 15.7 |
| Allocate and free 1 MiB, us | 309 to 311 | 521 to 647 |
| Allocate and free 64 MiB, us | 2,290 to 2,746 | 3,094 to 5,163 |
| Managed memory, 128 MiB to the card, ms | 122 to 131 | 119 to 124 |
| Managed memory, 128 MiB back, ms | 1,191 to 1,229 | 1,265 to 1,293 |
| Start a program, ms | 121 to 124 | 220 to 310 |
| Create a context, ms | 55 to 56 | 103 to 149 |

- **Most of what is slow in the VM is slow in Windows itself:** PPO, channels-last, managed memory.
- The VM costs time where memory is freed and where a program starts.
- Not quite the same conditions: native with driver 610.88, all 16 threads and a few programs in the background; the VM
  with 621.47 and 8 vCPUs. The VM's highest times are from a run right after the start of Windows.

## Compute, two at a time

Sum of both, two native programs against two VMs (VFIO Linux, 2026-12-26):

| | 2x native | 2 VMs | |
|---|---:|---:|---:|
| Transformer training, tokens/s | 94,000 | 98,200 | 105 % |
| ResNet-18 mixed precision, images/s | 1,093 | 1,123 | 103 % |
| llama.cpp 0.6B, text, tokens/s | 273 | 310 | 114 % |
| PPO, steps/s | 143,200 | 103,100 | 72 % |
| Managed memory, 256 MiB changed by the GPU, ms | 171 | 600 | 28 % |

## 3D, Windows guest

| | native Windows | VM | |
|---|---:|---:|---:|
| 3DMark Time Spy, graphics | 8,100 and 8,137 | 8,020 | 99 % |
| 3DMark Time Spy, CPU | 9,043 and 8,842 (16 threads) | 5,145 (8 vCPUs) | 58 % |
| 3DMark Steel Nomad | 2,001 | 1,913 and 1,936 | 96 % |
| Superposition, 1080p Medium, D3D11 | 14,650 and 14,019 | 14,366 and 14,247 | 100 % |

- With a browser open on the host the VM's graphics scores fall by up to 13 %: the desktop takes its part of the card.
- Two Windows VMs with Superposition reach 98 to 99 % of one VM's frame rate together. Two at once on native Windows
  reach 87 to 92 % of one.

## Host CPU

Cores busy on the host for one VM, everything included:

| | native | VirtIO | VFIO |
|---|---:|---:|---:|
| idle | 0.00 | 0.01 | 0.03 |
| Transformer training | 1.00 | 0.96 | 1.19 |
| PPO | 1.00 | 0.95 | 1.91 |

Under VFIO a thread watches the doorbells while work runs. It rests in `MWAITX`, which costs little power but counts as
busy.

## What each fast path brings

A Linux guest of Leandro VFIO with one path switched off at a time. On a new card a value like the right one says which path
does not work there.

| Off | Slower | native | all on | without |
|---|---|---:|---:|---:|
| BAR1 pool: a window of video memory without exits | launch, us | 2.1 | 2.1 | **47** |
| | launch and wait, us | 4.8 | 5.5 | **49** |
| | copy 4 KiB to the card, us | 5.8 | 6.7 | **44** |
| | allocate 1 MiB, us | 61 | 62 | 121 |
| Page with clock and doorbell | launch, us | 2.1 | 2.1 | 4.1 |
| | launch and wait, us | 4.8 | 5.5 | 8.6 |
| Doorbells as eventfds | copy 4 KiB to the card, us | 5.8 | 6.7 | 9.5 |
| BAR2 as memory | start a program, ms | 200 | 294 | 447 |
| | create a context, ms | 89 | 127 | 221 |
| Page for TLB invalidates | first touch of 128 MiB managed memory, ms | 35 | 46 | 70 |
| Module `leandro_uvm` | allocate and free 64 MiB, us | 164 | 207 | 372 |
| | managed memory | yes | yes | **none** |

- Switching off the interrupt re-arm, the eventfd for firmware calls or compression changed nothing here that stands out
  from the noise. Compression counts in 3D.
- One run each on 2026-12-31, with everything on and native two. Measured with a build that still had a switch for
  each path; most are fixed in the alpha. What the paths do: [traps and fast paths](wiki/traps-and-fast-paths.md).

## QEMU

Launches and copies are as fast as under Cloud Hypervisor. VirtIO allocates memory more slowly there
([values](qemu.md#results)).

## Measure it yourself

- `cucheck --bench` from [tools/cuda-check](../tools/cuda-check/README.md): 45 seconds, Linux and Windows.
- [tools/cuda-suite](../tools/cuda-suite): the programs of the first table.
- Older and further measurements: [records](../llm/design/performance-records.md).
