<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# Freeing memory, and own page tables (2026-12-23)

RTX 2070, one Linux guest at a time, no kernel module unless named, no new Xid in any run. Every
comparison ran in the order old, new, new, old. The native values are from the same day, some hours
earlier. No other guest was tested.

## Two causes

- **The scrub of freed memory.** With colour compression the guest kernel fills what it frees with its
  CE channel, which the device runs in software. The fill itself is a job of the device's copy engine,
  0.9 ms for 64 MiB. The device translated, checked and reported it page by page under its lock, 3 ms
  more, and every invalidate emptied its translation cache.
  Now it works in ranges, and an invalidate empties only the address space it names
  ([execution.md](../design/vfio/execution.md) §9.7).
- **The helper channel of the own page tables** shared COPY2 with those fills, so a TLB invalidate waited
  for the fill in progress. On COPY3 a commit takes 7 us instead of 76. A guest's own large copy on COPY3
  can still delay it.

| 64 MiB freed, medians | before | after |
|---|---|---|
| default | 3.6 to 4.2 ms | 0.68 to 1.0 ms |
| own page tables | 1.54 to 1.62 ms (scrub already fixed) | 0.73 to 0.92 ms |
| natively | 0.08 ms | |

- What is left of a free are three invalidates and four RPCs, each a trap of 100 to 250 us (read from one
  trace, with tracing on).
- With `leandro_kvm` (`LEA_KVM=1`, so without the BAR2 memfd) allocating 64 MiB takes 0.70 to 0.82 ms
  instead of about 0.5; freeing and launching are no faster.

## The same evening

Later that day the guest's invalidate got a page of its own (`LVFIO_INVALIDATE_PAGE=1`) and
`leandro_kvm` learned to answer the flush reads. Medians, alternating, two runs each, on a host busy with
other work, so not comparable with the table above:

| | before | with both |
|---|---|---|
| 1 MiB allocated | 380 us | 103 us |
| 1 MiB freed | 717 us | 177 us |
| 64 MiB allocated | 919 us | 272 us |
| 64 MiB freed | 1,553 us | 375 us |

About half of it comes without the module.

## The night after

Probes on the guest driver's own functions showed what was left: of 1.9 ms for a free of 64 MiB the guest
waited 1.8 ms for two TLB invalidates, and its own work took 80 us, as natively. Two causes in the device:

- **The wait for the scrub, under the device lock.** The fill of the freed memory ran on the device's
  copy engine, and the thread that waited for it held the lock, 300 us at a time. An invalidate that came
  meanwhile waited for the whole fill. The wait now needs no lock ([execution.md](../design/vfio/execution.md) §9.7).
- **A line of text.** The worker put the summary of every plan together before the guest could go on, on
  average 41 of 74 us, also when nobody read it.

Medians of six, in the order old, new, new, old, on a busy host (load about 10), both modules, invalidate
and doorbell page:

| | before | after |
|---|---|---|
| 1 MiB allocated / freed | 87 / 154 us | 88 / 138 us |
| 16 MiB allocated / freed | 229 / 643 us | 160 / 301 us |
| 64 MiB allocated / freed | 240 / 1,498 us | 225 / 326 us |

- With less load (about 5) the new device takes 74 / 99, 104 / 184 and 168 / 233 us.
- An invalidate takes 54 us for one page of 2 MiB and 109 us for 32 of them: comparing the BAR2 table
  pages 22 to 27, walking 6 to 27, planning 7 to 19, writing our tables 2 to 8, the card's TLB 7.

## The CUDA suite

Old is the device before both changes with the default configuration; new has both and own page tables
(`LEA_OWN_TABLES=1 LVFIO_ALLOC_LAZY=0`). Both runs of each:

| Test | old | new | native |
|---|---|---|---|
| `oom` | 0.94, 0.88 s | 0.43, 0.45 s | |
| `vram_churn` | 7.1, 6.8 s | 5.9, 5.7 s | |
| `convoom` | 6.5, 6.7 s | 5.9, 5.6 s | |
| `llama-medium`, with loading | 8.4, 7.8 s | 7.2, 7.2 s | 5.7 s |
| ResNet-18, first step | 1.53, 1.48 s | 1.30, 1.27 s | 1.19 s |
| ResNet-18 | 530, 531 img/s | 530, 530 | 537 |
| PPO | 76.4, 73.2 k steps/s | 71.8, 73.5 | 112.9 |
| reinforcement learning, mean of three | 1.57, 1.69 k transfers/s | 1.66, 1.68 | 2.44 |
| host CPU of the device | 0.28, 0.28 cores | 0.27, 0.27 | |

- Memory got faster, computing did not change. PPO and reinforcement learning stay at about two thirds of
  native; the cause is not measured yet.
- `nvrtc`, `uvm_migration` and `managed-oversub` fail with both devices, as they did before.
