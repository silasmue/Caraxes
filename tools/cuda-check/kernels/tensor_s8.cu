// SPDX-License-Identifier: MIT
// launch: block=256 n=262144
// Tensor cores with 8-bit integers: each of the 8 warps multiplies two 16x16 matrices,
// signed by signed and unsigned by unsigned, the block adds the products up.
#include <mma.h>
using namespace nvcuda;

extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    __shared__ __align__(16) unsigned a[8][64], b[8][64];
    __shared__ __align__(16) int c[8][256];
    unsigned t = threadIdx.x, i = blockIdx.x * 256u + t, w = t / 32u;
    unsigned x = i < n ? in[i] : 0u;
    a[t / 64u][t & 63u] = x;                             // 256 words fill four matrices,
    a[4u + t / 64u][t & 63u] = x * 0x9E3779B1u;          // the others are derived
    b[t / 64u][63u - (t & 63u)] = x ^ 0x5A5A5A5Au;
    b[4u + t / 64u][t & 63u] = x * 0x01000193u;
    __syncthreads();

    wmma::fragment<wmma::accumulator, 16, 16, 16, int> acc;
    wmma::fill_fragment(acc, (int)w);
    {
        wmma::fragment<wmma::matrix_a, 16, 16, 16, signed char, wmma::row_major> fa;
        wmma::fragment<wmma::matrix_b, 16, 16, 16, signed char, wmma::col_major> fb;
        wmma::load_matrix_sync(fa, (const signed char *)a[w], 16);
        wmma::load_matrix_sync(fb, (const signed char *)b[w], 16);
        wmma::mma_sync(acc, fa, fb, acc);
    }
    {
        wmma::fragment<wmma::matrix_a, 16, 16, 16, unsigned char, wmma::col_major> fa;
        wmma::fragment<wmma::matrix_b, 16, 16, 16, unsigned char, wmma::row_major> fb;
        wmma::load_matrix_sync(fa, (const unsigned char *)b[w], 16);
        wmma::load_matrix_sync(fb, (const unsigned char *)a[w], 16);
        wmma::mma_sync(acc, fa, fb, acc);
    }
    wmma::store_matrix_sync(c[w], acc, 16, wmma::mem_row_major);
    __syncthreads();
    unsigned sum = 0;
    for (unsigned k = 0; k < 8; k++) sum = sum * 3u + (unsigned)c[k][t];
    if (i < n) out[i] = sum;
}
