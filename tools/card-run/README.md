<!-- SPDX-License-Identifier: MIT -->
# The CUDA suite on another card

One script for a Linux machine with an NVIDIA card. It runs the CUDA check and the benchmarks natively, then the same in a guest on
Leandro VirtIO, then the [lab kit](../../llm/design/vfio/gsp-plan/lab-kit.md), and leaves one archive.
It loads no module, changes no setting, uses no network and leaves out the checks that raise GPU errors on purpose.

The RTX 2070 trial with 620.85.02 passed 56 checks natively and 56 in the guest
(commit `5f578f98`). The [full CUDA check](../cuda-check/README.md#results) includes deliberate faults.

## On the machine

Needed: the NVIDIA driver named in `DRIVER` (the guest has the same one), `/dev/kvm`, 6 GiB of free VRAM, 8 GiB of free RAM, glibc 2.34.
Nothing else should use the card.

```sh
tar -xf card-run-*.tar && cd card-run-*/
./run.sh --quick ~/card-quick     # the short form first
./run.sh --root ~/card-full       # everything; asks for sudo once, for the lab kit
```

Use a fresh output directory for each run. Add `--no-vm` to skip the guest.
The script writes `card-run-<card>-<date>.tar.gz` and its SHA-256 checksum. Host name, user name, home folder and GPU ids are replaced in it.

## At home

`pack.sh OUTDIR` builds the pack; its head lists the places it takes the parts from.
