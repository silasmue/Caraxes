<!-- SPDX-License-Identifier: MIT -->
# Known issues

State of the alpha, 2027-01-01. Details and evidence of the VFIO items:
[records](../llm/design/vfio/known-issues-2026-12-30.md).

## Both versions

- **Trusted guests only.** The isolation has not been audited ([architecture](architecture.md#isolation)).
- [Tested](tested.md) on one machine with one card.
- No live migration, no snapshots with a card attached.
- One card per VM, and only the first NVIDIA card of the host.
- A VM can keep the card busy. The host's desktop and other VMs get slower, and a job that hangs in the graphics engine
  can hold them up for some seconds.

## Leandro VFIO

- **Video memory is fixed at start** and taken from the host for as long as the VM runs. A VM that does not fit is refused.
  Host RAM is only checked before the start: VMs that start together can use up more than there is.
- **A VM with less than 1 GiB of video memory** has little room for CUDA itself: programs with very large stacks or many
  contexts end with "out of memory".
- **Managed memory**, `cuMemAllocAsync` and virtual memory management in a Linux guest need a host module
  ([requirements](requirements.md#managed-memory)). Managed memory is slower than natively: about 84 ms for
  128 MiB to the card, natively 36.
- **A failed `assert` in a kernel** is often reported as error 719 (launch failed) in a Linux guest, natively 710. The
  program is stopped either way.
- **When the host's driver refuses to free or unmap something**, the device logs it and goes on. Restart the VM then. Not
  seen in any test so far.
- **nouveau:** vkmark's cube scene loses the device under nouveau with NVK. Offscreen work passes.
- **No AV1**, as on the real card.
- **No picture before the guest's driver runs:** firmware and boot menu do not appear on the emulated monitor. The guests
  boot with UEFI, but the display driver in the card's ROM is left out, it waits for hardware the device does not have.
  Use the serial console the starter names.

### Windows guests (experimental)

- **Slow as Windows itself:** freeing 64 MiB takes 3.7 ms, managed memory back to the CPU 1.3 s for 128 MiB, programs with
  many small kernels reach 40 % of Linux. Windows without a VM is nearly as slow
  ([values](performance.md#windows-with-and-without-a-vm)).
- **Slow because of the VM:** starting a program and creating a context take about twice as long, freeing memory half as
  long again.
- A trap in a kernel comes back as error 700, without a VM as 719, an `assert` as 700 instead of 710. The program is
  stopped either way.
- A kernel that never ends is not stopped by Windows. End its process.
- After the card was switched off and on in the Device Manager, CUDA finds it again only half a minute later.
- The NVIDIA Control Panel closes at once. Settings that need it cannot be changed.
- Windows stopped once in a test that provokes faults on purpose. It did not happen again in three repeats.

## Leandro VirtIO

- The guest needs NVIDIA's user space in exactly the host's version, and a new one after each host update.
- No Windows guest. Managed memory only as pinned guest RAM, and only with `LEA_MANAGED_COMPAT=1`.
- Memory shared between processes (CUDA IPC) leaves about 10 MiB counted against the pin limit until the VM ends.
- Under QEMU the device borrows the virtio id 38, because QEMU does not know ours ([QEMU](qemu.md#leandro-virtio)), and
  allocating video memory takes more than twice as long as under Cloud Hypervisor.
