// SPDX-License-Identifier: MIT
// launch: block=64 n=16384
// printf in the kernel: every 1024th thread prints one line, the result word holds what
// printf returned (the number of arguments, not of characters).
#include <stdio.h>

extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    unsigned i = blockIdx.x * 64u + threadIdx.x;
    if (i >= n) return;
    unsigned x = in[i], r = x ^ i;
    if (i % 1024u == 0u) {
        int a = printf("odd-printf %u %08x %lld %s %c %.3f\n", i, x, -(long long)i, "text", 'k', 0.125 * i);
        int b = printf("odd-printf plain\n");
        r += (unsigned)a * 0x10000u + (unsigned)b + 1u;
    }
    out[i] = r;
}
