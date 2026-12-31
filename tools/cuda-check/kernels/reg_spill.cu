// SPDX-License-Identifier: MIT
// launch: block=64 n=131072
// 320 values alive at once: more than the 255 registers a thread can have, so the JIT
// must spill to local memory; also the largest register state to save on a preemption.
extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    unsigned i = blockIdx.x * 64u + threadIdx.x;
    if (i >= n) return;
    unsigned v[320], x = in[i];
#pragma unroll
    for (int k = 0; k < 320; k++) {
        x = (x ^ (x >> 13)) * 0x9E3779B1u + (unsigned)k;
        v[k] = x;
    }
    for (unsigned r = 0; r < 64; r++) {
#pragma unroll
        for (int k = 0; k < 320; k++) v[k] = v[k] * 0x01000193u + (v[(k * 7 + 101) % 320] ^ r);
    }
    unsigned h = i;
#pragma unroll
    for (int k = 0; k < 320; k++) h = h * 31u + v[k];
    out[i] = h;
}
