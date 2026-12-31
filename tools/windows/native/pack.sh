#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# pack.sh <folder on a USB stick>: the package for a native Windows run (README.md), about 4.4 GB.
# CUDAWIN: the folder with cucheck.exe, py, work, llama and model that cuda-suite.ps1 runs.
set -euo pipefail
to=${1:?usage: pack.sh <folder on a USB stick>}; from=${CUDAWIN:-/var/lib/leandro/cudawin}; here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
[ -d "$to" ] || { echo "$to is not a folder"; exit 1; }
for f in cucheck.exe etwprof.exe guestlat.exe py work llama model; do [ -e "$from/$f" ] || { echo "$from/$f is missing"; exit 1; }; done
need=$(du -sk "$from" | cut -f1) free=$(df -Pk "$to" | awk 'NR==2 {print $4}')
[ "$free" -gt "$need" ] || { echo "$to has $((free >> 20)) GB free, $((need >> 20)) GB are needed"; exit 1; }
p=$to/leandro-native; mkdir -p "$p"; echo "copying to $p ..."
cp -r --no-preserve=mode,ownership "$from" "$p/cudawin.part"; rm -rf "$p/cudawin"; mv "$p/cudawin.part" "$p/cudawin"
cp --no-preserve=mode,ownership "$here/../cuda-suite.ps1" "$p/cudawin/run.ps1"
cp --no-preserve=mode,ownership "$here/start.ps1" "$here/../native-pair.ps1" "$p/"
sed 's/$/\r/' "$here/start.cmd" > "$p/start.cmd"; sed 's/$/\r/' "$here/README.md" > "$p/README.txt"
sync; diff -rq -x run.ps1 "$from" "$p/cudawin"
echo "done. Unmount the stick, start Windows and double-click leandro-native\\start.cmd"
