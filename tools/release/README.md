<!-- SPDX-License-Identifier: MIT -->
# Releases

- A tag `v*` starts [release.yml](../../.github/workflows/release.yml): it builds the programs, the guest package and the
  CUDA check on Ubuntu 22.04 and attaches them to a **draft** release.
- By hand: `cargo build --locked --release`, `tools/build.sh ch`, `tools/release/cucheck.sh`, then
  `tools/release/package.sh VERSION`. Programs built this way contain paths of your machine.

## Source export

Run `tools/check-public.sh` on the tracked working tree. Set
`LEANDRO_PRIVATE_WORDS` to an external file of case-insensitive Python
regular expressions, one per line, for the publication review.

`tools/release/source.sh /tmp/leandro-src` extracts selected paths from HEAD
to a new directory and screens the extracted files. Discard the directory
if the command fails. There is no Git history in the export.

From that directory run `cargo test --locked --offline --workspace --lib --bins --tests`
with the pinned Rust toolchain, a C compiler and a populated Cargo cache.
The checked-in Rust bindings support normal builds. Regeneration needs
matching NVIDIA open kernel headers under `vendor/nvidia-rm-headers`.
Supply the open kernel sources, hypervisor source, firmware, ROM and
guest media separately for hardware or packaging work.
