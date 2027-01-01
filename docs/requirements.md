<!-- SPDX-License-Identifier: MIT -->
# Requirements

## Host

| | Leandro VFIO | Leandro VirtIO |
|---|---|---|
| CPU, OS | x86-64, Linux with KVM | same |
| NVIDIA driver | open kernel modules, GSP firmware on; 620.85.02 | open kernel modules; 620.85.02 |
| Card | RTX 2070 (TU106, PCI `10de:1f02`) | any card of the driver should do; tested on the RTX 2070 |
| Hypervisor | [QEMU](qemu.md) 11.2 unpatched, or Cloud Hypervisor v55.0 with our [patches](../patches/README.md) | same; here the patches are a must for Cloud Hypervisor |
| RAM | 6 GiB per VM and 4 GiB for the host | 6 GiB per VM and 4 GiB for the host |
| Rights | `/dev/kvm`, `/dev/nvidia*`; `cap_sys_admin` on the device program | `/dev/kvm`, `/dev/nvidia*` |

- `tools/make-linux-guest` sets `memory_mib = 6144` in `vm.toml`. Lower it there to give the VM less RAM.
- The host keeps using the card. The driver stays loaded, nothing is unbound.
- `cap_sys_admin` is needed to register the guest's RAM with the driver. The device raises it on one thread around
  three calls and starts no other program.
- A VM gets a fixed part of the video memory. At least 1 GiB stays with the host.
- Another host driver version is accepted if the device knows it (610.57.04, 615.71.09, 621.73.07), but only
  620.85.02 is tested. An unknown version is refused.

## Cards and guests

What ran where is in the [list of tested cards](tested.md), so far one: the RTX 2070.

- **Leandro VFIO refuses other cards.** `--allow-untested-gpu` lifts that, at your own risk. The device shows the guest an
  RTX 2070 whatever the host has, and its channels are Turing's.
- **Leandro VirtIO** passes the host's card through as it is and refuses none.
- [Test your card](new-card.md) and send the result.
- Six other chips, Turing to Blackwell, exist as pure emulation: drivers start on them and compute nothing. That is for
  driver developers.

## Managed memory

`cudaMallocManaged` on demand needs more in a Linux guest under Leandro VFIO: the host module
[leandro_uvm](../host-module/leandro_uvm/README.md), built for the running kernel and driver. Load it again after
each start of the host. Without it the guest's card has no unified memory, and CUDA refuses with error 801:

- managed memory,
- virtual memory management (`cuMemAddressReserve`, `cuMemCreate`); PyTorch needs it for `expandable_segments`,
- allocation in stream order (`cuMemAllocAsync`, `cudaMallocAsync`) and sharing memory through file descriptors.

Everything else works. Windows guests do not need it. Leandro VirtIO offers managed memory only as pinned guest RAM.
