<!-- SPDX-License-Identifier: MIT -->
# Tested cards

**Verified** means: [cucheck](../tools/cuda-check/README.md) ran without a failure in a guest on this card, with the
version named here. An entry holds for its line only. [Add yours](new-card.md).

| Card | Chip, PCI id | Leandro VFIO | Leandro VirtIO | Date |
|---|---|---|---|---|
| GeForce RTX 2070 8 GiB | TU106, `10de:1f02` | **verified** | **verified** | 2026-12-31 |

No other card has a result yet.

## RTX 2070

Host: driver 620.85.02 (open modules), Linux 7.3.11, Ryzen 7 3800X, 32 GiB, desktop on the same card.

| Version | Guest, its driver | Hypervisor | cucheck | Also ran |
|---|---|---|---|---|
| VFIO | Linux, 620.85.02 | Cloud Hypervisor v55.0, patched | 56 ok | Wayland desktop, Vulkan, OpenGL, NVENC/NVDEC, 8 VMs at once |
| VFIO | Linux, 620.85.02 | QEMU 11.2 | 56 ok | graphics not tested |
| VFIO | Linux, 620.85.02 | Cloud Hypervisor v55.0, unpatched | 56 ok [1] | graphics not tested |
| VFIO | Linux, 620.85.02 proprietary | Cloud Hypervisor v55.0, patched | 56 ok | nothing else |
| VFIO | Windows 11, 621.47 | Cloud Hypervisor v55.0, patched | 55 ok, 1 skipped [2] | desktop, D3D11/D3D12, 3DMark, NVENC/NVDEC |
| VFIO | Windows 11, 621.47 | QEMU 11.2 | 55 ok, 1 skipped [2] | graphics not tested |
| VFIO | Linux, nouveau with NVK | Cloud Hypervisor v55.0, patched | - | offscreen Vulkan and compute |
| VFIO | Linux, nova-core | Cloud Hypervisor v55.0, patched | - | binds, unbinds, reloads |
| VirtIO | Linux, 620.85.02 | Cloud Hypervisor v55.0, patched | 56 ok | desktop |
| VirtIO | Linux, 620.85.02 | QEMU 11.2 | 56 ok [1] | graphics not tested |

[1] Tested on 2026-12-30 with the build before. [2] The skipped test shares memory through a Linux file descriptor.

### Nested virtualisation

A VM inside a guest with our card, 2026-12-31. An experiment, not a supported setup.

| Outer guest | Inside it | Result |
|---|---|---|
| Linux, QEMU | a small KVM guest while CUDA computes | works, cucheck 56 ok |
| Linux, Cloud Hypervisor | the same | the guest does not see the CPU's virtualisation; cause open |
| Linux, QEMU | Leandro VFIO again, with nova-core | binds, unbinds and reloads three times; the inner VM needs 1 GiB pages |
| Linux, QEMU | Leandro VFIO again, with NVIDIA's open driver | not reached: the outer VM stopped after the nova run; cause open |
| Windows 11, QEMU | WSL2 3.0.5 with CUDA | runs, cucheck 48 ok; in 8 tests the program crashed, and one of two runs left an Xid 31 on the host. Cause open, WSL2 without a VM is not compared |
