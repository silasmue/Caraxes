<!-- SPDX-License-Identifier: MIT -->
# Four-guest gate, 2026-12-30

Device `vfio-user-nvgpu` at ca9723fa (build ln26), Cloud Hypervisor with `x_readonly_mmap_fds` (`patches/`), `leandro_uvm` with 1,024
channels per session. Host: RTX 2070, driver 620.85.02, kernel 7.3.11, desktop on 2x 2560x1440 on the same card.

| Guest | Result |
|---|---|
| NVIDIA open 620.85.02 (Linux 7.3.9), `LEA_UVM=1` | `cuda-check --faults`: 70 ok, 0 failed, 1 skipped. With the build before (ln25): managed memory, driver API, PyTorch and breadth groups of `cuda-suite` all rc 0, but for the oversubscription case that the guest's own OOM killer ends (rc 137, as in every gate) |
| NVIDIA 621.47 (Windows 11) | `cuda-check --faults` twice: 65 ok, 5 failed, 1 skipped each time. Time Spy runs to its end without a host Xid |
| nova-core (Linux 7.4, GSP-RM 570.144) | insmod, 3 unbind and bind cycles, no driver error |
| nouveau with Mesa NVK (Linux 7.3.9) | offscreen Vulkan 3 of 3, compute 3 of 3, page flips; `vkinfo` and `vkrt` rc 1 as in every gate |

Windows, the five that fail: `misaligned`, `trap` and `assert` come back as error 700 instead of their own codes, `beside-faults` contains the
first of them, `endless` never ends because no TDR is raised. Native Windows is not measured yet, so the codes are Linux's.

Open: the build before (ln25) stood still once in its first full Windows check, after the second deliberate fault (06:55), and passed when repeated
with a trace. The cause is not known. Between the builds only the reset of a channel already reported dead changed, and no run showed that path.
