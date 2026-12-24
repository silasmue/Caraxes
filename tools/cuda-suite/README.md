<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# CUDA suite

The same CUDA programs in a guest and on the host, for tests and for speed against native.

    suite.sh guest|native [group,...]

It runs from one folder that both sides see:

| In the folder | From |
|---|---|
| `suite.sh`, `memlat` (`cc -O2 memlat.c -lcuda`) | here |
| `probe/`, `bench-cu`, `work/{transformer,convnet,covtorch}.py` | Leandro-Test |
| `probe/suites/test_uvm_faults.py`, `test_hmm.py` | here |
| `work/pporl.py`, `ppoparts.py` | here |
| `python/`, `cupy/`, `llama/` | a standalone Python 3.13, CuPy and llama.cpp |
| `ktimes.ko`, `ktimes*.txt`, `ktsum.py`, `ktrounds.py` | `ktimes/`, only for the groups that trace the guest's kernel |

`TORCH_DIR` names the folder with PyTorch, `MODEL_DIR` the one with the llama.cpp models, `OUT_DIR` the logs.

- Groups for speed: `ppo`, `rl`, `work`, `llama`, `memlat`, `startl`, `uvm-turns`. Run them in turn with the native
  side; one run after the other on a busy host says nothing.
- Groups that fill the card's memory (`oom`, `uvm-over`, `uvm-oversub`, `uvm-mo`) are for a guest only: on the host
  they take the desktop's memory.
- `ktimes.ko` puts probes on functions of the guest's kernel and its NVIDIA modules. Load it in a guest only.
