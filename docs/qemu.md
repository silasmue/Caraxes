<!-- SPDX-License-Identifier: MIT -->
# Both versions under QEMU

Both devices run under unpatched QEMU 11.2.0. Tested on 2026-12-30 with CUDA, driver 620.85.02 on the host: in Linux
guests, and with Leandro VFIO in a Windows 11 guest. Graphics are not tested under QEMU.

| | Leandro VFIO | Leandro VirtIO |
|---|---|---|
| QEMU device | `vfio-user-pci` | `vhost-user-test-device-pci` |
| Works | CUDA including managed memory | CUDA without managed memory |
| Start | `vmm = "qemu"` in [vm.toml](configuration.md) | the same with `device = "virtio"` |

## Leandro VFIO

```sh
qemu-system-x86_64 -accel kvm -cpu host -smp 8 -m 6144M \
  -object memory-backend-memfd,id=ram,size=6144M,share=on -machine q35,memory-backend=ram \
  -device '{"driver":"vfio-user-pci","rombar":0,"socket":{"type":"unix","path":"gpu.sock"}}' ...
```

- The guest's RAM must be a shared memfd, or the device cannot map it.
- Windows needs the card in PCI slot 6 (`addr=6`). `tools/leandro-vm` does that.
- **Slower than Cloud Hypervisor for whatever traps:** QEMU has no ioeventfds for parts of a region and no accesses through
  shared memory, so each trapped access is a message on the socket. Submitting CUDA work does not trap.
- QEMU maps every area with the access rights of the whole region. The device therefore offers its read-only pages only to
  a client that announces `x_readonly_mmap_fds`
  ([patch](../patches/vfio-user-rs/0004-vfio-user-offer-read-only-areas-only-to-a-client-that-maps-them-so.patch)); under
  QEMU they trap.

## Leandro VirtIO

`vhost-user-test-device-pci` is QEMU's generic vhost-user device. It takes shared memory regions, which the
backend needs.

```sh
qemu-system-x86_64 -accel kvm -cpu host -smp 8 -m 6144M \
  -object memory-backend-memfd,id=ram,size=6144M,share=on -machine q35,memory-backend=ram \
  -chardev socket,id=nvrm,path=nvrm.sock \
  -device vhost-user-test-device-pci,chardev=nvrm,virtio-id=38,num_vqs=2,vq_size=256 ...
```

- **The device id.** QEMU looks up a name for each virtio id and stops with an assertion for one above its table
  (`hw/virtio/virtio.c`, `virtio_id_to_name`). Ours, 60, is above. Under QEMU the device therefore carries 38, an id
  without a Linux driver. The guest module takes both, 38 only with our shared memory region. A check of the range in
  QEMU, or an assigned id for the device, would end that.
- **"Failed preparing vhost-user memory table msg".** QEMU counts the mapped parts of the shared memory region as RAM and
  sends the table of regions again with each. Without `CONFIGURE_MEM_SLOTS`, which the backend does not offer, eight
  regions fit. The guest's RAM is in the first table, so the message is harmless.
- `vhost-user-nvrm` must be built with the feature of the host's driver version (`--features v620`).

## Results

Whole groups of the CUDA suite, no Xid on the host. The host's desktop ran on two monitors with 2560x1440. One run
each on 2026-12-30; native Linux from the day before ([performance](../llm/design/performance-records.md)), where the same values under Cloud
Hypervisor are.

| | native | VFIO, QEMU | VirtIO, QEMU |
|---|---:|---:|---:|
| Kernel launch, us | 2.1 | 2.1 | 2.6 |
| Launch and wait, us | 4.8 | 5.6 | 5.3 |
| Launch and sleep, us | 17.9 | 15.2 | 15.0 |
| Allocate and free 1 MiB, mean, us | 46 | 58 | 187 |
| Allocate and free 64 MiB, mean, us | 94 | 113 | 220 |
| Pinned copies to the card / back, GB/s | 13.1 / 13.2 | 13.0 / 13.1 | 13.1 / 13.2 |

Under Cloud Hypervisor VirtIO allocates and frees 1 MiB in 76 us. Why it takes longer here is open.
