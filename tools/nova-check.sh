#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
# Boot nova-core and nova-drm in a VM on the emulated TU106: probe, three unbind and bind
# cycles. No NVIDIA card, no privileges beyond /dev/kvm. With --nested the whole test runs
# inside another VM (QEMU), as on a CI machine that is itself a VM. With --slice the VM is also
# a host: nova-slice hands a part of the emulated card to a second device, whose VM runs nova
# again (llm/design/vfio/nova-host.md).
# Usage: tools/nova-check.sh [--nested | --slice] KERNEL_BUILD
#   KERNEL_BUILD   a kernel build tree with NOVA_CORE=m, DRM_NOVA=m and the serial console,
#                  virtio-free: the guest is an initramfs. For --slice also NOVA_SLICE=m,
#                  KVM=m and KVM_AMD=m or KVM_INTEL=m
# Environment:
#   DEVICE   vfio-user-nvgpu (default: target/release)
#   VMM      cloud-hypervisor with the vfio-user patches (patches/)
#   FIRMWARE the directory of nova's TLV files for tu102 (default: made from linux-firmware's
#            570.144 files by tools/nova-tlv.py)
#   OUTER    the outer VM's kernel release for --nested (default: the running one; its KVM
#            modules are packed)
#   LIMIT    seconds for the nova VM (60; with --slice 120, and 600 for the outer one); OUT the log directory (target/nova-check)
# Exit 0 when every step passed, 1 when not, 77 when something needed is missing.
# The ROM is made here (synth-vbios.py --blank): no part of it comes from a card. The GSP
# firmware is loaded by the driver and never run.
set -uo pipefail

# ---- the inner parts, run by this script as /init of a VM
export PATH=/bin:$PATH
if [[ $$ = 1 ]]; then
    export HOME=/tmp LD_LIBRARY_PATH=/lib
    mount -t proc proc /proc; mount -t sysfs sys /sys; mount -t devtmpfs dev /dev
    mount -t tmpfs tmpfs /tmp; mkdir -p /dev/shm; mount -t tmpfs tmpfs /dev/shm
fi
off() { sync; echo o > /proc/sysrq-trigger; sleep 10; }

kvm() { local m; for m in irqbypass ccp kvm kvm-amd kvm-intel; do [[ -e /m/$m.ko ]] && insmod "/m/$m.ko" 2> /dev/null; done; }
as_user() { export SUDO_UID=1000 SUDO_GID=1000; mkdir -m 777 /tmp/w; }

nova_guest() {
    local dev='' d i n=0 want=4
    say() { echo "NOVA $*"; }
    for d in /sys/bus/pci/devices/*; do [[ $(< "$d/vendor") = 0x10de ]] && dev=${d##*/}; done
    say "kernel $(uname -r), device ${dev:-missing}"
    insmod /m/nova-core.ko; insmod /m/nova-drm.ko
    up() { [[ -e /sys/bus/pci/drivers/nova-core/$dev ]] && compgen -G '/dev/dri/renderD*' > /dev/null; }
    wait_up() { for ((i = 0; i < 100; i++)); do up && return; sleep 0.1; done; false; }
    if wait_up; then say "probe ok"; n=1; else say "probe FAILED"; fi
    for c in 1 2 3; do
        echo "$dev" > /sys/bus/pci/drivers/nova-core/unbind && ! up &&
            echo "$dev" > /sys/bus/pci/drivers/nova-core/bind && wait_up && { say "cycle $c ok"; n=$((n + 1)); } || say "cycle $c FAILED"
    done
    if [[ -e /m/nova-slice.ko ]]; then
        want=6; insmod /m/nova-slice.ko
        nova_slice "$dev" | sed 's/^/NOVA slice: /'
        [[ ${PIPESTATUS[0]} = 0 ]] && n=$((n + 1))
        kvm; as_user; chmod 666 /dev/nova-slice
        nova_vm /p /tmp/w --fb-slice /dev/nova-slice | sed 's/^/NOVA inner: /'
        [[ ${PIPESTATUS[0]} = 0 ]] && n=$((n + 1))
        say "inner device: $(grep -ao 'VRAM slice: .*' /tmp/w/device.log | tail -n 1)"
    fi
    dmesg | grep -iE 'nova|BUG:|WARNING:|Oops|Call Trace' | sed 's/^/LOG /'
    dmesg | grep -qE 'BUG:|WARNING:|Oops' && say "kernel complaint" || { [[ $n = "$want" ]] && say PASS; }
    say "end"
}

# The device and the nova VM, from the directory $1 with the logs in $2; more arguments go to
# the device. FB, MEM: MiB of VRAM and of RAM.
nova_vm() {
    local p=$1 w=$2 dev vmm i t0; shift 2
    rm -f "$w/gpu.sock"
    LEA_ROOT=$p "$p/device" --socket "$w/gpu.sock" --config "$p/config-space.txt" --rom "$p/rom.bin" --vbios "$p/rom.bin" \
        --boot-model --fb-mib "${FB:-1024}" "$@" > "$w/device.log" 2>&1 & dev=$!
    for ((i = 0; i < 100; i++)); do [[ -S $w/gpu.sock ]] && break; kill -0 $dev 2> /dev/null || break; sleep 0.1; done
    t0=$SECONDS; : > "$w/serial.log"
    "$p/vmm" --cpus "boot=2$([[ -n ${NEST:-} ]] && echo ,nested=on)" --memory "size=${MEM:-1024}M,shared=on" --kernel "$p/bzImage" --initramfs "$p/guest.cpio" \
        --cmdline "console=ttyS0 panic=-1 loglevel=4 iommu=soft lea=guest lea_limit=${INNER:-60}" --user-device "socket=$w/gpu.sock,id=gpu0" \
        --serial file="$w/serial.log" --console off > "$w/vmm.log" 2>&1 & vmm=$!
    while kill -0 $vmm 2> /dev/null && ((SECONDS - t0 < ${LIMIT:-60})) && ! grep -aq '^NOVA end' "$w/serial.log"; do sleep 0.2; done
    kill $vmm 2> /dev/null; wait $vmm
    # The device ends by itself once its client is gone, and then writes its summary.
    for ((i = 0; i < 50; i++)); do kill -0 $dev 2> /dev/null || break; sleep 0.1; done
    kill $dev 2> /dev/null; wait $dev
    grep -aE '^(NOVA|LOG) ' "$w/serial.log" | tr -d '\r'
    echo "nova VM: $((SECONDS - t0)) s"
    grep -aq '^NOVA PASS' "$w/serial.log" && return
    echo "last lines of the guest, the VMM and the device:"; tail -n 5 "$w/serial.log" "$w/vmm.log" "$w/device.log" | cut -c1-300
    false
}

if [[ $$ = 1 ]]; then
    LIMIT=$(sed -n 's/.*lea_limit=\([0-9]*\).*/\1/p' /proc/cmdline)
    if grep -q 'lea=guest' /proc/cmdline; then nova_guest; off; fi
    kvm
    echo "outer VM: kernel $(uname -r), /dev/kvm $([[ -e /dev/kvm ]] && echo yes || echo no), NVIDIA cards $(cat /sys/bus/pci/devices/*/vendor | grep -c 0x10de)"
    as_user
    nova_vm /p /tmp/w && echo "NESTED PASS"; echo "NESTED end"; off
fi

# ---- the host's part
LEA_ROOT=$(cd "$(dirname "$(readlink -f "$0")")/.." && pwd -P)
mode=direct; case ${1:-} in --nested | --slice) mode=${1#--}; shift ;; esac
[[ $# = 1 && $1 != -* ]] || { sed -n '4,27p' "$0"; exit 2; }
K=$1 O=${OUT:-$LEA_ROOT/target/nova-check}
skip() { echo "SKIP: $*"; exit 77; }
DEVICE=${DEVICE:-$LEA_ROOT/target/release/vfio-user-nvgpu} VMM=${VMM:-$(command -v cloud-hypervisor)}
[[ -x $DEVICE ]] || skip "no device binary $DEVICE"
[[ -x $VMM ]] || skip "no cloud-hypervisor (VMM)"
[[ -w /dev/kvm ]] || skip "no access to /dev/kvm"
# The modules' place in the build tree has changed between kernel versions.
ko() { local f; for f in "$K"/drivers/gpu/{,nova-core/,drm/nova/,nova-slice/}"$1.ko"; do [[ -f $f ]] && { echo "$f"; return; }; done; false; }
[[ -f $K/arch/x86/boot/bzImage ]] || skip "no $K/arch/x86/boot/bzImage"
for m in nova-core nova-drm; do ko $m > /dev/null || skip "no $m.ko in $K"; done
P=$O/p; rm -rf "${O:?}/p" "$O/guest" "$O/outer"; mkdir -p "$P"
if [[ -z ${FIRMWARE:-} ]]; then
    FIRMWARE=$O/firmware
    [[ -f $FIRMWARE/gsp.tlv ]] || "$LEA_ROOT/tools/nova-tlv.py" /usr/lib/firmware/nvidia/tu102/gsp "$FIRMWARE" > "$O/firmware.log" 2>&1 || skip "no firmware for nova, see $O/firmware.log"
fi

# A tree with this script as /init, the programs it uses and their libraries.
tree() {
    local r=$1 b f l; shift
    mkdir -p "$r"/{bin,lib,dev,proc,sys,tmp,m}; ln -sfn lib "$r/lib64"; mkdir -p "$r/usr"; ln -sfn ../lib "$r/usr/lib"; ln -sfn ../lib "$r/usr/lib64"; ln -sfn ../bin "$r/usr/bin"
    cp "$(readlink -f "$0")" "$r/init"
    for b in bash env mount mkdir chmod sleep sync cat grep sed cut tail tr uname dmesg rm insmod; do f=$(command -v "$b") && cp -L "$f" "$r/bin/$b"; done
    for f in "$r"/bin/* "$@"; do
        ldd "$f" 2> /dev/null | grep -oE '/[^ ]+' | while read -r l; do [[ -e $r/lib/${l##*/} ]] || cp -L "$l" "$r/lib/"; done
    done
}
pack() { (cd "$1" && find . | cpio -o -H newc -R 0:0 --quiet) > "$2"; }

tree "$O/guest"
for m in nova-core nova-drm; do strip --strip-debug -o "$O/guest/m/$m.ko" "$(ko $m)"; done
mkdir -p "$O/guest/lib/firmware/nvidia/tu106"; cp -r "$FIRMWARE" "$O/guest/lib/firmware/nvidia/tu106/gsp"
pack "$O/guest" "$P/guest.cpio"
cp "$K/arch/x86/boot/bzImage" "$P/"; cp "$DEVICE" "$P/device"; cp "$VMM" "$P/vmm"
cp "$LEA_ROOT/vfio/reference/rtx2070/config-space.txt" "$P/"
"$LEA_ROOT/vfio/tools/synth-vbios.py" --blank 0x1f02 --ext-sig 0x4E56 --appid 0x85 "$P/rom.bin" > "$O/rom.log" || { cat "$O/rom.log"; exit 1; }
[[ $mode != direct ]] || { nova_vm "$P" "$O"; exit; }

if [[ $mode = slice ]]; then
    ko nova-slice > /dev/null || skip "no nova-slice.ko in $K"
    grep -qE '1|Y' /sys/module/kvm_{amd,intel}/parameters/nested 2> /dev/null || skip "nested KVM is off on this machine"
    SRC=$K; [[ -e $K/source ]] && SRC=$K/source
    mkdir -p "$O/inc/linux"; cp "$SRC/include/uapi/linux/nova_slice.h" "$O/inc/linux/"
    cc -O2 -I"$O/inc" -I"$SRC/tools/testing/selftests" -o "$O/nova_slice" "$SRC/tools/testing/selftests/drivers/nova-slice/nova_slice.c" || exit 1
    tree "$O/outer" "$P/device" "$P/vmm" "$O/nova_slice"; cp -r "$O/guest/lib/firmware" "$O/outer/lib/"; cp "$O/nova_slice" "$O/outer/bin/"
    for m in nova-core nova-drm nova-slice; do strip --strip-debug -o "$O/outer/m/$m.ko" "$(ko $m)"; done
    for m in virt/lib/irqbypass drivers/crypto/ccp/ccp arch/x86/kvm/kvm arch/x86/kvm/kvm-amd arch/x86/kvm/kvm-intel; do
        [[ -f $K/$m.ko ]] && strip --strip-debug -o "$O/outer/m/${m##*/}.ko" "$K/$m.ko"
    done
    mv "$P" "$O/outer/p"; mkdir "$P"; cp "$O"/outer/p/{bzImage,device,vmm,config-space.txt,rom.bin} "$P/"
    pack "$O/outer" "$P/guest.cpio"
    # INNER takes the caller's LIMIT.
    # shellcheck disable=SC2097,SC2098
    FB=4096 MEM=3584 NEST=1 INNER=${LIMIT:-120} LIMIT=600 nova_vm "$P" "$O"; exit
fi

command -v qemu-system-x86_64 > /dev/null || skip "no qemu-system-x86_64 for the outer VM"
grep -qE '1|Y' /sys/module/kvm_{amd,intel}/parameters/nested 2> /dev/null || skip "nested KVM is off on this machine"
R=${OUTER:-$(uname -r)}; M=/usr/lib/modules/$R/kernel
[[ -r /usr/lib/modules/$R/vmlinuz ]] && V=/usr/lib/modules/$R/vmlinuz || V=/boot/vmlinuz-$R
[[ -r $V ]] || skip "no readable kernel image of $R"
tree "$O/outer" "$P/device" "$P/vmm"; mv "$P" "$O/outer/p"
for m in virt/lib/irqbypass drivers/crypto/ccp/ccp arch/x86/kvm/kvm arch/x86/kvm/kvm-amd arch/x86/kvm/kvm-intel; do
    for f in "$M/$m".ko*; do
        case $f in *.zst) zstd -qdc "$f" ;; *.xz) xz -dc "$f" ;; *.gz) gzip -dc "$f" ;; *.ko) cat "$f" ;; esac > "$O/outer/m/${m##*/}.ko"
        [[ -s $O/outer/m/${m##*/}.ko ]] || rm "$O/outer/m/${m##*/}.ko"
    done
done
pack "$O/outer" "$O/outer.cpio"
timeout $((${LIMIT:-60} + 60)) qemu-system-x86_64 -accel kvm -cpu host -smp 4 -m 4096 -nodefaults -no-user-config -no-reboot -nographic -serial stdio \
    -kernel "$V" -initrd "$O/outer.cpio" -append "console=ttyS0 quiet panic=-1 loglevel=3 lea=outer lea_limit=${LIMIT:-60}" < /dev/null > "$O/outer.log" 2>&1
tr -d '\r' < "$O/outer.log" | sed -n '/outer VM:/,/NESTED end/p'
grep -aq '^NESTED PASS' "$O/outer.log" || { tail -n 5 "$O/outer.log"; exit 1; }
