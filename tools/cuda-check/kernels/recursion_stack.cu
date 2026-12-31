// SPDX-License-Identifier: MIT
// launch: block=64 n=65536 stack=8192
// Real recursion, up to 121 frames deep: every frame keeps an array whose contents are
// used after the inner call returns, so a stack that is too small or overlaps shows up.
// The larger stack makes the driver replace the context's local memory.
static __device__ __noinline__ unsigned odd(unsigned x, unsigned depth);

static __device__ __noinline__ unsigned even(unsigned x, unsigned depth) {
    unsigned keep[8];
    for (unsigned k = 0; k < 8; k++) keep[k] = x * (2u * k + 1u) + depth;
    unsigned r = depth ? odd(x ^ keep[x & 7u], depth - 1u) : x;
    for (unsigned k = 0; k < 8; k++) r = r * 31u + keep[(r + k) & 7u];
    return r;
}
static __device__ __noinline__ unsigned odd(unsigned x, unsigned depth) {
    unsigned keep[6];
    for (unsigned k = 0; k < 6; k++) keep[k] = (x >> k) ^ (depth * 0x01010101u);
    unsigned r = depth ? even(x + keep[x % 6u], depth - 1u) : ~x;
    for (unsigned k = 0; k < 6; k++) r = (r ^ keep[(r + k) % 6u]) * 0x01000193u;
    return r;
}
// Two inner calls per frame: the return addresses form a tree.
static __device__ __noinline__ unsigned tree(unsigned x, unsigned depth) {
    if (depth == 0u) return x * 0x9E3779B1u;
    unsigned a = tree(x + 1u, depth - 1u);
    unsigned b = tree(x ^ a, depth - 1u);
    return a - b * 3u;
}

extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    unsigned i = blockIdx.x * 64u + threadIdx.x;
    if (i >= n) return;
    unsigned x = in[i];
    out[i] = even(x, x % 121u) ^ tree(x, (x >> 8) % 7u);
}
