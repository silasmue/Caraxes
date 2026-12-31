# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
# SPDX-FileCopyrightText: 2026 Universität Stuttgart, IKR
# NVIDIA's open-gpu-kernel-modules at exactly DRIVER_VERSION, headers only:
# the four include directories crates/nvrm-sys/build.rs reads. A sparse
# partial clone, like `build.sh vendor` -- but this is a fixed-output
# derivation, so the store path is reproducible per version.
#
# NOT a replacement for vendor/open-gpu-kernel-modules in a checkout: the
# guest-side NVKMS build ships the full source tree from there.
{ lib, fetchFromGitHub, driverVersion }:
fetchFromGitHub {
  name = "open-gpu-kernel-modules-headers-${driverVersion}";
  owner = "NVIDIA";
  repo = "open-gpu-kernel-modules";
  rev = driverVersion;
  # THIS LIST MUST MATCH `INCLUDE_DIRS` IN crates/nvrm-sys/build.rs, which is
  # what bindgen is actually handed. They drifted once and the flake was the
  # only thing that noticed: the NVKMS work (OPEN-QUESTIONS 48) added
  # kernel-open/nvidia-modeset to build.rs and to wrapper.h, and not here, so
  # `nix build` died on `'nvkms-ioctl.h' file not found` while every local
  # build was fine -- a checkout has the whole tree and only this derivation
  # is sparse. `tools/check.sh` compares the two lists now.
  sparseCheckout = [
    "kernel-open/common/inc"
    "src/common/sdk/nvidia/inc"
    "src/nvidia/arch/nvalloc/unix/include"
    "kernel-open/nvidia-uvm"
    "kernel-open/nvidia-modeset"
  ];
  # Fill from `nix build .#nvidia-headers` (the mismatch message names the right one) whenever DRIVER_VERSION moves.
  # `rev` is a tag and could move, so the commit is recorded: f6913565e860631c94879f463d0f3e0a7e7da9e2 for 620.85.02.
  #
  # A note for whoever changes this next: adding a sparseCheckout path does
  # NOT invalidate the store path on its own. A fixed-output derivation's
  # output path comes from the HASH, so nix will happily hand back the old,
  # smaller tree and the build fails somewhere confusing. Force the fetch by
  # putting a deliberately wrong hash in and reading the `got:` line.
  hash = "sha256-Vz8oyWb7y/RPWgx8zpuUdQ8c6beL4fk0DuGzb/anGFw=";
}
