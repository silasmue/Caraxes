<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# dmem display reserve in Linux B's variant (2026-09-29)

Design, facts and test plan: [llm/research/dmem-cap-2026-09-29.md](../../research/dmem-cap-2026-09-29.md).
Guest files: [crates/vfio-user-nvgpu/guest/dmem-cap](../../../crates/vfio-user-nvgpu/guest/dmem-cap).

# A. Kernel and units (stock 6.8 boot; about 15 min, mostly apt and DKMS)
$B/desktop-b-dmem.sh up && $B/desktop-b-dmem.sh wait 200
$B/prepare-hwe.sh                      # log $B/prepare/prepare.txt; ends with the VM down

# B. First boot of 7.0.0-34 and the checks before the game
NIGHT_SERVER=$BIN NIGHT_FB_MIB=4096 NIGHT_SLOT=0 LVFIO_NO_TRACE=1 $B/desktop-b-dmem.sh up
$B/desktop-b-dmem.sh wait 200
$B/desktop-b-dmem.sh ssh 'sudo modprobe nvidia && sudo modprobe nvidia_modeset && sudo modprobe nvidia_drm modeset=1 && echo modules-ok; bash ~/Leandro-guest/display-up.sh >/dev/null 2>&1; sudo systemctl start gdm3; sleep 15; XDG_RUNTIME_DIR=/run/user/1000 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus systemctl --user start app-dev.lizardbyte.app.Sunshine.service; sleep 6'
$B/desktop-b-dmem.sh ssh 'bash -s' < $B/guest-dmem-check.sh > $B/check-1.txt 2>&1
$B/desktop-b-dmem.sh down

- Linux B (`desktop-b`) stays bootable with its own wrapper.
- `DMEM_KERNEL=stock desktop-b-dmem.sh up` boots the copy on 6.8 again. Both halves then log "no dmem controller" and cap nothing.

## Pass criteria (per run of C)

- `guest-monitor.txt`: `nvkms_fail=0`, `xid=0` at the end.
- `benchmark-result.txt` written.
- `timeline.txt`: `host-rmse` non-zero until the result.
- `game-start.txt`: the game's cgroup in app.slice, with no WARNING.
- `guest-dmem.txt`: one "read back ok" line for cap on.
- Control: the refusal reproduces.

## Results

- **A, B (operator, 2026-09-29).**
  - `prepare/prepare.txt`: 7.0.0-34 installed, DKMS 615.71.09 built, boot files copied (sha256 equal), units installed.
  - `check-1.txt` (1 GiB profile): both halves ran; NVML inside app.slice reports app.slice's `dmem.max` as total.
- **C, cap-on-1** (4 GiB): NVKMS refused at 648 s.
  - Free VRAM was 2 MiB, app.slice 3461 of 3555 MiB; usage outside app.slice had grown by about 175 MiB against R = 84 MiB.
  - Steam hung at its shader-cache prompt, so the game was started directly (`systemd-run --user --scope --slice=app.slice`, `SteamAppId=750920`).
  - Only the text evidence is committed (`.log` files are git-ignored); the shots stay in the run directory on the NAS.
- **Parked:** the next step is a 6 GiB run without a cap (leak or reserve). Analysis: [dmem-cap-2026-09-29.md](../../research/dmem-cap-2026-09-29.md) "Status".

## Display reserve (RM patch, 2026-09-29)

```bash
B=/var/lib/leandro/vfio/wt-dmem/llm/runs/dmem-2026-09-29/README.md
BIN=<device binary>
export DMEM_KERNEL=stock                       # 6.8.0-136; the build is per kernel

# 1. Build the patched nvidia.ko in the guest (once per kernel; about 2 min)
NIGHT_SERVER=$BIN NIGHT_FB_MIB=4096 NIGHT_SLOT=0 LVFIO_NO_TRACE=1 $B/desktop-b-dmem-6g.sh up
$B/desktop-b-dmem-6g.sh wait 200
$B/display-reserve-prepare.sh $B/drsv-build
$B/desktop-b-dmem-6g.sh down

Pass for the reserve run:
- `guest-monitor.txt` ends with `nvkms_fail=0 xid=0`;
- `benchmark-result.txt` is written;
- `timeline.txt` shows `host-rmse` non-zero until the result;
- `guest-prep.txt` shows `loaded /opt/Leandro/display-reserve/…` with `RmDisplayReserve=1`; the bench stops if that build is not the loaded one.
- `guest-monitor.txt` shows the reserve's state lines ("display reserve: 51 MiB for a 10240 KiB scanout surface"; "released …" when it served a refusal).

The control must reproduce the NVKMS refusal.

Smoke 2026-09-29 (`drsv-smoke3/`, 1 GiB, GNOME):
- reserve on: 199 MiB used against 148 MiB off; 51 MiB held.
- VRAM filled by CUDA: a 1080p dumb buffer was granted twice with the reserve (one 10 MiB chunk released, refilled after the free) and refused twice without it (ENOMEM).
