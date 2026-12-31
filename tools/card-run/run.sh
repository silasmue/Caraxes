#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# run.sh [--quick] [--root] [--no-vm] [OUTDIR]: the CUDA suite on this machine's card, natively and in a Leandro VirtIO guest, and the
# card's data from the lab kit. One archive at the end. Loads no module, changes no setting, uses no network. README.md has the steps.
#   --quick   only the checks that judge themselves and the short benchmarks (no PyTorch, no llama.cpp)
#   --root    the lab kit also reads what needs root (it asks sudo once, at the start)
#   --no-vm   no guest
set -uo pipefail; export LC_ALL=C; read -r up _ < /proc/uptime; H=$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd); quick=0 root=0 vm=1 out=
for a in "$@"; do case $a in --quick) quick=1;; --root) root=1;; --no-vm) vm=0;; -*) sed -n '3,8p' "$0"; exit 2;; *) out=$a;; esac; done
out=${out:-$PWD/card-run-out}; mkdir -p "$out" && out=$(cd "$out" && pwd) || exit 2
R=$out/result; [ -e "$R" ] && { echo "$R exists: name another folder"; exit 2; }; mkdir -p "$R"; T=$(mktemp -d "${TMPDIR:-/tmp}/card-run.XXXXXX"); pids=()
trap 'for p in "${pids[@]}"; do kill "$p" 2>/dev/null; done; wait 2>/dev/null; rm -rf "$T"' EXIT INT TERM
say() { echo "$(date +%T) $*" | tee -a "$R/run.log"; }; stop() { say "STOP: $*"; exit 1; }
smi() { nvidia-smi --query-gpu="$1" --format=csv,noheader,nounits -i 0; }

# 1. what is here
(cd "$H" && sha256sum --quiet -c SHA256SUMS) || stop "the pack is damaged, copy it again"
command -v nvidia-smi > /dev/null || stop "nvidia-smi is missing"
want=$(cat "$H/DRIVER"); drv=$(smi driver_version); name=$(smi name); [ -n "$drv" ] || stop "the driver does not answer"
ram=$(awk '/MemAvailable/{print int($2/1024)}' /proc/meminfo); total=$(smi memory.total); used=$(smi memory.used)
{ echo "card $name, $total MiB, $used MiB in use"; echo "driver $drv, the pack is for $want"; grep -m1 NVRM /proc/driver/nvidia/version; uname -sr; grep PRETTY /etc/os-release; ldd --version | head -1
  grep -m1 'model name' /proc/cpuinfo; echo "$(nproc) threads, $ram MiB of RAM free"; nvidia-smi --query-gpu=pcie.link.gen.max,pcie.link.width.current,power.limit,clocks.max.sm,display_active --format=csv; nvidia-smi --query-compute-apps=name,used_memory --format=csv | sed -E 's/ --.*,/,/'; } > "$R/machine.txt" 2>&1
say "$name, driver $drv, $used of $total MiB in use, $ram MiB of RAM free"
[ "$drv" = "$want" ] || { say "the guest has driver $want, the host $drv: no guest"; vm=0; }
[ -r /dev/kvm ] && [ -w /dev/kvm ] || { say "/dev/kvm is missing or not open to you (group kvm): no guest"; vm=0; }
[ $((total - used)) -ge 6144 ] || stop "less than 6 GiB of VRAM are free; end what uses the card"
[ $root = 1 ] && { sudo -v || root=0; }

# 2. natively
libc() { [ "$(printf '%s\n' "$1" "$(ldd --version | sed -n '1s/.* //p')" | sort -V | head -1)" = "$1" ]; } # is the C library at least this one?
libc 2.34 || stop "the C library is older than 2.34"
G=check,bench; libc 2.38 && G=$G,c; [ $quick = 1 ] || { [ -d "$H/torch" ] && G=$G,torch,suites,work; [ -d "$H/models" ] && libc 2.43 && G=$G,llama; }
export TORCH_DIR=$H/torch MODEL_DIR=$H/models
say "native: $G"; OUT_DIR=$T/native timeout 2400 bash "$H/suite/suite.sh" native "$G" > "$R/native.txt" 2>&1; say "native: rc $?, $(grep -a CUCHECK "$R/native.txt" | tail -1 | sed 's/^ *//')"
cp "$T"/native/check.txt "$R/native-check.txt" 2>/dev/null

# 3. the same in a guest
own() { "$H/lib/ld-linux-x86-64.so.2" --library-path "$H/lib" "$@"; } # with the pack's own C library, whatever this machine has
if [ $vm = 1 ]; then
  fb=$((total - used - 1536)); [ $fb -gt 12288 ] && fb=12288; mem=$((ram / 2)); [ $mem -gt 12288 ] && mem=12288; cpus=$(nproc); [ "$cpus" -gt 8 ] && cpus=8
  if [ $mem -lt 4096 ]; then say "less than 8 GiB of RAM are free: no guest"; else
  say "guest: $G, $cpus vCPUs, $mem MiB of RAM, $fb MiB of VRAM"; ex=(); ulimit -n "$(ulimit -Hn)"
  for t in suite torch models; do d=$H/$t; [ -d "$d" ] || { d=$T/none; mkdir -p "$d"; }
    own "$H/bin/virtiofsd" --readonly --sandbox=none --cache=always --socket-path="$T/$t.sock" --shared-dir="$d" > "$R/virtiofsd-$t.log" 2>&1 & pids+=($!); ex+=("tag=$t,socket=$T/$t.sock"); done
  LEA_MANAGED_COMPAT=1 LEA_MAX_PIN_MIB=4096 LEA_MAX_PIN_TOTAL_MIB=$mem LEA_VRAM_LIMIT_MIB=$fb own "$H/bin/vhost-user-nvrm" --nvrm "$T/nvrm.sock" > "$R/device.log" 2>&1 & pids+=($!)
  for _ in $(seq 100); do [ -S "$T/nvrm.sock" ] && [ -S "$T/models.sock" ] && break; sleep 0.1; done; [ -S "$T/nvrm.sock" ] || say "the device did not start, see device.log"
  own "$H/bin/cloud-hypervisor" --cpus boot=$cpus --memory size=${mem}M,shared=on --kernel "$H/guest/vmlinuz" --initramfs "$H/guest/suite.cpio.zst" \
    --cmdline "console=ttyS0 panic=-1 loglevel=4 iommu=soft t=v1 nofaults=1 g=$G" --fs "${ex[@]}" --generic-vhost-user "device_type=60,socket=$T/nvrm.sock,queue_sizes=[256,256]" \
    --serial file="$R/guest.txt" --console off > "$R/vmm.log" 2>&1 & v=$!; pids+=($v); t0=$SECONDS why="power-off"
  while kill -0 $v 2>/dev/null; do sleep 2
    f=$(smi memory.free); r=$(awk '/MemAvailable/{print int($2/1024)}' /proc/meminfo); echo "$(date +%T) vram_free=$f ram_free=$r" >> "$R/guard.log"
    [ "${f:-9999}" -lt 400 ] && { why="free VRAM $f MiB"; break; }; [ "$r" -lt 1024 ] && { why="free RAM $r MiB"; break; }; [ $((SECONDS - t0)) -gt 2700 ] && { why="time limit"; break; }; done
  kill $v 2>/dev/null; wait $v; say "guest: end by $why after $((SECONDS - t0)) s, $(tr -d '\r' < "$R/guest.txt" | grep -a CUCHECK | tail -1 | sed 's/^ *//')"; fi
fi

# 4. the card's data
if [ -d "$H/kit" ]; then say "lab kit"; o=(--no-sudo); [ $root = 1 ] && o=(--rom --priv)
  (cd "$H/kit" && ./lab-kit.sh run "$R/kit" "${o[@]}") > "$R/kit.log" 2>&1; rc=$?; say "lab kit: rc $rc"
  [ $rc = 0 ] || { mv "$R/kit" "$out/kit-private" && say "the kit's folder stays here, unscrubbed: $out/kit-private (not in the archive)"; }; fi
{ dmesg 2>/dev/null || sudo -n dmesg 2>/dev/null; } | grep -aE 'NVRM|nvidia' | awk -F'[][]' -v t="$up" '$2 + 0 >= t' | tail -60 > "$R/kernel.log"  # this run only

# 5. one archive, without names of this machine and its user
find "$R" -maxdepth 1 -type f -exec sed -i -E "s/GPU-[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}/GPU-X/g; s|$HOME|HOME|g; s/\b$(uname -n)\b/HOST/g; s/\b$(id -un)\b/USER/g" {} +
a=card-run-$(tr -cs 'A-Za-z0-9' - <<< "$name" | sed 's/-$//')-$(date +%Y%m%d-%H%M).tar.gz; tar -C "$out" -czf "$out/$a" result && (cd "$out" && sha256sum "$a" > "$a.sha256")
say "done in $((SECONDS / 60)) min: send $out/$a"
