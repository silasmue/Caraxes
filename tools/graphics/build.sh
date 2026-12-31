#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
set -euo pipefail
if [[ $# -ne 1 ]]; then
    echo 'usage: build.sh /absolute/output/{vk-unit-timing,vk-draw-timing,vk-stale-read,vk-frame-latency}' >&2
    exit 2
fi
out=$1
[[ $out = /* ]] || { echo 'output path must be absolute' >&2; exit 2; }
case $(basename -- "$out") in
    vk-draw-timing) program=vk-draw-timing target=vulkan1.3 shaders='draw.vert draw.frag' ;;
    vk-stale-read) program=vk-stale-read target=vulkan1.2 shaders='stream.comp' ;;
    vk-frame-latency) program=vk-frame-latency target=vulkan1.2 shaders='alu.comp' ;;
    *) program=vk-unit-timing target=vulkan1.2 shaders='alu.comp stream.comp' ;;
esac
src=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
mkdir -p -- "$(dirname -- "$out")"
tmp=$(mktemp -d "$(dirname -- "$out")/.vk-unit-build.XXXXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
spv=()
for shader in $shaders; do
    # The array's name: the file's for a compute shader, else the stage's.
    name=${shader#draw.}
    spv+=("$tmp/${name%.comp}.spv")
    glslangValidator -V --target-env "$target" -S "${shader##*.}" -o "${spv[-1]}" "$src/$shader"
done
python3 - "$tmp/shaders.inc" "${spv[@]}" <<'PY'
from pathlib import Path
import struct
import sys
out = []
for path in map(Path, sys.argv[2:]):
    name, data = path.stem, path.read_bytes()
    if len(data) % 4 or len(data) < 20:
        raise SystemExit(f'invalid SPIR-V word stream: {path}')
    words = struct.unpack('<' + 'I' * (len(data) // 4), data)
    out.append(f'static const uint32_t {name}_spv[] = {{')
    out.extend('    ' + ', '.join(f'0x{word:08x}u' for word in words[i:i + 8]) + ','
               for i in range(0, len(words), 8))
    out.append('};')
Path(sys.argv[1]).write_text('\n'.join(out) + '\n')
PY
cc -std=c11 -D_POSIX_C_SOURCE=200809L -O2 -Wall -Wextra -Werror \
    -U_FORTIFY_SOURCE -fno-stack-protector -I "$tmp" \
    -o "$out" "$src/$program.c" -lvulkan -lm
sha256sum "$out"
