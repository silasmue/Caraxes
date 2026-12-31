<!-- SPDX-License-Identifier: MIT -->
# Leandro 0.1.0-alpha.1

The first alpha: one NVIDIA card shared between the host's desktop and VMs, without vGPU licences and without giving the
card away.

**Use it only with guests you trust.** The isolation has not been audited, and everything was tested on one machine with
one RTX 2070.

- **Leandro VFIO:** the guest sees an RTX 2070 and runs NVIDIA's normal driver. Linux guests: CUDA, Vulkan, OpenGL,
  NVENC, NVDEC, a Wayland desktop. Windows 11 guests are experimental.
- **Leandro VirtIO:** Linux guests with our kernel modules and NVIDIA's user space.
- Host driver 620.85.02 with open kernel modules. QEMU 11.2 as it is, or Cloud Hypervisor v55.0 with our patches, which is
  faster and better tested.
- In a VM an RTX 2070 reaches 96 to 99 % of its native 3DMark graphics scores and native speed in most CUDA programs. Two
  known exceptions: managed memory, and in Windows freeing memory and starting a program ([numbers](performance.md)).

Start with the [quickstart](quickstart.md) and the [known issues](known-issues.md). The archive has the programs, the
scripts and the documentation; the ROM of your card, NVIDIA's drivers and Windows come from you.
