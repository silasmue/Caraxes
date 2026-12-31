#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# pack.sh OUTDIR: at home, the pack of run.sh for another machine, as one tar file. What goes in comes from these places:
#   SUITE   tools/cuda-suite with its programs and Python    TORCH   PyTorch and its libraries ("" leaves it out)    MODEL   a small GGUF ("": out)
#   DEVICE  vhost-user-nvrm    VMM   cloud-hypervisor    KERNEL, INITRD   the guest    OGKM   NVIDIA's open modules of the guest's driver
#   PROBES  a folder with probe/c for the lab kit
set -euo pipefail; H=$(cd "$(dirname "$0")" && pwd); repo=$(cd "$H/../.." && pwd); o=$(cd "${1:?OUTDIR}" && pwd)
: "${SUITE:?}" "${DEVICE:?}" "${VMM:?}" "${KERNEL:?}" "${INITRD:?}" "${OGKM:?}" "${PROBES:?}"
drv=$(sed -n 's/^NVIDIA_VERSION *= *//p' "$OGKM/version.mk"); n=card-run-$drv; S=$(mktemp -d "$(dirname "$SUITE")/pack.XXXXXX"); trap 'rm -rf "$S"' EXIT; P=$S/$n; mkdir -p "$P"/{bin,lib,guest,suite}
echo "$drv" > "$P/DRIVER"; cp "$H/run.sh" "$H/README.md" "$P/"
cp -L "$DEVICE" "$P/bin/vhost-user-nvrm"; cp -L "$VMM" "$P/bin/cloud-hypervisor"; cp -L "${VIRTIOFSD:-/usr/lib/virtiofsd}" "$P/bin/virtiofsd"
for f in "$P"/bin/*; do ldd "$f" | grep -oE '/[^ ]+\.so[^ ]*' || true; done | sort -u | while read -r l; do cp -L "$l" "$P/lib/$(basename "$l")"; done
cp -L "$KERNEL" "$P/guest/vmlinuz"; cp -L "$INITRD" "$P/guest/suite.cpio.zst"
for f in suite.sh bench-cu bench-cu-par memlat memlat-par libmeetllama.so check probe python cupy work src llama; do [ -e "$SUITE/$f" ] && cp -al "$SUITE/$f" "$P/suite/"; done # links, not copies
rm "$P/suite/suite.sh"; sed 's/\[ "$W" = guest \] && echo --faults/[ "$W" = guest ] \&\& ! grep -q nofaults=1 \/proc\/cmdline \&\& echo --faults/' "$SUITE/suite.sh" > "$P/suite/suite.sh"; grep -q nofaults=1 "$P/suite/suite.sh"
[ -z "${TORCH:-}" ] || cp -al "$TORCH" "$P/torch"
[ -z "${MODEL:-}" ] || { mkdir "$P/models"; cp -L "$MODEL" "$P/models/tiny.gguf"; }
"$repo/vfio/tools/lab-kit.sh" pack -o "$S/kit" --ogkm "$OGKM" --leandro "$repo" --acceptance-tests "$PROBES"; mkdir "$P/kit"; tar -C "$P/kit" --strip-components=1 -xzf "$S"/kit/*.tar.gz
(cd "$P" && find . -type f ! -name SHA256SUMS -printf '%P\0' | sort -z | xargs -0 sha256sum > SHA256SUMS)
tar -C "$S" -cf "$o/$n.tar" "$n"; (cd "$o" && sha256sum "$n.tar" > "$n.tar.sha256"); du -h "$o/$n.tar"
