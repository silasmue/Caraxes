<!-- SPDX-License-Identifier: GPL-2.0-only -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# leandro_kvm: device registers answered inside KVM

An optional host module and an experiment. Leandro VFIO works without it and uses it
only with `LEA_KVM=1` and a VMM that binds the windows.

A guest's access to an emulated register normally leaves KVM, wakes the VMM's thread, crosses a
socket to the device process and comes back. With the module, a device on KVM's MMIO bus answers
instead. It reads the register from memory the device process shares with it, and puts a store into
a ring there. The vCPU stays in the kernel.

The module touches no GPU and knows nothing about one. It does not replace or change the NVIDIA
driver, so a desktop on the card keeps running.

## Build, load, remove

```
make                            # needs the headers of the running kernel
sudo insmod leandro_kvm.ko
./lkvm-test                     # about 15 s, uses /dev/kvm and small VMs of its own
sudo rmmod leandro_kvm          # refused while a program has /dev/leandro_kvm open
```

A kernel update needs a new build. The module is not signed: a kernel that enforces signatures or
runs in lockdown mode refuses it.

**A bug in a kernel module can freeze or corrupt the whole host.** Save your work first, and stop
what must not be lost.

## Interface

`leandro_kvm.h` describes it. One open file is one window of guest physical address space, with two
sides:

- **The device** opens `/dev/leandro_kvm`, maps `struct lkvm_shared`, calls `LKVM_SETUP` and sets
  `policy[]`: pass an access to the VMM (the default), plain memory, a store into the ring, or a
  store that waits until the device is done with it. A window of up to 16 KiB has a policy for each
  32-bit register. A larger one has a single policy, and only stores can be taken.
- **The VMM** has the VM and knows where the guest put the BAR. It gets the file from the device and
  calls `LKVM_BIND`, again after the BAR moved, and `LKVM_UNBIND`.

The device offers the file as an ioregionfd sub-region of the vfio-user protocol
(`VFIO_USER_DEVICE_GET_REGION_IO_FDS`), with the meaning the specification gives it: with
`KVM_IOREGION_POSTED_WRITES` a store is done once it is in the ring, without it the vCPU waits for
the device. The kernel's ioregionfd was an RFC in 2021 and never merged. With it, a VMM would make
one KVM call instead of `LKVM_BIND`.

The device takes ring entries from `tail` up to `head`. It must empty the ring before it answers an
access that came through the VMM, because a full ring sends stores that way. Before it sleeps it
sets `sleeping` and looks at `head` once more; the module then signals the eventfd.

A wait ends after `wait_us` at the latest (at most 10 ms), so a dead device slows a guest down but
does not hang it. The module believes nothing in the shared area; it only bounds what it reads.

## Limits

- x86 without IBT only.
- KVM exports `kvm_io_bus_register_dev` to no module. It is looked up by name, which is acceptable
  for an experiment and not for upstream.
- `/dev/leandro_kvm` is open to every user, like `/dev/kvm`: it reaches only a VM whose file the
  caller holds.
- Interrupts are not handled yet.
