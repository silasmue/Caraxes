<!-- SPDX-License-Identifier: MIT -->
# Configuration

One file describes a VM. Every key is optional; these are the defaults:

```toml
device = "vfio"          # or "virtio": Leandro VirtIO, Linux guests only
guest = "linux"          # or "windows"
vmm = "cloud-hypervisor" # or "qemu"
vram_mib = 4096          # taken from the host while the VM runs
display = "on"           # "off": no emulated monitor
vcpus = 8
memory_mib = 6144
disk = "disk.qcow2"      # relative to this file
network = "user"         # or "tap:NAME", "none"
ssh_port = 2222          # with "user": the ports on 127.0.0.1. Left out, the starter takes the
rdp_port = 3389          # first free one from here on and prints it
```

- `user` needs no rights and forwards SSH, for Windows also Remote Desktop. With Cloud Hypervisor it needs
  [passt](https://passt.top).
- With `device = "virtio"` `vram_mib` is the most the VM may use, not a part set aside, and `display` has no effect.
- `tap:NAME` needs a TAP device with a bridge or routing. If it is missing, the starter prints the command to create it.
- The directory `vm.toml.state` beside the file holds the TPM and firmware state. Keep it with the disk.

## Several VMs at once

Give each VM its own directory with a `vm.toml` and a disk, and start them. Sizes may be mixed; each VM takes the
highest free part of the card's memory. Tested: eight VMs with 512 MiB each on an 8 GiB RTX 2070 beside a desktop.
A VM that no longer fits is refused at its start, also when several start together, and takes nothing from the ones
that run. What limits the number:

- **Video memory:** `vram_mib` per VM, and 1 GiB stays free for the host.
- **Host memory:** `memory_mib` per VM is taken as a whole, plus about 100 MiB. It is only checked before the start:
  VMs that start together do not see each other's share, so add it up yourself.
- **BAR1**, the window through which the CPU reaches the card. Without Resizable BAR a card has 256 MiB, and 64 MiB
  stay free for the host. A VM with 512 MiB takes about 21 MiB, one with 1 GiB up to 40, from 2 GiB on up to 72.
  `nvidia-smi -q -d MEMORY` shows what is free.

CUDA itself needs part of a small VM's memory: with 512 MiB, programs with very large stacks or many contexts end with
"out of memory".

## Commands

```sh
vfio-user-nvgpu doctor --vm vm.toml       # checks driver, card, rights, memory, ROM; changes nothing
tools/leandro-vm run vm.toml --print      # shows the commands
tools/leandro-vm run vm.toml              # starts device and VM; Ctrl-C switches the guest off
```

| Option of `doctor` and `run` | |
|---|---|
| `--gpu 0000:01:00.0` | the card, if there are several. It must be the driver's first one |
| `--rom-dir DIR` | where `rom-import.sh` put the ROM, if not in `~/.local/share/leandro` |
| `--allow-untested-gpu` | accept a card other than the RTX 2070, at your own risk |

- Cloud Hypervisor needs its firmware: download `CLOUDHV.fd` from
  [its EDK2 releases](https://github.com/cloud-hypervisor/edk2/releases) and set `CLOUDHV_FD` to its path.
- The guest's console is a socket. The starter prints its path.

## Variables

Nobody needs one for normal use: the starter and the device choose everything from the file. An unknown `LVFIO_` name
stops the device with an error.

**Leandro VFIO**, set in the environment of `leandro-vm`:

| Variable | Default | |
|---|---|---|
| `LVFIO_COMPRESSION` | `slice` | `off`: the VM's video memory is not compressed, 3D gets slower |
| `LVFIO_DOORBELL_POLL` | `hybrid` | `spin`: launches start a little sooner and a whole host core is busy |
| `LVFIO_BAR1_POOL_MIB` | 8 to 32, by `vram_mib` | less room in BAR1 for more VMs, `0` for none |
| `LEA_UVM` | `1` if the module `leandro_uvm` is loaded | `0`: a Linux guest has no unified memory ([what fails](requirements.md#managed-memory)) |
| `LVFIO_SECCOMP` | `log` | `1`: system calls the device does not need are refused |
| `LVFIO_PROFILE`, `LVFIO_TRACE_ACCESSES`, `LVFIO_FLIGHT` | off | what a report about speed may need |

The other names are experiments and aids for development, each with one line in
[settings.rs](../crates/vfio-user-nvgpu/src/settings.rs).

**Leandro VirtIO**, set for `vhost-user-nvrm`:

| Variable | Default | |
|---|---|---|
| `LEA_VRAM_LIMIT_MIB` | none; the starter sets `vram_mib` | the most video memory the VM may use |
| `LEA_MANAGED_COMPAT` | off | `1`: managed memory as pinned guest RAM |
| `LEA_MAX_PIN_MIB`, `LEA_MAX_PIN_TOTAL_MIB` | see the [reference](../crates/vhost-user-nvrm/reference.md) | limits for pinned guest RAM, per allocation and in total |
| `LEA_VGPU_TYPE`, `LEA_VGPU_…` | off | shows the guest a profile with a fixed size ([reference](../crates/vhost-user-nvrm/reference.md#video-memory-a-limit-or-a-profile)) |
| `LEA_DEBUG` | off | logs every refused call |
