// SPDX-License-Identifier: MIT
// launch: block=128 n=524288
// Float and double arithmetic that IEEE 754 fixes to the last bit, in all four rounding
// modes, with subnormal numbers, infinities and NaN (made one value before the compare).
// Division and square root of doubles are subroutines the JIT adds.
static __device__ __forceinline__ unsigned mix(unsigned x) {
    x ^= x >> 15;
    x *= 0x9E3779B1u;
    x ^= x >> 13;
    return x;
}
static __device__ __forceinline__ unsigned f(unsigned h, float r) {
    return h * 31u + (r != r ? 0x7FFFFFFFu : __float_as_uint(r));
}
static __device__ __forceinline__ unsigned d(unsigned h, double r) {
    unsigned long long b = r != r ? 0x7FFFFFFFFFFFFFFFull : (unsigned long long)__double_as_longlong(r);
    return (h * 31u + (unsigned)b) * 31u + (unsigned)(b >> 32);
}

extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    unsigned i = blockIdx.x * 128u + threadIdx.x;
    if (i >= n) return;
    unsigned u = in[i], v = mix(u + 1u), w = mix(u + 2u), h = i;
    if ((u & 7u) == 0u) v &= 0x807FFFFFu;                       // a subnormal float
    if ((u & 0x38u) == 0u) w = (w & 0x807FFFFFu) | (u & 0x3F800000u);
    float a = __uint_as_float(u), b = __uint_as_float(v), c = __uint_as_float(w);
    h = f(h, __fadd_rn(a, b)); h = f(h, __fadd_rz(a, c)); h = f(h, __fmul_ru(a, b)); h = f(h, __fmul_rd(b, c));
    h = f(h, __fdiv_rn(a, b)); h = f(h, __fdiv_rz(a, c)); h = f(h, __fdiv_ru(b, c)); h = f(h, __fdiv_rd(c, a));
    h = f(h, __fsqrt_rn(a)); h = f(h, __fsqrt_rd(b)); h = f(h, __fmaf_rn(a, b, c)); h = f(h, __fmaf_rz(a, c, b));

    double x = __longlong_as_double((long long)(((unsigned long long)u << 32) | v));
    double y = __longlong_as_double((long long)(((unsigned long long)w << 32) | u));
    if ((u & 15u) == 1u) y = __longlong_as_double((long long)(((unsigned long long)(w & 0x800FFFFFu) << 32) | u));
    double z = (double)a;
    h = d(h, __dadd_rn(x, y)); h = d(h, __dadd_ru(x, z)); h = d(h, __dmul_rz(x, y)); h = d(h, __dmul_rd(y, z));
    h = d(h, __ddiv_rn(x, y)); h = d(h, __ddiv_rz(y, x)); h = d(h, __ddiv_ru(x, z)); h = d(h, __ddiv_rd(z, y));
    h = d(h, __dsqrt_rn(x)); h = d(h, __dsqrt_ru(y)); h = d(h, __fma_rn(x, y, z)); h = d(h, __fma_rd(z, x, y));
    out[i] = f(h, (float)x);
}
