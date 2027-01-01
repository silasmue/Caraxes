<!-- SPDX-License-Identifier: MIT -->
# Leandro

**One NVIDIA card, several virtual machines, and the host keeps using it.** No vGPU licence, no SR-IOV, no
passthrough. The guest runs NVIDIA's normal driver with CUDA, Vulkan and video encoding.

> **Alpha.** Tested on one machine with one RTX 2070. Run only guests you trust: the isolation has not been audited.

| | Leandro VFIO | Leandro VirtIO |
|---|---|---|
| The guest sees | a PCI card, an RTX 2070 | a virtio device |
| Guest driver | NVIDIA's own, unmodified | Leandro's kernel module and NVIDIA's libraries |
| Guests | Linux, **Windows 11 (experimental)**, nouveau, nova-core | Linux |
| Guest and host driver version | independent | must match |
| Hypervisor | stock QEMU 11.2 or patched Cloud Hypervisor | same |
| Cards | RTX 2070; others only as an experiment | every card of the driver should do |

![The two architectures side by side](docs/img/leandro-two-architectures.svg)

Leandro VFIO plays the card's firmware for the guest's driver, checks its page tables and runs its work on the host's
driver. Leandro VirtIO forwards the driver's calls. [How it works](docs/architecture.md).

## Start

```sh
cargo build --release -p vfio-user-nvgpu
sudo tools/rom-import.sh --sysfs 0000:01:00.0 --rom-dir /tmp/leandro-rom   # your own card's ROM
tools/make-linux-guest vms/linux                                           # Ubuntu 24.04 with NVIDIA's driver
tools/leandro-vm run vms/linux/vm.toml
```

The missing steps between these lines are in the [quickstart](docs/quickstart.md). For Leandro VirtIO there is
[another one](docs/virtio/quickstart.md).

## How fast

RTX 2070, one VM, the host's desktop with two monitors on the same card:

| | without a VM | Leandro VFIO | |
|---|---:|---:|---:|
| Transformer training, tokens/s | 100,962 | 103,774 | 103 % |
| llama.cpp 0.6B, text, tokens/s | 356 | 352 | 99 % |
| PPO (many small kernels), steps/s | 104,377 | 103,020 | 99 % |
| Allocate and free 64 MiB, us | 94 | 105 | 90 % |
| Managed memory, 128 MiB to the card, ms | 36 | 84 | 43 % |
| 3DMark Time Spy, graphics, Windows | 8,100 | 8,020 | 99 % |

Values a few percent above 100 % are noise. Two VMs at once, VirtIO, Windows with CUDA and the conditions:
[performance](docs/performance.md).

## Your card

Only the RTX 2070 is [tested](docs/tested.md). [Test yours](docs/new-card.md): one script, a few minutes with a running guest, and an
issue with the result.

## What does not work

- Windows guests are experimental. Some CUDA calls are slow there, mostly as on Windows without a VM.
- Managed memory, `cudaMallocAsync` and virtual memory management in a Linux guest need an extra host module.
- One card per VM, no live migration, no guaranteed share of the card.

The full list: [known issues](docs/known-issues.md).

## Documentation

[Quickstart](docs/quickstart.md) · [Requirements](docs/requirements.md) · [Configuration](docs/configuration.md) ·
[Troubleshooting](docs/troubleshooting.md) · [Architecture](docs/architecture.md) · [Wiki](docs/wiki/README.md) ·
[everything](docs/README.md)

## Related projects

- Close to Leandro VFIO: [kayfabe](https://github.com/reindertpelsma/kayfabe), a stock guest driver on emulated hardware.
- Close to Leandro VirtIO: [nvkvm-pv](https://github.com/reindertpelsma/nvkvm-pv) and
  [virtio-nvgpu](https://github.com/nestrilabs/virtio-nvgpu), which forward the driver's calls.
- For AMD, Intel and Qualcomm: virtio-gpu with native contexts
  ([QEMU](https://www.qemu.org/docs/master/system/devices/virtio/virtio-gpu.html)).

## Licence

MIT, except the parts named in [LICENSES.md](LICENSES.md); the guest kernel modules are GPL-2.0. Leandro is not
affiliated with NVIDIA. NVIDIA's drivers, firmware and card ROMs are not part of it.
