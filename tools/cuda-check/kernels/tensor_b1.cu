// SPDX-License-Identifier: MIT
// launch: block=64 n=262144
// Tensor cores with 1-bit and 4-bit integers (8x8x128 and 8x8x32), which the
// usual programs do not use: XOR with a bit count, signed and unsigned 4-bit.
#include <mma.h>
using namespace nvcuda;
namespace x8 = nvcuda::wmma::experimental;

extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    __shared__ __align__(16) unsigned a[32], b[32];
    __shared__ __align__(16) int bits[2][64], fours[2][64];
    unsigned t = threadIdx.x, i = blockIdx.x * 64u + t, w = t / 32u;
    unsigned x = i < n ? in[i] : 0u;
    if (t < 32u) a[t] = x; else b[t - 32u] = x;
    __syncthreads();
    {
        wmma::fragment<wmma::matrix_a, 8, 8, 128, x8::precision::b1, wmma::row_major> fa;
        wmma::fragment<wmma::matrix_b, 8, 8, 128, x8::precision::b1, wmma::col_major> fb;
        wmma::fragment<wmma::accumulator, 8, 8, 128, int> acc;
        wmma::fill_fragment(acc, 5);
        wmma::load_matrix_sync(fa, (const x8::precision::b1 *)(w ? b : a), 128);
        wmma::load_matrix_sync(fb, (const x8::precision::b1 *)(w ? a : b), 128);
        wmma::bmma_sync(acc, fa, fb, acc, x8::bmmaBitOpXOR);
        wmma::store_matrix_sync(bits[w], acc, 8, wmma::mem_row_major);
    }
    if (w == 0u) {
        wmma::fragment<wmma::matrix_a, 8, 8, 32, x8::precision::s4, wmma::row_major> fa;
        wmma::fragment<wmma::matrix_b, 8, 8, 32, x8::precision::s4, wmma::col_major> fb;
        wmma::fragment<wmma::accumulator, 8, 8, 32, int> acc;
        wmma::fill_fragment(acc, 0);
        wmma::load_matrix_sync(fa, (const x8::precision::s4 *)a, 32);
        wmma::load_matrix_sync(fb, (const x8::precision::s4 *)b, 32);
        wmma::mma_sync(acc, fa, fb, acc);
        wmma::store_matrix_sync(fours[0], acc, 8, wmma::mem_row_major);
    } else {
        wmma::fragment<wmma::matrix_a, 8, 8, 32, x8::precision::u4, wmma::row_major> fa;
        wmma::fragment<wmma::matrix_b, 8, 8, 32, x8::precision::u4, wmma::col_major> fb;
        wmma::fragment<wmma::accumulator, 8, 8, 32, int> acc;
        wmma::fill_fragment(acc, 0);
        wmma::load_matrix_sync(fa, (const x8::precision::u4 *)b, 32);
        wmma::load_matrix_sync(fb, (const x8::precision::u4 *)a, 32);
        wmma::mma_sync(acc, fa, fb, acc);
        wmma::store_matrix_sync(fours[1], acc, 8, wmma::mem_row_major);
    }
    __syncthreads();
    if (i < n) out[i] = (((unsigned)bits[0][t] * 1000u + (unsigned)bits[1][t]) * 1000u) ^
                        ((unsigned)fours[0][t] * 0x01000193u + (unsigned)fours[1][t]);
}
