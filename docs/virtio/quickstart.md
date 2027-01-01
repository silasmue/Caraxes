<!-- SPDX-License-Identifier: MIT -->
# Quickstart: Leandro VirtIO

From a release or checkout to `nvidia-smi` in an Ubuntu VM, with stock QEMU. Check the [requirements](../requirements.md) first:
driver 620.85.02 on the host, a guest you trust.

## 1. Install

You need QEMU 11.2 with OVMF and Python 3.11 or newer.

**Release:** unpack the [release archive](https://github.com/silasmue/Caraxes/releases), put the separate
`leandro-guest-dkms_*.deb` from the same release in the unpacked directory and change to that directory.

**From source** with Rust and Nix:

```sh
git clone https://github.com/silasmue/Caraxes leandro && cd leandro
cargo build --release -p vhost-user-nvrm
nix build .#guest-deb -o target/guest-deb
```

## 2. Make a guest

With the release:

```sh
tools/make-linux-guest vms/virtio --virtio ./leandro-guest-dkms_*.deb
```

From source:

```sh
tools/make-linux-guest vms/virtio --virtio target/guest-deb/leandro-guest-dkms_*.deb
```

Ubuntu 24.04 with our kernel modules and NVIDIA's user space, 5 to 15 minutes, about 10 GB.

## 3. Start it

```sh
tools/leandro-vm run vms/virtio/vm.toml
ssh -p 2222 leandro@127.0.0.1 nvidia-smi        # in a second terminal
```

The guest shows the host's card. `nvidia-smi` does not prove that CUDA works; [cuda-check](../../tools/cuda-check/README.md)
does.

## Faster: Cloud Hypervisor

It allocates video memory in less than half the time ([numbers](../qemu.md#results)) and is the better tested way.

- The release includes it. From source, `tools/build.sh ch` builds it with our patches. The stock one cannot run CUDA with this device.
- Install `passt` for the guest's network. Take `CLOUDHV.fd` from
  [Cloud Hypervisor's EDK2 releases](https://github.com/cloud-hypervisor/edk2/releases).
- Set `vmm = "cloud-hypervisor"` in `vm.toml` and start with `CLOUDHV_FD=$PWD/CLOUDHV.fd`.

## After a driver update on the host

The guest needs the same version. Build backend and package for it ([versions](abi-versions.md)) and make a new guest.

## More

- [Two Ubuntu desktops](two-desktops.md) with Moonlight, step by step
- [All pages](README.md), [troubleshooting](../troubleshooting.md), [known issues](../known-issues.md)
