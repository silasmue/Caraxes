<!-- SPDX-License-Identifier: MIT -->
# Roadmap

The lines of work carry dragon code names ([naming](naming.md)). The previous roadmap, as of
2026-09-27, is in [history](history/caraxes-roadmap-2026-09-27.md).

## Caraxes: NVIDIA

- **Leandro VFIO (v2), today's work.** A synthetic TU106 over vfio-user for stock drivers:
  Linux 615, Windows 11, nova-core and nouveau with NVK on one device binary. State in the
  [README](../README.md#status-2026-09-30), defects in [known issues](vfio/known-issues.md).
- **Leandro VirtIO (v1), the NVIDIA VirtIO path.** API forwarding over vhost-user, unchanged
  since 2026-09-24; the reference for allocation-heavy work and the other side of the
  [v1-against-v2 benchmark](vfio/benchmark.md).
- **Goal.** The ranked weaknesses of [leandro.md](leandro.md#122-weaknesses-ranked-by-what-they-cost-the-goals)
  removed by Christmas 2026 ([the road](leandro.md#123-the-road-to-christmas-2026)).

## Meleys: AMD

- Planned: a VirtIO and a VFIO variant. Nothing exists yet; `virtio-kfd` is a name proposal.
- Reference for the VirtIO variant: virtio-gpu DRM native context, upstream for amdgpu.

## Dreamfyre: Intel

- Planned: a VirtIO and a VFIO variant. Nothing exists yet; `virtio-xe` is a name proposal.
- Reference for the VirtIO variant: virtio-gpu DRM native context, in review for Intel.

## Sunfyre: the common protocol

- Planned: one GPU virtualisation protocol that every variant speaks.
- Groundwork: the [table-described forwarding proposal](virtio/virtio-uapi.md) from
  Leandro VirtIO. Shared code is extracted only after a second backend shows common
  requirements.

## Next

As of 2026-12-24. The goal is the [target architecture](vfio/target-architecture.md) of Leandro VFIO:
a data, a control and an interrupt lane, as a real virtual function has them. The steps, in this order:

| Step | What | Done when |
|---|---|---|
| 1 | **Make the measured pages the default.** Writable interrupt tree, display status and the card's clock as pages, for Windows too; little new code | the four-guest gate passes with one configuration and a short list of differences per guest |
| 2 | **Measure.** Count what a doorbell still finds to do; find where PPO, reinforcement learning and Windows lose time | host CPU per VM and the late-work counters stand beside every benchmark |
| 3 | **Page tables finished at the invalidate.** Own page tables by default, `ALLOC_LAZY` gone where they work | the guest waits under 100 us per invalidate (median), no page-table work left at any doorbell |
| 4 | **Memory without copies.** A message that re-points a mapped page at runtime, with the Cloud Hypervisor change: BAR1 pages mapped twice instead of copied, BAR2 in VRAM | no compare and no merge at a doorbell on Linux, nouveau and Windows |
| 5 | **Channels ready before the first ring.** Built at the schedule RPC, the guest's own USERD on Windows, a channel can be withdrawn | the late-work counters are 0 on all guests, except held rings and changes an invalidate followed |
| 6 | **The doorbell without an exit.** The exit is most of what PPO loses. The doorbell page (`CARAXES_USERMODE_PAGE=1`) has none and brings PPO to 0.93 of native, but needs a polling thread. Without one, for Linux: the card's own doorbell page, writable, once steps 4 and 5 leave nothing to do at a ring; for the others one table per VM, rung in the kernel (a hook on today's ioeventfds; Windows rings some values outside them) | no doorbell CPU in the device during the CUDA suite; PPO above 0.8 of native |
| 7 | **One control mechanism.** Interrupt tree, display and invalidate words in one description, answered in userspace. The host module `leandro_kvm` was tried for it and [removed](vfio/leandro-kvm.md) on 2026-12-26: not faster | the size-independent part of an allocation falls from about 1.1 ms to under 0.3 ms |
| 8 | **Slim and rename.** Every replaced switch is deleted with its step; then the pure rename below | at most five knobs |

Beside it, managed memory:

| Step | What |
|---|---|
| U1, done | Bring the replayable-fault proof of concept to 620, as the separate module `leandro_uvm` |
| U2, done for Linux | Forward the fault to the guest's nvidia-uvm: [managed memory](vfio/managed-memory.md), 1.4 to 2.2 times the native time |
| U3, done | Check whether a waiting fault blocks the desktop or other VMs: it does, up to 2 s if the guest never answers |

- So far (Linux, behind switches): own page tables are finished at the invalidate (step 3), a doorbell needs no exit
  but still the polling thread (step 6), and allocations are below their goal (step 7). Training and llama.cpp run at 97 to 100 % of native, PPO at 94 %, a program's start and end at
  100 % ([suite](vfio/cuda-suite-2026-12-24.md)). 64 MiB are allocated and freed in 0.21 ms, 1 MiB in 0.09 ms.
- Still far from native: managed memory that CPU and GPU change in turn (45 %).
- Nothing of it is a default before Windows has passed the gate.
- Leandro VirtIO stays the yardstick, and the better choice for many Linux VMs on one card.
- The [known issues](vfio/known-issues.md#open) stay open beside the steps, in their order there.

The rename, with the same knobs and defaults:

- `caraxes/` becomes `vfio/`; every path in scripts, tools, crates, CI, checks and docs
  follows, including the doc paths code still names from before the docs split;
- `CARAXES_*` becomes `LVFIO_*`, v1-only variables become `LVIRTIO_*`, `LEA_*` stays where
  both versions or Leandro-Test share it (for example `LEA_BASE_IMAGE`, `LEA_VM_DIR`);
- the device prints one warning line for each old variable still set, naming its
  replacement, and does not honour it; tests cover both;
- "Caraxes" in comments, log messages, help and script texts becomes "Leandro VFIO";
- unchanged: the names listed as kept in [naming](naming.md#prefixes-and-directories-today).
