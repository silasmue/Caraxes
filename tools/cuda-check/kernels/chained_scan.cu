// SPDX-License-Identifier: MIT
// launch: block=256 n=1048576
// A prefix sum in one pass: each block waits for the sum of the block before it, with
// acquire and release between running blocks. Needs what every scan of this kind needs:
// blocks start in order and a waiting block does not keep its predecessor from running.
// The wait ends after 2^30 cycles (under a second), then the sums are wrong but the
// kernel ends. Every flag is cleared by its only reader, so the next launch finds zeros.
__device__ unsigned flag[4096], total[4096];

extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    __shared__ unsigned s[2][256];
    __shared__ unsigned before;
    unsigned t = threadIdx.x, b = blockIdx.x, i = b * 256u + t;
    s[0][t] = i < n ? in[i] : 0u;
    __syncthreads();
    unsigned a = 0;
    for (unsigned d = 1; d < 256u; d *= 2u, a ^= 1u) {
        s[a ^ 1u][t] = s[a][t] + (t >= d ? s[a][t - d] : 0u);
        __syncthreads();
    }
    if (t == 0) {
        unsigned sum = 0;
        if (b > 0) {
            long long start = clock64();
            unsigned ready = 0;
            while (!(ready = __nv_atomic_load_n(&flag[b - 1u], __NV_ATOMIC_ACQUIRE, __NV_THREAD_SCOPE_DEVICE))) {
                if (clock64() - start > (1ll << 30)) break;
                __nanosleep(200);
            }
            sum = ready ? total[b - 1u] : 0xDEAD0000u;
            __nv_atomic_store_n(&flag[b - 1u], 0u, __NV_ATOMIC_RELAXED, __NV_THREAD_SCOPE_DEVICE);
        }
        before = sum;
        if (b + 1u < gridDim.x) {
            total[b] = sum + s[a][255];
            __nv_atomic_store_n(&flag[b], 1u, __NV_ATOMIC_RELEASE, __NV_THREAD_SCOPE_DEVICE);
        }
    }
    __syncthreads();
    if (i < n) out[i] = before + s[a][t];
}
