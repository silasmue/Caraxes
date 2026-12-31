#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# package.sh VERSION [OUTDIR]: leandro-VERSION-x86_64.tar.gz from HEAD and the release binaries, and its SHA256SUMS.
# Build first: cargo build --locked --release && tools/build.sh ch && ZIG=... tools/cuda-check/build.sh
set -euo pipefail
version=${1:?usage: tools/release/package.sh VERSION [OUTDIR]}
cd "$(dirname "$0")/../.."
out=$(realpath -m "${2:-target/package}")
target=${CARGO_TARGET_DIR:-target}/release
ch=${CLOUD_HYPERVISOR:-vendor/cloud-hypervisor/target/release/cloud-hypervisor}
name=leandro-$version-x86_64
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
mkdir -p "$out" "$tmp/$name/bin"
git archive HEAD -- README.md LICENSE LICENSES LICENSES.md docs patches host-module \
    tools/leandro-vm tools/make-linux-guest tools/make-windows-guest tools/rom-import.sh tools/lib/guest.py \
    tools/windows/guest tools/cuda-check/README.md tools/cuda-check/table.py tools/card-test tools/leandro-report.sh \
    vfio/tools/synth-vbios.py | tar -xf - -C "$tmp/$name"
install -m755 "$target/vfio-user-nvgpu" "$target/vhost-user-nvrm" "$tmp/$name/bin/"
install -m755 "$ch" "$tmp/$name/bin/cloud-hypervisor"
for f in tools/cuda-check/out/cucheck{,.exe}; do [ ! -f "$f" ] || install -m755 "$f" "$tmp/$name/bin/"; done
strip "$tmp/$name"/bin/{vfio-user-nvgpu,vhost-user-nvrm,cloud-hypervisor}
git rev-parse HEAD > "$tmp/$name/COMMIT"
python3 tools/release/third_party.py "$tmp/$name/THIRD-PARTY.txt" Cargo.toml "${CH_SOURCE:-vendor/cloud-hypervisor}/Cargo.toml"
(cd "$tmp/$name" && find . -type f ! -name SHA256SUMS -printf '%P\n' | sort | xargs -d '\n' sha256sum > SHA256SUMS)
tar -C "$tmp" --sort=name --owner=0 --group=0 --numeric-owner -czf "$out/$name.tar.gz" "$name"
(cd "$out" && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256" && ls -l "$name.tar.gz")
