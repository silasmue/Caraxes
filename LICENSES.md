<!-- SPDX-License-Identifier: MIT -->
# Licensing

| Source | License |
| --- | --- |
| `guest-module/`, including the generated kernel wire header | GPL-2.0-only; [text](guest-module/LICENSE) |
| `host-module/leandro_uvm/` | [GPL-2.0-only](host-module/LICENSE) OR [MIT](LICENSE) |
| Rust workspace, core tools and documentation | MIT; [text](LICENSE) |
| Cloud Hypervisor patches | Upstream Apache-2.0/BSD-3-Clause terms |

- Per-file SPDX headers are authoritative. Copyright holders are Silas Müller and Universität Stuttgart, IKR where stated.
- The host backend and guest kernel modules are separate programs connected by the wire protocol.
- License texts: [LICENSES](LICENSES).

## Third-party sources

- `vendor/vfio-user-rs/` declares Apache-2.0. Keep its [Apache](vendor/vfio-user-rs/LICENSE-APACHE)
  and [BSD](vendor/vfio-user-rs/LICENSE-BSD-3-Clause) notices with the patched source.
  [Local changes](vendor/vfio-user-rs/README.leandro.md) include the vfio-user patches.
- `vendor/nvidia-rm-headers/<version>/` contains NVIDIA open kernel headers.
  Each version’s COPYING specifies MIT by default with per-file exceptions.
  Retain the corresponding COPYING and notices when using these inputs.
  The source export omits these header trees.
- `patches/nvidia/` targets NVIDIA open kernel modules. Preserve the affected
  files’ license notices and distribute corresponding source when required.
- The kernel timing probe in `tools/cuda-suite/ktimes/ktimes.c` is GPL-2.0-only.
  The CUDA kernels and their generated PTX are MIT.
- The following optional checkouts are supplied separately.

- Packaged `vhost-device-input` is unmodified rust-vmm source, licensed Apache-2.0
  or BSD-3-Clause. Host packages include its license notices.

- `vendor/open-gpu-kernel-modules`: NVIDIA source used for ABI definitions, checks and guest NVKMS builds. Preserve its `COPYING` and per-file notices.
- `vendor/cloud-hypervisor`: upstream Apache-2.0/BSD-3-Clause hypervisor with the patches in `patches/`.
- Generated driver layouts and provenance are recorded in `crates/nvrm-sys` and its generation inputs.
- Layout/object-model work also references gVisor `pkg/abi/nvgpu` (Apache-2.0).
- The optional `vendor/virtio-spec` checkout is reference material. It is not included in this repository's distribution.
- A release archive holds our programs, the patched Cloud Hypervisor and `THIRD-PARTY.txt` with the licences of all crates in
  them. No guest image, no NVIDIA driver or firmware, no ROM and nothing of Windows: the tools fetch those from their makers
  on your machine, or you bring them.
- The guest package of Leandro VirtIO holds our modules (GPL-2.0-only) and NVIDIA's open display modules (MIT/GPL-2.0), both as
  source that the guest compiles.
- NVIDIA userspace libraries and tools are not bundled; deployment uses the version matching the host driver.

## License history

- On 2026-08-17, the author relicensed the Rust workspace, host scripts and probes from AGPL-3.0-or-later to MIT.
- Guest kernel sources remained GPL-2.0-only; third-party sources and patches retained their respective terms.
