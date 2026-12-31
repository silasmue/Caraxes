#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# Export committed source only. The destination must be new.
set -euo pipefail
out=$(realpath -m "${1:?usage: tools/release/source.sh NEW_DIRECTORY}")
cd "$(dirname "$0")/../.."
mkdir -- "$out"
git archive HEAD -- .cargo .github .clang-format .editorconfig .gitignore .shellcheckrc \
    Cargo.toml Cargo.lock CH_VERSION DRIVER_VERSION rust-toolchain.toml flake.nix flake.lock \
    LICENSE LICENSES LICENSES.md README.md DEVELOPMENT.md crates docs guest-module host-module \
    llm matrix nix packaging patches tests tools vendor/vfio-user-rs vfio/abi vfio/tools vfio/reference \
    | tar -xf - -C "$out"
tools/check-public.sh --export "$out"
