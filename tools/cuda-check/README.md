<!-- SPDX-License-Identifier: MIT -->
# cuda-check

CUDA tests that judge themselves, the same ones on Linux and Windows. They cover what ordinary programs leave out:
deep recursion, virtual functions, `malloc` in a kernel, 200 KB of code, the largest groups, tensor cores with odd
types, the JIT with old and new PTX, the linker, many streams, modules and contexts, a grid that must run at once,
semaphores, textures and surfaces, memory mapped by hand and moved while kernels run, graphs with loops, memory and
events shared between processes, and faults.

    build.sh [ptx]                 # out/cucheck and out/cucheck.exe (zig in the path or in ZIG); ptx: compile the kernels first
    cucheck [--list] [--faults] [--repeat N] [test...]
    cucheck --bench [--meet|PART]  # the speed of the usual calls, about 45 s
    table.py native=a.txt VM=b.txt # one table from the output of several runs

It needs NVIDIA's driver only. `cucheck` loads `libcuda.so.1`, `cucheck.exe` loads `nvcuda.dll`, and the kernels are in
the program as PTX. Every test runs in a process of its own and prints `CASE <name> ok|FAIL|skip`; the last line is
`CUCHECK <n> ok, <n> failed, <n> skipped`, the exit code 0 only without a failure.

- **Kernels** (`kernels/<name>.cu`, `expect/<name>.c`): one `run(out, in, n)` on the card and its twin on the CPU. Both
  must agree bit for bit, for the usual `n` and for an uneven one, and nothing behind `out[n-1]` may change. The second
  line of the kernel says how to launch it: `// launch: block=B n=N [stack=BYTES] [heap=BYTES]`.
- **API** (`api.c`, `kernels/api.cu`): tests that need more than one launch.
- **Faults** (`--faults`): reads, writes and atomics at an address never mapped, at NULL and in freed memory, a store
  to read-only memory, a misaligned one, a trap, an assertion, an endless recursion, a jump to nowhere, faults beside
  a program that computes, an endless kernel. The driver has to name the right error, and the next program must find a
  working card. Run them in a guest, not on a host whose desktop is on the card.

The harmless tests take about 40 s and up to 700 MB of the card's memory.

The [Linux suite](../cuda-suite/suite.sh) adds `--faults` in a guest.
The [Windows suite](../windows/cuda-suite.ps1) runs a subset in its `faults` group.
Use `cucheck --faults` for the full check. [card-run](../card-run/README.md) omits deliberate faults.

## Results

The [December 30 gate](../../llm/runs/gate-2026-12-30/RESULT.md) used Cloud Hypervisor
and an RTX 2070. The host desktop ran on two 2560×1440 screens.

| Guest | OK | Failed | Skipped |
|---|---:|---:|---:|
| Linux VFIO 620.85.02 with `leandro_uvm` | 69 to 70 | 0 to 1 | 1 |
| Linux VirtIO 620.85.02 | 70 | 0 | 1 |
| Windows 11 VFIO 621.47 | 65 | 5 | 1 |

- Linux VFIO: `assert` passes only in some runs. The error is often 719 instead of 710.
- Windows failed `misaligned`, `trap`, `assert`, `beside-faults` and `endless`. The expected error codes came from Linux;
  native Windows is untested.
- More in the [known issues](../../docs/known-issues.md).

## Benchmarks

The same sections on every system: a whole program, a context, launches, allocations, copies, three kernels,
round trips and managed memory. Each prints its median and in brackets the tenth and the ninetieth of a hundred. With
`--meet` the first section starts with the next full minute and every other one in a slot of its own, so that two
programs measure the same thing at the same time; start both early in a minute, with clocks that agree. With the name
of a part only that one runs: programs, launches, allocations, copies, kernels or managed.
