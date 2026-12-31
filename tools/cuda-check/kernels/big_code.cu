// SPDX-License-Identifier: MIT
// launch: block=128 n=262144
// One kernel of more than 200 KB of code: 2048 different steps without a loop.
// A long JIT, a large code upload, and instruction fetch beyond the caches of a multiprocessor.
template <unsigned L, unsigned N> struct Steps {
    static __device__ __forceinline__ void go(unsigned &x, unsigned &y) {
        Steps<L, N / 2>::go(x, y);
        Steps<L + N / 2, N - N / 2>::go(x, y);
    }
};
template <unsigned L> struct Steps<L, 1> {
    static __device__ __forceinline__ void go(unsigned &x, unsigned &y) {
        x = (x ^ (y >> (1u + L % 13u))) * (L * 0x9E3779B0u + 0x85A5u + 2u * L);
        y = (y + (x ^ (L * 0x01000193u))) ^ (x << (1u + L % 11u));
    }
};

extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    unsigned i = blockIdx.x * 128u + threadIdx.x;
    if (i >= n) return;
    unsigned x = in[i], y = i;
    Steps<0, 2048>::go(x, y);
    out[i] = x + y;
}
