#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# Build cuda-check for Linux and Windows without a CUDA installation: only cuda.h and zig are fetched, pinned by hash.
set -euo pipefail
cd "$(dirname "$0")/../.."
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
fetch() { curl -fsSL --retry 3 -o "$tmp/$1.tar.xz" "$2"; echo "$3  $tmp/$1.tar.xz" | sha256sum --check --quiet
    mkdir "$tmp/$1"; tar -C "$tmp/$1" --strip-components=1 -xf "$tmp/$1.tar.xz"; }
fetch cuda https://developer.download.nvidia.com/compute/cuda/redist/cuda_cudart/linux-x86_64/cuda_cudart-linux-x86_64-13.5.76-archive.tar.xz \
    f1d6e5fa74d91c7c18ebeeb13d0067530ad288b6b173b643167a97b8870a3826
fetch zig https://ziglang.org/download/0.16.0/zig-x86_64-linux-0.16.0.tar.xz \
    70e49664a74374b48b51e6f3fdfbf437f6395d42509050588bd49abe52ba3d00
CUDA=$tmp/cuda ZIG=$tmp/zig/zig tools/cuda-check/build.sh
