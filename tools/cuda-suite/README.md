<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# CUDA suite

The same CUDA programs in a guest and on the host, for tests and for speed against native.

    suite.sh guest|native [group,...]

It runs from one folder that both sides see:

| In the folder | From |
|---|---|
| `suite.sh`, `par/`, `memlat` (`cc -O2 -Ipar memlat.c -lcuda`) | here |
| `libmeetllama.so` (`cc -O2 -shared -fPIC -Ipar par/meetllama.c -ldl`) | here |
| `probe/`, `work/covtorch.py` | acceptance-tests, `rlprobe.py` with `par/rlprobe.patch` |
| `bench-cu` (`cc -O2 -Ipar bench-cu.c -lcuda`), `work/{transformer,convnet}.py` | `vfio/tools`, with `par/tools.patch` |
| `probe/suites/test_uvm_faults.py`, `test_hmm.py` | here |
| `work/pporl.py`, `cpuops.py`, `ppoparts.py`, `ppostamp.py`, `idlectx.py`, `prof.py` | here |
| `check/cucheck` | [cuda-check](../cuda-check/README.md), `build.sh` |
| `python/`, `cupy/`, `llama/` | a standalone Python 3.13, CuPy and llama.cpp |
| `ktimes.ko`, `ktimes*.txt`, `ktsum.py`, `ktrounds.py` | `ktimes/`, only for the groups that trace the guest's kernel |

`TORCH_DIR` names the folder with PyTorch, `MODEL_DIR` the one with the llama.cpp models, `OUT_DIR` the logs.

- Groups for speed: `ppo`, `rl`, `work`, `llama`, `memlat`, `startl`, `uvm-turns`. Run them in turn with the native
  side; one run after the other on a busy host says nothing.
- `par` measures one or two suites at a time, natively or in guests: the programs wait for each other before every
  measured section and measure for a fixed time (`par/meet.h`, `par/meet.py`). Give each suite `PAR=2`, an `ID` of its
  own and the same empty folder in `SYNC`; a guest takes `par=` and `id=` from its command line and the folder from the
  virtiofs tag `sync`. Rates are summed, times are the mean of both.
- `bench` is `cucheck --bench`, the speed of single calls. The same program runs on Windows
  ([cuda-suite.ps1](../windows/cuda-suite.ps1)).
- `cpu` runs one program at a time for 12 s and notes each start in the shared folder (`mark=1` in a guest, `MARK`
  natively). `cpu/cost.py record` samples the CPU time of the VMM, the device and the programs on the host at the same
  time, `cpu/cost.py show` turns both into CPU time per launch, image or token, in the guest and on the host.
- `ppolong` is one long PPO run that prints the time of every update, `ppostamp` does the same for the parts of a
  step: for conditions that change while they run.
- Groups that fill the card's memory (`oom`, `uvm-over`, `uvm-oversub`, `uvm-mo`) are for a guest only: on the host
  they take the desktop's memory.
- `ktimes.ko` puts probes on functions of the guest's kernel and its NVIDIA modules. Load it in a guest only.
