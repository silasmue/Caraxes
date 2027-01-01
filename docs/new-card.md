<!-- SPDX-License-Identifier: MIT -->
# Test your card

Only one card has been [tested](tested.md) so far. If you have another one, this takes about 5 minutes once a guest runs,
and the result helps whether it passes or fails.

**1. Make a guest and start it**, with the [quickstart of Leandro VirtIO](virtio/quickstart.md). That version hands the card
through as it is and should work with every card of the driver. If a guest of either version runs already, go to step 2.

**2. Run the test** in a second terminal on the host. Close what else uses the card.
From a checkout, run `tools/release/cucheck.sh` first to build `cucheck`. The release includes it.

```sh
tools/card-test --guest leandro@127.0.0.1:2222 my-card
```

It runs [cucheck](../tools/cuda-check/README.md), 56 tests that judge themselves and a benchmark, first without a VM and then
in the guest. It changes no setting and sends nothing. Without a guest, leave out `--guest`: that shows what the card can
do natively.

**3. Open an issue** with the template *Result from a card*. Paste `my-card/issue.md` and attach `my-card.tar.gz`. If
something failed, add the archive of [leandro-report.sh](reporting.md) and every `NVRM: Xid` line of `sudo dmesg`.

## Leandro VFIO on another card

This experiment needs a ROM from an RTX 2070 (`10de:1f02`). `tools/rom-import.sh` rejects every other device ID,
even in a saved dump. Without that ROM, use [Leandro VirtIO](virtio/quickstart.md).

The guest always sees an RTX 2070, and its driver writes commands for Turing. Other Turing cards are likely
to take them. From Ampere on, the card's classes are newer and the translation is not built yet.

```sh
vfio-user-nvgpu doctor --allow-untested-gpu                   # driver, card, rights and memory; starts nothing
tools/leandro-vm run vms/linux/vm.toml --allow-untested-gpu   # then steps 2 and 3
```

- Save your work first: a wrong command can hang the card and with it the host's desktop.
- Stop when `NVRM: Xid` appears in the kernel log, and send it.
- For a new chip we also need its [capture](wiki/contributing-a-capture.md): read-only, one archive.

## Windows guest

Run `cucheck.exe` and `cucheck.exe --bench` in the guest and attach both outputs. A run on Windows without a VM is worth as
much: Windows itself is slow in some calls ([performance](performance.md)).

## Read the result

- Compare the VM with the same card without a VM, not with our card.
- 95 % and more is as good as native. A value that differs by more than a tenth between two runs says nothing.
- The percentages are speeds: 50 % means that the VM takes twice as long.
- `program`, `context-create` and `context-destroy` are at about 50 % with Leandro VFIO on the RTX 2070 too. They happen once
  per program.
- `CUDA_ERROR_OUT_OF_MEMORY` in a VM with less than 1 GiB is no fault.
- Slow in the VM only, and where to look ([what each path brings](performance.md#what-each-fast-path-brings)):

| Line of the benchmark | Path |
|---|---|
| `launch`, `launch-and-wait` | the doorbell |
| `alloc`, `free` | page tables and TLB invalidates |
| `program`, `context-create` | the driver's calls to the card's firmware |
| `to-card`, `to-host` | how the guest's RAM is mapped |
| `managed-…` | page faults, the host module `leandro_uvm` |
| kernels (`triad`, `multiply-add`) | the card itself: clocks, heat, other programs |
