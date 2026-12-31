<!-- SPDX-License-Identifier: MIT -->
# Roadmap

The previous roadmap, as of
2026-09-27, is in [history](../history/roadmap-2026-09-27.md).

## Leandro: NVIDIA

- [Leandro VFIO](vfio/guest-support.md) runs stock guest drivers.
- [Leandro VirtIO](../../docs/virtio/README.md) forwards driver calls. Both variants
  [run under QEMU](../../docs/qemu.md).

## AMD

- Planned: a VirtIO and a VFIO variant. Nothing exists yet; `virtio-kfd` is a name proposal.
- Reference for the VirtIO variant: virtio-gpu DRM native context, upstream for amdgpu.

## Intel

- Planned: a VirtIO and a VFIO variant. Nothing exists yet; `virtio-xe` is a name proposal.
- Reference for the VirtIO variant: virtio-gpu DRM native context, in review for Intel.

## shared transport: the common protocol

- Planned: one GPU virtualisation protocol that every variant speaks.
- Groundwork: the [table-described forwarding proposal](../../docs/virtio/virtio-uapi.md) from
  Leandro VirtIO. Shared code is extracted only after a second backend shows common
  requirements.

## Next

As of 2026-12-30. Speed is close to its goal, so function comes first:

1. **Close the gaps of the CUDA check.** Five Windows cases need a native Windows run to tell which answer is right.
   Then the slow parts of Windows: managed memory back to the host, allocations, PPO ([launch timing](vfio/launch-path.md)).
2. **QEMU beside Cloud Hypervisor.** Both versions run on unpatched QEMU 11.2 ([qemu.md](../../docs/qemu.md)). Next: the same gate on both.
3. **A small manager.** It starts and stops devices, checks free video memory and BAR1 first, and keeps profiles.
4. **Host CPU use.** Most of the device's share is the thread that watches the doorbell page
   ([measured](performance-records.md#host-cpu-2026-12-29)).
5. **Newer cards.** GB206 starts in emulation ([gate](vfio/blackwell-gate.md)). CUDA needs a recording from a real card, execution needs the card itself.
6. **New driver versions with less handwork.** The CUDA check and the ABI tables are the base.

The [target architecture](vfio/target-architecture.md) with its data, control and interrupt lanes stays the design. The host
module `leandro_kvm` was tried for it and [removed](vfio/leandro-kvm.md): it was not faster. `leandro_uvm` stays, for
[managed memory](vfio/managed-memory.md) in Linux guests. An unanswered fault there can hold up other users of the card for up to 2 s.
