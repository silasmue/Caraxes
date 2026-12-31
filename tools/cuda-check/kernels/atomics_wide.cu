// SPDX-License-Identifier: MIT
// launch: block=128 n=524288
// Atomics of the other widths on pairs of result words: 64-bit integer operations,
// 64-bit and 16-bit compare and swap, float and double addition of small whole numbers
// (exact in any order). The last word of an odd n has no pair and is written directly.
static __device__ __forceinline__ unsigned mix(unsigned x) {
    x ^= x >> 15;
    x *= 0x9E3779B1u;
    x ^= x >> 13;
    return x;
}

extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    unsigned i = blockIdx.x * 128u + threadIdx.x;
    if (i >= n) return;
    unsigned x = in[i], pairs = n / 2u;
    if (i == n - 1u && (n & 1u)) out[i] = x ^ 0xC3C3C3C3u;
    if (pairs == 0u) return;
    for (unsigned r = 0; r < 3; r++) {
        unsigned j = (unsigned)(((unsigned long long)i * 3u + r * 10007ull) % pairs);
        unsigned long long v = ((unsigned long long)mix(x + r) << 32) | mix(x ^ (r + 9u));
        unsigned long long *p = (unsigned long long *)&out[2u * j];
        switch (j & 7u) {
        case 0: atomicAdd(p, v); break;
        case 1: atomicXor(p, v); break;
        case 2: atomicOr(p, v & 0x0101010101010101ull); break;
        case 3: atomicMax(p, v); break;
        case 4: atomicMin((long long *)p, (long long)v); break;
        case 5: atomicAdd((double *)p, (double)(v & 0xFFFFFu)); break;
        case 6:
            atomicAdd((float *)p, (float)(v & 255u));
            atomicAdd((float *)p + 1, (float)((v >> 8) & 255u));
            break;
        default:
            if (j & 8u) {
                unsigned long long a = *(volatile unsigned long long *)p, b;
                while ((b = atomicCAS(p, a, a + v * v)) != a) a = b;
            } else {
                for (unsigned k = 0; k < 4; k++) {
                    unsigned short *h = (unsigned short *)p + k;
                    unsigned short a = *(volatile unsigned short *)h, b;
                    while ((b = atomicCAS(h, a, (unsigned short)(a + (v >> (16u * k))))) != a) a = b;
                }
            }
        }
    }
}
