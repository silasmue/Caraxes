<!-- SPDX-License-Identifier: MIT -->
# Development

Run commands from the repository root. For VM installation and launch, use the
[quickstart](docs/virtio/quickstart.md).

## Repository layout

| Path | Contents |
|---|---|
| `crates/vfio-user-nvgpu` | VFIO: the device (PCI and BAR0 model, GSP boot and message queue, RPC dispatcher, memory model, shadow page tables, mirror channels, display); `chips/` and `boards/` data |
| `crates/dp-sink` | VFIO: the DisplayPort sink (EDID, DPCD, AUX, link training) |
| `crates/vhost-user-nvrm`, `guest-module/virtio_nvrm`, `guest-module/nvrm_nodes` | VirtIO: the host backend and the guest modules |
| `crates/nvrm-abi`, `crates/nvrm-sys`, `crates/nvrm-client`, `crates/nvrm-trace`, `crates/nvrm-wire` | shared: translation tables and the naming model, generated driver bindings, the host RM client, the `LD_PRELOAD` tracer, the VirtIO wire schema |
| `guest-module/leandro_dma_range` | VFIO: the former guest DMA-range module (decision D13), no longer loaded |
| `host-module/leandro_uvm` | VFIO: an optional host module, [managed memory](llm/design/vfio/managed-memory.md) on demand; used with `LEA_UVM=1` |
| `patches/` | Cloud Hypervisor patches for both, the record of the ACPI `_DMA` route, the vendored vfio-user crate change |
| `vfio/abi/` | the GSP ABI snapshots of the supported guest drivers |
| `vfio/reference/` | captures of the RTX 2070 and the RTX 5060 Ti |
| `llm/runs/` | dated experiment reports |
| `vfio/tools/` | benchmark, census, profile, coverage, ABI and lab-kit tools |
| `tools/` | build, checks, the starter and gates, the Windows test pack |
| `matrix/` | VirtIO's recorded ioctl coverage |
| `docs/` | shared documents; `docs/virtio/` for VirtIO, `docs/vfio/` for VFIO ([index](docs/README.md)) |

## Requirements

- Linux x86-64, pinned Rust toolchain, C compiler, make, pkg-config, Python 3,
  Git and curl. ABI regeneration also needs Clang/libclang and vendor headers.
- Checks: clang-format 22.1.8, ShellCheck, `edid-decode`, ASan/UBSan.
  `nix develop` supplies most tools; check the formatter version separately.
- Hardware: NVIDIA GPU/driver, matching userspace, KVM and guest networking.
  [Host preparation](docs/virtio/vm-preparation.md) lists packages and setup commands.
- Core has no dependency on acceptance-tests. That optional private repository owns
  automated provisioning, workloads, benchmarks and hardware gates.

## Build

```sh
./tools/build.sh --dry-run
./tools/build.sh all
./tools/build.sh check-driver
```

- `all` runs `vendor`, `ch` and `cargo`. Run individual steps after a focused change.
- `vendor-abi <version>` fetches versioned headers for ABI generation.
- Builds need no loaded NVIDIA driver. `check-driver` and `--driver auto` inspect it.
- `--driver VERSION` overrides one invocation; it does not change `DRIVER_VERSION`
  or regenerate bindings. Follow the [ABI workflow](docs/virtio/abi-versions.md).
- Cloud Hypervisor needs the complete [patch series](patches/README.md).
- Build guest modules against the guest kernel's headers, not the host kernel.
  See [virtio_nvrm](guest-module/virtio_nvrm/README.md).

## Check

```sh
./tools/build.sh vendor
cargo fmt -p dp-sink -p nvrm-abi -p nvrm-client -p nvrm-sys -p nvrm-trace -p nvrm-wire -p vhost-user-nvrm -p xtask -- --check  # not vfio-user-nvgpu
./tools/ci/check-c-format.sh
./tools/check.sh
./tools/ci/check-c.sh all --sanitize
```

- `check.sh` covers debug/release Rust tests, Clippy, generated ABI consistency,
  C fixtures, documentation and repository checks. It needs no GPU.
- C formatting excludes generated and vendored files.
- Run focused tests while editing; run the full software check before review.
- After runtime changes, rebuild release binaries and validate the affected GPU
  workload. [Testing](llm/design/virtio/testing.md) explains coverage and result requirements.

## Nix

```sh
nix develop
nix build .#vhost-user-nvrm .#cloud-hypervisor
nix build .#guest-modules .#test-tools
nix flake check
```

- `nix develop .#prebuilt` selects store binaries through `LEA_BIN_DIR` and `LEA_CH`.
- Host/guest configuration: [host example](nix/example-host.nix),
  [guest example](nix/example-guest.nix), [host options](nix/module.nix),
  [guest options](nix/module-guest.nix).
- Optional evdev backend: `nix build .#vhost-device-input`; see [Input](docs/virtio/input.md).
- `.#guest-deb` builds the Ubuntu DKMS package; `.#host-deb` builds host packages.
- `.#guest-image` produces `kernel`, `initrd`, `rootfs.qcow2` and `image.env`;
  keep them together. `.#guest-image-uefi` builds the firmware-boot variant.
- Stage matching NVIDIA userspace separately. NixOS uses its configured loader
  environment; Ubuntu uses `ldconfig`.
- NixOS compute is supported by the image recipe. Its display path is unimplemented.
- New files must be visible to the flake's Git source filter before `nix build` includes them.

## Trace calls

```sh
cargo build --locked --release -p nvrm-trace
mkdir -p traces
LEA_TRACE_FILE=traces/run.tsv LD_PRELOAD="$PWD/target/release/libnvrm_trace.so" ./your-program
```

- Tracing adds overhead. Disable it for timing runs.
- Formats and interception limits: [nvrm-trace](crates/nvrm-trace/reference.md).

## Troubleshooting

| Symptom | Check |
|---|---|
| Driver mismatch | Loaded `/proc/driver/nvidia/version`, compiled ABI and guest libraries; a package update does not replace a loaded module |
| Old behavior after rebuild | Binary path and build timestamp; rebuild release artifacts |
| Guest unreachable | Serial/hypervisor logs, tap/bridge setup and firewall forwarding |
| Missing capability/library | [Userspace dependencies](docs/virtio/guest-userspace.md), including `dlopen` lookups |
| CUDA disappears after mediation change | Remove `mode` from `LEA_VGPU_MEDIATE`; default is `uuid,enc` |
| Allocation refused | Backend logs; guest pin limit, host arena/aggregate limits and VRAM policy |
| Black or frozen stream | [Display checks](docs/virtio/display.md); verify changing pixels, not only FPS |
| Teardown hangs | Preserve logs; stop clients before the VM and backend. Live unbind is unsupported |

See [security limits](docs/virtio/security.md) before changing ownership or teardown.
