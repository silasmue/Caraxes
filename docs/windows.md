<!-- SPDX-License-Identifier: MIT -->
# A Windows 11 guest (experimental)

Desktop, Direct3D 11 and 12, CUDA, NVENC and NVDEC work with NVIDIA's normal driver 621.47 under the patched Cloud
Hypervisor. Under QEMU CUDA is tested, graphics are not. Read the
[known issues](known-issues.md#windows-guests-experimental) first.

## Install

You need:

- the [quickstart](quickstart.md) up to step 2, plus `swtpm`, `bsdtar` and `mkisofs`
- a Windows 11 x64 ISO from [Microsoft](https://www.microsoft.com/software-download/windows11), or the
  [Enterprise evaluation](https://www.microsoft.com/evalcenter)
- NVIDIA's driver **621.47** for GeForce and Windows 11, the `.exe` from [nvidia.com](https://www.nvidia.com/drivers)
- 30 GB of free disk space

```sh
tools/make-windows-guest vms/windows --iso Win11.iso --driver 621.47.exe    # 15 to 40 minutes, no questions
tools/leandro-vm run vms/windows/vm.toml
```

- The installation has no network and no card. `--show` opens a window to watch it; `--index` selects another edition.
- At the first start with the card Windows installs the driver, and the guest restarts once.
- The script is new. Its parts are tested, a complete run from the ISO is not.

## Connect

- **Remote Desktop:** `127.0.0.1:3389`, user `leandro`, password in `vms/windows/password.txt`.
- **Games and 3D:** install Sunshine in the guest and connect with Moonlight. Remote Desktop does not show the card's
  own display.

## Use a guest you have

- Leandro uses UTC for the hardware clock, so in an existing Windows guest, set
  `HKLM\SYSTEM\CurrentControlSet\Control\TimeZoneInformation\RealTimeIsUniversal` (DWORD) to `1` instead of the default local time.
- Install the VirtIO storage and network drivers before you change the machine.
- Set `guest = "windows"` in [vm.toml](configuration.md) and start it with `tools/leandro-vm`.
- Install NVIDIA's driver 621.47. If the Device Manager then shows code 43 or 10, the driver does not use the GSP
  firmware: run [gpu.ps1](../tools/windows/guest/gpu.ps1) as administrator. It sets `EnableGpuFirmware` for the card and
  restarts Windows.
- Starting QEMU yourself: put the card into PCI slot 6 (`addr=6`). In other slots the driver stopped with code 18.

## Check

```powershell
nvidia-smi
.\cucheck.exe          # from a release, or tools/release/cucheck.sh; 40 seconds
```

`cucheck` without `--faults` must report no failure except the ones in the [known issues](known-issues.md).
