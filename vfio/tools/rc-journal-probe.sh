#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
# Run vfio/tools/rc-journal-probe.c in the running guest (tools/vfio-vm.sh with the
# caller's VM environment, from the main checkout): build it there and read the device's
# RC journal back as root (RC_GET_ERROR_COUNT, RC_GET_ERROR_V2, RC_SET_CLEAN_ERROR_HISTORY).
# The records come from the device, when a real RC happens.
# Usage: rc-journal-probe.sh [seconds]; exit status of the probe (0 round trip, 3 no record).
set -uo pipefail
SECONDS_WAIT=${1:-60}
HERE=$(cd "$(dirname "$(readlink -f "$0")")" && pwd -P)
R=${LVFIO_MAIN:-$LEANDRO_LAB}
cd "$R" || exit 1
SRC=$(base64 -w0 "$HERE/rc-journal-probe.c")
# The device nodes, as nvidia-modprobe makes them (major 195: minor 255 control, 0 the GPU),
# on a guest where nothing has opened the GPU yet (the 610 image has no nvidia-smi on PATH).
tools/vfio-vm.sh ssh 'for n in nvidiactl:255 nvidia0:0; do [ -e /dev/${n%:*} ] || sudo mknod -m 666 /dev/${n%:*} c 195 ${n#*:}; done; ls -l /dev/nvidiactl /dev/nvidia0' || exit 1
tools/vfio-vm.sh ssh "echo $SRC | base64 -d > /tmp/rc-journal-probe.c && gcc -O2 -Wall -o /tmp/rc-journal-probe /tmp/rc-journal-probe.c && echo built" || exit 1
tools/vfio-vm.sh ssh "sudo /tmp/rc-journal-probe $SECONDS_WAIT"
rc=$?
tools/vfio-vm.sh ssh 'sudo dmesg | grep -E "NVRM: Xid" | tail -10'
echo "rc-journal-probe rc=$rc"
exit $rc
