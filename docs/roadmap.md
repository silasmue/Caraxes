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

As of 2026-12-23. The goal is the [target architecture](vfio/target-architecture.md) of Leandro VFIO:
a data, a control and an interrupt lane, as a real virtual function has them. The steps, in this order:

| Step | What | Done when |
|---|---|---|
| 1 | **Make the measured pages the default.** Writable interrupt tree, display status and the card's clock as pages, for Windows too; little new code | the four-guest gate passes with one configuration and a short list of differences per guest |
| 2 | **Measure.** Count what a doorbell still finds to do; find where PPO, reinforcement learning and Windows lose time | host CPU per VM and the late-work counters stand beside every benchmark |
| 3 | **Page tables finished at the invalidate.** Own page tables by default, `ALLOC_LAZY` gone where they work | the guest waits under 100 us per invalidate (median), no page-table work left at any doorbell |
| 4 | **Memory without copies.** A message that re-points a mapped page at runtime, with the Cloud Hypervisor change: BAR1 pages mapped twice instead of copied, BAR2 in VRAM | no compare and no merge at a doorbell on Linux, nouveau and Windows |
| 5 | **Channels ready before the first ring.** Built at the schedule RPC, the guest's own USERD on Windows, a channel can be withdrawn | the late-work counters are 0 on all guests, except held rings and changes an invalidate followed |
| 6 | **The doorbell without an exit.** The exit is most of what PPO loses. The doorbell page (`CARAXES_USERMODE_PAGE=1`) has none and brings PPO to 0.93 of native, but needs a polling thread. Without one, for Linux: the card's own doorbell page, writable, once steps 4 and 5 leave nothing to do at a ring; for the others one table per VM, rung in the kernel (a hook on today's ioeventfds, for Windows also a window of `leandro_kvm`) | no doorbell CPU in the device during the CUDA suite; PPO above 0.8 of native |
| 7 | **One control mechanism.** Interrupt tree, display and invalidate words in one description, answered in userspace or by `leandro_kvm` | the size-independent part of an allocation falls from about 1.1 ms to under 0.3 ms; the module beats step 1's pages, otherwise it stays off |
| 8 | **Slim and rename.** Every replaced switch is deleted with its step; then the pure rename below | at most five knobs |

Beside it, managed memory:

| Step | What |
|---|---|
| U1, done | Bring the replayable-fault proof of concept to 620, as the separate module `leandro_uvm` |
| U2, done for Linux | Forward the fault to the guest's nvidia-uvm: [managed memory](vfio/managed-memory.md), 1.3 to 4 times the native time |
| U3, done | Check whether a waiting fault blocks the desktop or other VMs: it does, up to 2 s if the guest never answers |

- Step 3 so far (2026-12-23, Linux only): in one run of the short CUDA tests the guest waits 0.66 to
  0.73 s for its 2,131 invalidates by default and 0.36 to 0.39 s with own page tables. Writing the
  tables and dropping the TLB takes 7 us of an invalidate, but the median wait is still above 100 us.
  The night's changes brought an invalidate to 54 us (one page) and 109 us (32 pages), and 64 MiB to
  0.17 ms allocated and 0.23 ms freed, with `leandro_kvm`
  ([memory-free](research/memory-free-2026-12-23.md#the-night-after)).
- Steps 1 and 2 need the card. The code of steps 2 to 6 can be written and unit-tested without it.
- The goal for memory, 64 MiB allocated and freed in under 0.5 ms, needs steps 3, 4 and 7. The scrubbing
  of freed memory is solved ([4.4 ms before, 1.3 now](research/memory-free-2026-12-23.md)).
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
