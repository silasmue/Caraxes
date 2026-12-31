// SPDX-License-Identifier: MIT
// launch: block=1024 n=1048576
// The largest block (1024 threads) with the largest static shared memory (48 KiB).
extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    __shared__ unsigned s[12288];
    unsigned t = threadIdx.x, i = blockIdx.x * 1024u + t;
    unsigned x = i < n ? in[i] : 0u;
    for (unsigned k = 0; k < 12; k++) s[t + 1024u * k] = (x ^ (k * 0x9E3779B1u)) * (2u * t + 1u);
    __syncthreads();
    unsigned h = 0;
    for (unsigned k = 0; k < 24; k++) h = h * 31u + s[(t * 12u + k * 1021u) % 12288u];
    __syncthreads();
    // Write back in another order, so that both halves of the memory are written twice.
    s[12287u - t] = h;
    __syncthreads();
    h ^= s[11264u + ((t * 7u) & 1023u)];
    if (i < n) out[i] = h;
}
