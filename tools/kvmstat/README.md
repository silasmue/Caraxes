<!-- SPDX-License-Identifier: MIT -->
# kvmstat

KVM's own statistics of every vCPU, once a second, without root and without a change to the VMM.

```
cc -O2 -shared -fPIC -o kvmstat.so kvmstat.c -ldl -lpthread
LD_PRELOAD=$PWD/kvmstat.so KVMSTAT=$PWD/kvmstat.txt cloud-hypervisor --seccomp false ...
python3 kvmstat.py kvmstat.txt 00:10:00 00:10:30
```

- The VMM must have no file capabilities, or the loader ignores `LD_PRELOAD`: use a copy.
- `--seccomp false`, because the library opens the statistics from the VMM's own threads. For measurements only.
- What `exits` counts beyond the named kinds (`mmio_exits`, `halt_exits`, `irq_exits`, ...) is handled in KVM itself:
  mostly writes to MSRs and to CR8. KVM does not count these apart.
