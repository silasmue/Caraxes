<!-- SPDX-License-Identifier: MIT -->
# Troubleshooting

Start with the checks. They read only and say what is missing:

```sh
vfio-user-nvgpu doctor --vm vm.toml
```

## Leandro VFIO

| You see | Reason and remedy |
|---|---|
| the device refuses the card | only the RTX 2070 is tested: [other cards](requirements.md#other-cards) |
| the device refuses the host driver | its version has no table in the device. Install 620.85.02 |
| "ROM import failed" | the file is not a ROM of a `10de:1f02` card. Dump it from your own card, do not take one from the internet |
| not enough video memory | close programs on the host or lower `vram_mib`. `nvidia-smi` shows who uses it |
| the first start after switching on the computer fails while guest RAM is registered | start it again |
| Linux guest: `nvidia-smi` finds no device | look for `RmInitAdapter` in `dmesg`. Then send a [report](reporting.md) |
| Linux guest: `cudaMallocManaged`, `cudaMallocAsync` or `cuMemCreate` fails with 801 | [managed memory](requirements.md#managed-memory) |
| Windows: code 18 or 43 in the Device Manager | the card must sit in PCI slot 6; `leandro-vm` does that. After a driver update restart Windows |
| Windows: no picture | the monitor is emulated. Connect with Remote Desktop or Sunshine |
| slow under QEMU | expected for work that traps often. The patched Cloud Hypervisor avoids most of it |

## Leandro VirtIO

| You see | Reason and remedy |
|---|---|
| "API mismatch" or `nvidia-smi` fails in the guest | user space and host driver differ. Install exactly the host's version |
| "Generic operating system error" from `nvidia-smi`, CUDA finds no card | `/usr/bin/nvidia-modprobe` of NVIDIA's installer looks for a PCI card and fails. Remove it, or install with `--no-nvidia-modprobe`; the guest package turns Ubuntu's off |
| no `/dev/nvidia0` in the guest | `virtio_nvrm.ko` is not loaded or built for another kernel |
| QEMU ends with an assertion in `virtio_id_to_name` | it was started by hand with id 60. Use [38](qemu.md#leandro-virtio) |
| "registration budget exceeded" in the backend's log | a program registers more than 1 GiB of guest memory. Raise `LEA_MAX_PIN_TOTAL_MIB` (MiB) in the starter's environment |

## Look further

- The device's log names its settings at the top and a reason for each refusal. The host's kernel log names the device's
  process in every `NVRM: Xid` line.
- Test the card in the guest: [cuda-check](../tools/cuda-check/README.md), about 40 seconds.
- Report a problem: [reporting.md](reporting.md). One command collects the logs and removes names and addresses.
