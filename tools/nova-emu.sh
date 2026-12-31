#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# Boot a nova CHECK initramfs on one emulated GPU. Keep the logs in a fresh directory.
set -euo pipefail
if (( $# < 4 || $# > 5 )); then
    echo "usage: $0 BOARD KERNEL INITRAMFS CAPTURE_DIR [FIRMWARE_OVERLAY]" >&2
    exit 2
fi
board=$1 kernel=$2 initrd=$3 capture=$4
export LEA_ROOT=${LEA_ROOT:-$(cd "$(dirname "$0")/.." && pwd)}
work=$(mktemp -d "${TMPDIR:-/tmp}/nova-emu.XXXXXXXX")
echo "Logs in $work"
if (( $# == 5 )); then
    cat "$initrd" "$5" > "$work/initrd"
    initrd=$work/initrd
fi
args=()
if [[ -n ${VBIOS:-} ]]; then args+=(--vbios "$VBIOS"); fi
"${DEVICE:-vfio-user-nvgpu}" --board-data "$board" --boot-model --fb-mib 4096 \
    --socket "$work/gpu.sock" --config "$capture/config-space.txt" --rom "$capture/rom.bin" \
    "${args[@]}" > "$work/device.log" 2>&1 &
gpu=$!
cleanup() {
    kill "$gpu" 2>/dev/null || true
    wait "$gpu" 2>/dev/null || true
    rm -f "$work/initrd"
}
trap cleanup EXIT
for ((i=0; i<100; i++)); do
    [[ -S $work/gpu.sock ]] && break
    kill -0 "$gpu" 2>/dev/null || { cat "$work/device.log" >&2; exit 1; }
    sleep 0.1
done
timeout 100 "${CH:-cloud-hypervisor}" --cpus boot=2 --memory size=2560M,shared=on \
    --kernel "$kernel" --initramfs "$initrd" --cmdline 'console=ttyS0 panic=-1 loglevel=5 iommu=soft' \
    --user-device "socket=$work/gpu.sock,id=gpu0" --serial "file=$work/serial.log" --console off \
    > "$work/vmm.log" 2>&1 || { cat "$work/vmm.log" >&2; echo "FAIL $board"; exit 1; }
tr -d '\r' < "$work/serial.log" | tee "$work/guest.log"
check() { grep -Fq "$1" "$work/guest.log" || { echo "FAIL $board missing $1"; exit 1; }; }
check 'CHECK bound:'
check 'GPU name:'
check 'CHECK insmod nova-drm rc=0'
check 'Initialized nova-drm'
for i in 1 2 3; do
    check "CHECK cycle $i unbind rc=0"
    check "CHECK cycle $i bind rc=0"
done
check 'CHECK end'
if grep -Eiq 'BUG:|WARNING:|WARN:|Oops|Call Trace|Kernel panic|error|failed|unprocessed data' "$work/guest.log"; then
    echo "FAIL $board"
    exit 1
fi
echo "PASS $board"
