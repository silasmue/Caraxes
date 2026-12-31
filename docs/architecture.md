<!-- SPDX-License-Identifier: MIT -->
# Architecture

![The two architectures side by side](img/leandro-two-architectures.svg)

One card, one host driver, several VMs. Each VM has a host process of its own, an ordinary client of the host driver.
The two versions differ in where they cut the driver.

| | Leandro VFIO | Leandro VirtIO |
|---|---|---|
| The guest sees | a PCI card, an RTX 2070 | a virtio device |
| Guest driver | NVIDIA's own, unmodified, Linux or Windows | Leandro's kernel module and NVIDIA's user space |
| Host process | `vfio-user-nvgpu` | `vhost-user-nvrm` |
| What crosses the border | register accesses and the messages between driver and GSP firmware | the driver's ioctls |
| Guest and host driver version | independent | must match |
| Code | larger, tied to the chip | smaller, tied to the driver version |

## Leandro VFIO

- NVIDIA's driver is split in two: a part in the kernel and a part in the firmware of the card's GSP processor. Leandro
  VFIO **plays the firmware**. The guest's driver boots it, sends it messages and gets answers.
- **Video memory:** a fixed slice of the card. A guest address is an offset into it.
- **Page tables:** the guest writes its own, the card never reads them. The device checks each entry and puts it into a
  copy the card uses. An entry that points outside the slice or the guest's RAM is refused.
- **Work:** each channel of the guest runs on a host channel. Submitting needs no exit from the VM: the guest writes
  into shared pages, and a host thread rings the card's doorbell.
- **Display:** an emulated DisplayPort monitor with its own clock. It has no viewer; use streaming in the guest
  (Sunshine).

Source map: [vfio/architecture.md](vfio/architecture.md). Protocol: [vfio/vfio-user.md](vfio/vfio-user.md).

## Leandro VirtIO

- The guest module owns `/dev/nvidia*` and sends each driver call to the host over vhost-user.
- The host process checks the call, translates pointers, handles and file descriptors and repeats it on the host driver.
- Command buffers and doorbells are mapped into the guest, so submitting work costs no call.
- Video memory is counted per VM, not partitioned.

Source map: [virtio/architecture.md](virtio/architecture.md). Protocol: [virtio/virtio-uapi.md](virtio/virtio-uapi.md).

## Isolation

- Both versions check in the host process what a guest may do. **No hostile guest has been tested and the code has not
  been audited: run guests you trust.**
- VFIO: [isolation rules](wiki/isolation-rules.md). VirtIO: [security boundaries](virtio/security.md).
- Compute time on the card is shared by the host driver's scheduler. There is no guaranteed share per VM.

The [wiki](wiki/README.md) explains the concepts one page each, for driver and hypervisor developers.
