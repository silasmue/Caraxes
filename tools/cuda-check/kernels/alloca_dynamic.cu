// SPDX-License-Identifier: MIT
// launch: block=64 n=65536 stack=8192
// alloca() with a size known only at run time (PTX alloca, ISA 7.3), several per frame,
// freed when the function returns, in a loop and below a recursion.
#include <alloca.h>

static __device__ __noinline__ unsigned fold(const unsigned *p, unsigned len, unsigned h) {
    for (unsigned k = 0; k < len; k++) h = (h ^ p[k]) * 0x01000193u;
    return h;
}
static __device__ __noinline__ unsigned level(unsigned x, unsigned depth) {
    unsigned la = 1u + x % 60u, lb = 1u + (x >> 7) % 30u;
    unsigned *a = (unsigned *)alloca(la * sizeof(unsigned));
    unsigned *b = (unsigned *)alloca(lb * sizeof(unsigned));
    for (unsigned k = 0; k < la; k++) a[k] = x * (k + 1u);
    for (unsigned k = 0; k < lb; k++) b[k] = x ^ (k * 0x9E3779B1u);
    unsigned h = depth ? level(fold(a, la, x), depth - 1u) : 0x811C9DC5u;
    unsigned bad = (((unsigned long long)a | (unsigned long long)b) & 15u) != 0u;
    return fold(b, lb, fold(a, la, h)) + bad;
}

extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    unsigned i = blockIdx.x * 64u + threadIdx.x;
    if (i >= n) return;
    unsigned x = in[i], h = 0;
    for (unsigned r = 0; r < 4; r++) h += level(x + r, (x >> (8u * r)) & 7u);
    out[i] = h;
}
