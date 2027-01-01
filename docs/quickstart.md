<!-- SPDX-License-Identifier: MIT -->
# Quickstart: Leandro VFIO

From a checkout to `nvidia-smi` in a VM, with stock QEMU. Check the [requirements](requirements.md) first: one
RTX 2070, driver 620.85.02 with open modules, a guest you trust. For Leandro VirtIO see
[virtio/quickstart.md](virtio/quickstart.md).

## 1. Install

- Arch: `sudo pacman -S rustup qemu-base edk2-ovmf swtpm python`
- Other systems: Rust, Python 3.11 or newer, **QEMU 11.2** (older ones have no `vfio-user-pci`), OVMF, swtpm for Windows.

```sh
git clone https://github.com/silasmue/Caraxes leandro && cd leandro
cargo build --release -p vfio-user-nvgpu
sudo install -m 750 -g kvm target/release/vfio-user-nvgpu /usr/local/bin/
sudo setcap cap_sys_admin+p /usr/local/bin/vfio-user-nvgpu
```

- With rustup the build takes the pinned Rust 1.89. Another compiler works too, with a few warnings.
- Without a compiler: unpack the [release archive](https://github.com/silasmue/Caraxes/releases), install and `setcap`
  its `bin/vfio-user-nvgpu` instead, and go on in its directory. It has the same `tools/` and `docs/`.
- `cap_sys_admin` lets the program register the guest's memory with the driver. Whoever may start it gets that right, so
  keep it to trusted users: here the group `kvm`, which also gives access to `/dev/kvm`. `id -nG`
  must show it; if not: `sudo usermod -aG kvm "$USER"`, then log in again.

## 2. Import the ROM of your card

The guest's driver reads the card's ROM. It is NVIDIA's and the board maker's, so it is not in this repository. Read it
from your own card:

```sh
lspci -d 10de::0300                                                      # the address, for example 01:00.0
rom=$(mktemp -d) &&
sudo tools/rom-import.sh --sysfs 0000:01:00.0 --rom-dir "$rom" &&
sudo chown -R "$(id -u)" "$rom" && mkdir -p ~/.local/share &&
mv -T "$rom" ~/.local/share/leandro
```

The move fails if the destination is a nonempty directory. A file you dumped before works too:
`tools/rom-import.sh my-rom.bin`. The programs look in `~/.local/share/leandro`; for another place pass
`--rom-dir DIR` to `doctor` and `run` as well.

## 3. A Linux guest

```sh
tools/make-linux-guest vms/linux         # Ubuntu 24.04 with NVIDIA's driver, 5 to 15 minutes, about 10 GB
vfio-user-nvgpu doctor --vm vms/linux/vm.toml
tools/leandro-vm run vms/linux/vm.toml
```

- It installs your first `~/.ssh/id_*.pub` for the login, needs 15 GB of free space and keeps the download in
  `~/.cache/leandro`.
- Some parts of CUDA need the host module `leandro_uvm` ([list](requirements.md#managed-memory)). `doctor` does not say
  when it is missing.
- A disk of your own should work too: UEFI and NVIDIA's driver, no module options needed. The open one is what we
  test with; the proprietary 620.85.02 passed cucheck too. Ubuntu's cloud images
  need `linux-generic` for a picture, their own kernel lacks a module that `nvidia-drm` uses.

In a second terminal, about 20 seconds later:

```sh
ssh -p 2222 leandro@127.0.0.1 nvidia-smi
```

It shows `Leandro VFIO` with your board's name and 4096 MiB. To switch the guest off: `ssh -p 2222 leandro@127.0.0.1
sudo poweroff`, or Ctrl-C in the first terminal.

**Does it compute?** `nvidia-smi` does not show that. [cuda-check](../tools/cuda-check/README.md) does, in a minute. Without
`leandro_uvm`, `virtual-memory`, `remap`, `stream-pool` and `share-fd` fail with error 801
([why](requirements.md#managed-memory)), everything else passes; the many `odd-printf` lines are the output of a test.

```sh
if [ -x bin/cucheck ]; then
  scp -P 2222 bin/cucheck leandro@127.0.0.1:                    # release
else
  tools/release/cucheck.sh && scp -P 2222 tools/cuda-check/out/cucheck leandro@127.0.0.1:
fi && ssh -p 2222 leandro@127.0.0.1 ./cucheck
```

## 4. A Windows guest (experimental)

[windows.md](windows.md): install Windows 11 once without the card, then add NVIDIA's driver.

## 5. Next

- Video memory, CPUs, network: [configuration.md](configuration.md).
- **Faster:** the patched Cloud Hypervisor avoids most exits that QEMU needs. Build it with `tools/build.sh ch`
  ([patches](../patches/README.md)), install `passt`, set `vmm = "cloud-hypervisor"` in vm.toml and `CLOUDHV_FD` ([details](configuration.md#commands)).
- A desktop: install one in the guest and connect with Sunshine and Moonlight. The emulated monitor has no window on the
  host.
- Managed memory (`cudaMallocManaged`), `cudaMallocAsync`, virtual memory management: [requirements.md](requirements.md#managed-memory).
- Something does not work: [troubleshooting.md](troubleshooting.md).
