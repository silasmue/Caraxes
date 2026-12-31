# shellcheck shell=bash
# SPDX-License-Identifier: MIT
# The guest driver a Leandro VFIO run targets, in one place (sourced by tools/vfio-vm.sh and
# tools/vfio-gate.sh, never run). The default is the repository's DRIVER_VERSION;
# LVFIO_DRIVER=610|615 overrides it for one run. vfio_driver_select sets:
#   LVFIO_DRIVER          the major (610 or 615); LVFIO_DRIVER_EXPLICIT=1 when the caller set it
#   LVFIO_DRIVER_VERSION  the full version (610.57.04 or 615.71.09): what the gates expect
#                           the guest's nvidia-smi to report and what sync-tests writes into
#                           the guest's acceptance-tests/DRIVER_VERSION
#   LVFIO_GUEST_LIBDIR    the guest directory with libcuda.so.1 and libnvidia-ml.so.1
#   LVFIO_GUEST_SMI       the guest's nvidia-smi of that version
#   LVFIO_GUEST_ABI       not set here: the device reads the guest's ABI at its GSP boot
#                           (llm/research/one-abi-binary-2026-09-28.md). A caller's value
#                           pins the device; with LVFIO_DRIVER=615 it must be 615 or unset
# LVFIO_GUEST_NVRM=<dir> still overrides the guest userspace as <dir>/lib and
# <dir>/bin/nvidia-smi. vfio_driver_image <vm dir> prints the base image of the driver.
# Guest layouts: llm/design/vfio/guest-driver-versions.md section 8.

# Returns non-zero with a message on stderr for anything it does not know (fail closed).
vfio_driver_select() {
    local root=${LEA_ROOT:?LEA_ROOT unset} file
    LVFIO_DRIVER_EXPLICIT=${LVFIO_DRIVER:+1}
    if [[ -n ${LVFIO_DRIVER:-} ]]; then
        case $LVFIO_DRIVER in
            610) LVFIO_DRIVER_VERSION=610.57.04 ;;
            615) LVFIO_DRIVER_VERSION=615.71.09 ;;
            *) printf 'ERROR: LVFIO_DRIVER=%s: must be 610 (610.57.04) or 615 (615.71.09)\n' "$LVFIO_DRIVER" >&2
               return 1 ;;
        esac
    else
        file=$(tr -d '[:space:]' < "$root/DRIVER_VERSION") || return 1
        case $file in
            610.57.04) LVFIO_DRIVER=610 ;;
            615.71.09) LVFIO_DRIVER=615 ;;
            *) printf 'ERROR: DRIVER_VERSION is %s; tools/lib/driver.sh knows 610.57.04 and 615.71.09\n' "$file" >&2
               return 1 ;;
        esac
        LVFIO_DRIVER_VERSION=$file
    fi
    case $LVFIO_DRIVER in
        610)
            # The baked image's own userspace (/opt/nvrm, llm/design/vfio/testing.md section 2).
            LVFIO_GUEST_LIBDIR=/opt/nvrm/lib
            LVFIO_GUEST_SMI=/opt/nvrm/bin/nvidia-smi ;;
        615)
            # NVIDIA's ubuntu2404 packages install into the system paths; the image still
            # carries the 610 userspace in /opt/nvrm, outside the linker's path.
            LVFIO_GUEST_LIBDIR=/usr/lib/x86_64-linux-gnu
            LVFIO_GUEST_SMI=/usr/bin/nvidia-smi
            if [[ -n ${LVFIO_GUEST_ABI:-} && $LVFIO_GUEST_ABI != 615 ]]; then
                printf 'ERROR: LVFIO_DRIVER=615 with LVFIO_GUEST_ABI=%s; unset it or set 615\n' "$LVFIO_GUEST_ABI" >&2
                return 1
            fi ;;
    esac
    if [[ -n ${LVFIO_GUEST_NVRM:-} ]]; then
        LVFIO_GUEST_LIBDIR=$LVFIO_GUEST_NVRM/lib
        LVFIO_GUEST_SMI=$LVFIO_GUEST_NVRM/bin/nvidia-smi
    fi
}

# vfio_driver_image <vm dir>: the base image of the selected driver. The 610 image lives
# in the v1 VM directory ($LEA_VM_DIR); the 615 image is Leandro VFIO's own (LVFIO_IMAGES,
# default /var/lib/leandro/vfio/images).
vfio_driver_image() {
    case $LVFIO_DRIVER in
        610) printf '%s\n' "$1/guest-baked-20260801-610.57.04-20260820-105733.qcow2" ;;
        615) printf '%s\n' "${LVFIO_IMAGES:-/var/lib/leandro/vfio/images}/guest-baked-2026-09-24-615.71.09.qcow2" ;;
    esac
}
