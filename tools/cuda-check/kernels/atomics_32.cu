// SPDX-License-Identifier: MIT
// launch: block=128 n=1048576
// Every 32-bit atomic, in shared memory inside a block and in global memory between
// blocks. Each word gets one kind of operation, from four writers in different blocks,
// so the result does not depend on the order.
static __device__ __forceinline__ unsigned mix(unsigned x) {
    x ^= x >> 15;
    x *= 0x9E3779B1u;
    x ^= x >> 13;
    return x;
}

extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    __shared__ unsigned s[8];
    unsigned t = threadIdx.x, i = blockIdx.x * 128u + t;
    unsigned x = i < n ? in[i] : 0u;
    if (t == 0) {
        s[0] = 0xFFFFFFFFu; s[1] = 0xFFFFFFFFu; s[2] = 0u; s[3] = 0u;
        s[4] = 0u; s[5] = 7u; s[6] = 0u; s[7] = 0u;
    }
    __syncthreads();
    atomicAnd(&s[0], mix(x) | mix(x + 1u) | mix(x + 2u) | 0x80000001u);
    atomicMin(&s[1], mix(x));
    atomicMax(&s[2], mix(x));
    atomicAdd(&s[4], atomicExch(&s[3], mix(x + 3u)));   // all exchanged values but the last
    atomicInc(&s[5], 100u);
    atomicDec(&s[6], 50u);
    unsigned old = s[7], seen;                           // compare and swap: x -> x + v * v
    while ((seen = atomicCAS(&s[7], old, old + x * x)) != old) old = seen;
    __syncthreads();
    unsigned w = s[0] ^ s[1] ^ s[2] ^ (s[3] + s[4]) ^ (s[5] << 8) ^ (s[6] << 16) ^ s[7];

    if (i >= n) return;
    for (unsigned r = 0; r < 4; r++) {
        unsigned j = (unsigned)(((unsigned long long)i * 5u + r * 40961ull) % n);
        unsigned v = mix((x + r) ^ w);
        unsigned *p = &out[j];
        switch (j & 7u) {
        case 0: atomicAdd(p, v); break;
        case 1: atomicSub(p, v); break;
        case 2: atomicOr(p, v & (0x11111111u << (r & 3u))); break;
        case 3: atomicXor(p, v); break;
        case 4: atomicMax(p, v); break;
        case 5: atomicMin((int *)p, (int)v); break;
        case 6: atomicInc(p, 0x7FFFFFFFu); break;
        default: {
            unsigned a = *(volatile unsigned *)p, b;
            while ((b = atomicCAS(p, a, a + v * v)) != a) a = b;
        }
        }
    }
}
