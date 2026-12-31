// SPDX-License-Identifier: MIT
// launch: block=128 n=262144
// One function gets a pointer to local, shared or global memory, picked per thread at
// run time: generic loads, stores and atomics go through the shared and local memory
// windows the context sets up, and the hardware has to tell the spaces apart.
union Cell {
    unsigned w[4];
    unsigned long long q[2];
    unsigned char b[16];
};
__device__ Cell scratch[65536];

static __device__ __noinline__ unsigned touch(Cell *p, unsigned x) {
    unsigned tag = (__isShared(p) ? 1u : 0u) | (__isLocal(p) ? 2u : 0u) | (__isGlobal(p) ? 4u : 0u);
    p->w[0] = x;
    p->w[1] = p->w[0] * 3u;
    p->b[2] ^= 0x5Au;
    p->q[1] = ((unsigned long long)x << 32) | p->w[1];
    p->q[1] += p->w[0];
    return (p->w[0] ^ p->w[1] ^ p->w[2] ^ (p->w[3] * 7u)) * 8u + tag;
}

extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    __shared__ Cell sh[128];
    Cell lo;
    unsigned t = threadIdx.x, i = blockIdx.x * 128u + t;
    unsigned x = i < n ? in[i] : 0u, kind = x % 3u;
    if (kind == 2u && i >= 65536u) kind = 1u;            // the global cells are for the first 65536
    Cell *p = kind == 0u ? &lo : kind == 1u ? &sh[t] : &scratch[i];
    unsigned h = touch(p, x);
    p->w[0] = 0u;
    if (kind != 0u) {
        for (unsigned k = 1; k <= 4; k++) h = h * 31u + atomicAdd(&p->w[0], x + k);
    }
    if (i < n) out[i] = h + p->w[0];
}
