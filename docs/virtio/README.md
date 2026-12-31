<!-- SPDX-License-Identifier: MIT -->
# Leandro VirtIO

Leandro VirtIO forwards the NVIDIA driver's calls. The guest sees a VirtIO device and
runs Leandro's module `virtio_nvrm.ko` in place of `nvidia.ko`; the per-VM host backend
`vhost-user-nvrm` serves it over vhost-user and replays each RM call on the host driver.
[architecture.md](../architecture.md) compares it with Leandro VFIO.

## Setup and use

| File | Contents |
|---|---|
| [quickstart.md](quickstart.md) | One Ubuntu guest in a few commands |
| [two-desktops.md](two-desktops.md) | Two Ubuntu desktops or two NixOS compute guests, by hand |
| [vm-preparation.md](vm-preparation.md) | Host installation, Cloud Hypervisor patches, networking and images |
| [ubuntu-desktop.md](ubuntu-desktop.md) | Guest modules, NVIDIA userspace, GNOME/X11 and Sunshine |
| [wayland.md](wayland.md) | GNOME/Wayland, KMS capture and verification |
| [input.md](input.md) | Moonlight input and optional upstream evdev forwarding |
| [guest-userspace.md](guest-userspace.md) | NVIDIA library installation and version requirements |
| [showcase.md](../../llm/design/virtio/showcase.md) | Demonstration checks and what they establish |

## Design and development

| File | Contents |
|---|---|
| [architecture.md](architecture.md) | Request path, ownership, mappings, events and source map |
| [security.md](security.md) | Trust boundary, validation, remaining risks and required tests |
| [display.md](display.md) | Virtual display, capture, module parameters and limits |
| [abi-versions.md](abi-versions.md) | Supported driver ABIs, generation and version changes |
| [testing.md](../../llm/design/virtio/testing.md) | Automated checks, hardware evidence and measurement rules |
| [open-questions.md](../../llm/design/virtio/open-questions.md) | Numbered investigations, findings and unresolved issues |
| [future.md](../../llm/design/virtio/future.md) | Planned correctness, compatibility and research work |
| [virtio-uapi.md](virtio-uapi.md) | Proposal for generalizing table-described driver forwarding |

Measurements: [performance](../performance.md), older runs in the [records](../../llm/INDEX.md).
