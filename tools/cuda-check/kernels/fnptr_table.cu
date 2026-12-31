// SPDX-License-Identifier: MIT
// launch: block=64 n=262144
// Indirect calls: a module-global table of 64 function addresses (relocations in the
// data section), a pointer handed to another thread through shared memory, and a dense
// switch (jump table).
#define SEED 0x9E3779B1u
typedef unsigned (*op_t)(unsigned, unsigned);

static __device__ __forceinline__ unsigned rotl(unsigned x, unsigned s) {
    s &= 31u;
    return (x << s) | (x >> ((32u - s) & 31u));
}
template <int K> __device__ __noinline__ unsigned op(unsigned a, unsigned b) {
    return (a ^ (K * SEED)) * (2u * K + 1u) + rotl(b, K);
}
#define T4(k) op<k>, op<k + 1>, op<k + 2>, op<k + 3>
#define T16(k) T4(k), T4(k + 4), T4(k + 8), T4(k + 12)
__device__ op_t table[64] = {T16(0), T16(16), T16(32), T16(48)};

static __device__ __noinline__ unsigned jump(unsigned k, unsigned x) {
    switch (k & 15u) {
    case 0: return x + 3u;
    case 1: return x * 5u;
    case 2: return x ^ 0x55555555u;
    case 3: return rotl(x, 7);
    case 4: return x - 11u;
    case 5: return ~x;
    case 6: return x * 13u + 1u;
    case 7: return rotl(x, 19) ^ 1u;
    case 8: return x >> 1;
    case 9: return x << 1;
    case 10: return x * x;
    case 11: return x | 0x10101u;
    case 12: return x & 0xFFFEFFFEu;
    case 13: return x + rotl(x, 9);
    case 14: return x ^ (x >> 16);
    default: return x * 0x01000193u;
    }
}

extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    __shared__ op_t mail[64];
    unsigned t = threadIdx.x, i = blockIdx.x * 64u + t;
    unsigned x = i < n ? in[i] : 0u;
    mail[t] = table[x & 63u];
    __syncthreads();
    op_t from = mail[(t + 1u) & 63u];
    for (int r = 0; r < 6; r++) {
        x = table[(x >> 5) & 63u](x, i);
        x = jump(x >> 11, x);
    }
    x = from(x, t);
    __syncthreads();
    if (i < n) out[i] = x;
}
