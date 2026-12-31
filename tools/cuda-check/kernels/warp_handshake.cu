// SPDX-License-Identifier: MIT
// launch: block=32 n=65536
// Threads of one warp wait for each other: 16 pairs play ping-pong through shared
// memory, then all 32 take turns under a spin lock. Works only if the warp's threads are
// scheduled independently. Every wait is bounded; a lost one leaves 0xBAD00002.
#define SPINS (1u << 22)

static __device__ __noinline__ bool wait_for(volatile unsigned *p, unsigned want) {
    for (unsigned k = 0; k < SPINS; k++) {
        if (*p == want) {
            __threadfence_block();
            return true;
        }
    }
    return false;
}

extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    __shared__ volatile unsigned ball[16], turn[16];
    __shared__ unsigned lock;
    __shared__ volatile unsigned sum, visits;
    unsigned t = threadIdx.x, i = blockIdx.x * 32u + t, pair = t / 2u;
    unsigned x = i < n ? in[i] : 0u;
    if (t < 16u) turn[t] = 0u;
    if (t == 0) { lock = 0u; sum = 0u; visits = 0u; }
    __syncthreads();
    bool ok = true;
    unsigned h = x;
    for (unsigned r = 0; r < 8u && ok; r++) {
        if ((t & 1u) == 0u) {
            ball[pair] = h;
            __threadfence_block();
            turn[pair] = 2u * r + 1u;
            ok = wait_for(&turn[pair], 2u * r + 2u);
            h = ball[pair] * 3u + r;
        } else {
            ok = wait_for(&turn[pair], 2u * r + 1u);
            h = (h ^ ball[pair]) * 0x01000193u;
            ball[pair] = h;
            __threadfence_block();
            turn[pair] = 2u * r + 2u;
        }
    }
    unsigned k = 0;
    while (k < SPINS && atomicCAS(&lock, 0u, 1u) != 0u) k++;
    if (k == SPINS) ok = false;
    else {
        __threadfence_block();
        sum = sum + (x | 1u);        // not atomic: the lock protects it
        visits = visits + 1u;
        __threadfence_block();
        atomicExch(&lock, 0u);
    }
    __syncthreads();
    if (i < n) out[i] = ok ? h + sum * visits : 0xBAD00002u;
}
