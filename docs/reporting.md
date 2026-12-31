<!-- SPDX-License-Identifier: MIT -->
# Reporting a problem

One command collects what a report needs. It reads only, needs no root and writes one archive:

```sh
tools/leandro-report.sh --redact --vm vms/linux/vm.toml.state --guest ssh://leandro@127.0.0.1:2222 -o report.tar.zst
```

- Run it right after the problem: the next start overwrites the logs.
- `--vm`: the state directory beside the VM's file, once per VM. `--guest`: a guest that still runs, Linux or Windows
  over SSH; leave it out otherwise.
- `--since "1 day ago"` widens the part of the host's kernel log (default 2 hours).
- All options: `tools/leandro-report.sh --help`.

It collects: OS, kernel, CPU, PCI data of the card, driver state, the kernel log's lines about NVIDIA, KVM and VFIO, the
logs of each VM, versions and checksums of the programs. `MANIFEST.txt` lists every step and what failed.

## Privacy

- `--redact` replaces host and user names, home directories, IP and MAC addresses, UUIDs, serial numbers and the names of
  other programs on the card. It writes no archive if one of them remains.
- It cannot know every private word. Unpack the archive and look before you post it.

## Send it

Open an issue on GitHub with the archive. Say in a few lines what you ran, what you expected, what happened, and which
guest and driver.

## A result from another card

See [Test your card](new-card.md).
