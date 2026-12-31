<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# NVIDIA open kernel module patches

Against [NVIDIA/open-gpu-kernel-modules](https://github.com/NVIDIA/open-gpu-kernel-modules) tag `615.71.09`. The patch is `git format-patch` output, so `git am` and `git apply` accept it.

| Patch | Change | Files |
|---|---|---|
| [0001](0001-nvidia-nvidia-modeset-hold-a-video-memory-reserve-fo.patch) | Display reserve: NVKMS declares how much video memory RM holds for scanout surfaces, from the committed modes and the bound surfaces (new kernel-privileged control `NV0073_CTRL_CMD_SYSTEM_SET_DISPLAY_RESERVE`, `nvidia-modeset` parameter `display_reserve_mib`, off by default). RM holds it as PMA page runs, gives a run to a kernel scanout allocation refused for lack of memory, and takes such an allocation back into the reserve when it is freed. |
