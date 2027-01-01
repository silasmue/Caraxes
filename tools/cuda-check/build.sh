#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# build.sh [ptx]: out/cucheck and, with zig in the path or in ZIG, out/cucheck.exe. "ptx" compiles the kernels first (nvcc).
set -euo pipefail; cd "$(dirname "$0")"; C=${CUDA:-/opt/cuda}; mkdir -p out ptx
if [ "${1:-}" = ptx ]; then for k in kernels/*.cu; do echo "$k"; done | xargs -P "${JOBS:-4}" -I{} sh -c 'p=ptx/$(basename {} .cu).ptx; "$0" -ptx -arch=sm_75 -o $p {} && sed -i "1i// SPDX-License-Identifier: MIT" "$p" && sed -i "s/^\.version .*/.version 8.1/" $p' "$C/bin/nvcc"; fi # 8.1: older drivers load it too
text() { sed 's/\\/\\\\/g; s/"/\\"/g; s/^/"/; s/$/\\n"/' "$1"; }
{ echo '#include "cu.h"'; for n in api cond bench; do echo "const char ${n}_ptx[] ="; text ptx/$n.ptx; echo ';'; done
  for e in expect/*.c; do [ -e "$e" ] || continue; n=$(basename "$e" .c); echo "void expect_$n(unsigned *, const unsigned *, unsigned); static const char ptx_${n}[] ="; text "ptx/$n.ptx"; echo ';'; done
  echo 'const struct pure pures[] = {'
  for e in expect/*.c; do [ -e "$e" ] || continue; n=$(basename "$e" .c); l=$(grep -m1 '^// launch:' "kernels/$n.cu"); v() { sed -n "s/.*\b$1=\([0-9]*\).*/\1/p" <<< "$l"; }
    s=$(v stack) h=$(v heap); echo "{\"${n//_/-}\", ptx_$n, $(v block), $(v n), ${s:-0}, ${h:-0}, expect_$n},"; done
  echo '{0}};'; } > out/gen.c
W=(-std=gnu11 -O2 -Wall -Wextra -Wno-overlength-strings -I"$PWD" -I"$C/include")
R=(-mfma -ffp-contract=off -frounding-math -fno-math-errno) # the twins round like the card: once per operation, in the mode that is set
build() { local d=out/$1 link=$2 f; shift 2; rm -rf "$d"; mkdir -p "$d"
  for f in cucheck.c api.c bench.c out/gen.c; do "$@" "${W[@]}" -c "$f" -o "$d/$(basename "$f" .c).o"; done
  for f in expect/*.c; do [ ! -e "$f" ] || "$@" "${W[@]}" "${R[@]}" -c "$f" -o "$d/$(basename "$f" .c).o"; done
  "$@" "$d"/*.o -o $link; echo "${link%% *}"; }
build linux "out/cucheck -ldl -lm" cc & l=$!
Z=${ZIG:-$(command -v zig || true)}; [ -z "$Z" ] || build windows out/cucheck.exe "$Z" cc -target x86_64-windows-gnu
wait $l
