/* SPDX-License-Identifier: MIT */
/* Operands and results are volatile, so that no operation moves across fesetround(). */
#include <fenv.h>
#include <math.h>
#include <string.h>

static unsigned mix(unsigned x) {
    x ^= x >> 15;
    x *= 0x9E3779B1u;
    x ^= x >> 13;
    return x;
}
static float to_f(unsigned b) { float f; memcpy(&f, &b, sizeof f); return f; }
static double to_d(unsigned hi, unsigned lo) {
    unsigned long long b = ((unsigned long long)hi << 32) | lo;
    double d;
    memcpy(&d, &b, sizeof d);
    return d;
}
static unsigned f(unsigned h, float r) {
    unsigned b;
    memcpy(&b, &r, sizeof b);
    return h * 31u + (r != r ? 0x7FFFFFFFu : b);
}
static unsigned d(unsigned h, double r) {
    unsigned long long b;
    memcpy(&b, &r, sizeof b);
    if (r != r) b = 0x7FFFFFFFFFFFFFFFull;
    return (h * 31u + (unsigned)b) * 31u + (unsigned)(b >> 32);
}
#define F(mode, e) do { volatile float r_; fesetround(mode); r_ = (e); fesetround(FE_TONEAREST); h = f(h, r_); } while (0)
#define D(mode, e) do { volatile double r_; fesetround(mode); r_ = (e); fesetround(FE_TONEAREST); h = d(h, r_); } while (0)

void expect_fp_ieee(unsigned *out, const unsigned *in, unsigned n) {
    for (unsigned i = 0; i < n; i++) {
        unsigned u = in[i], v = mix(u + 1u), w = mix(u + 2u), h = i;
        volatile float a, b, c;
        volatile double x, y, z;
        if ((u & 7u) == 0u) v &= 0x807FFFFFu;
        if ((u & 0x38u) == 0u) w = (w & 0x807FFFFFu) | (u & 0x3F800000u);
        a = to_f(u);
        b = to_f(v);
        c = to_f(w);
        F(FE_TONEAREST, a + b); F(FE_TOWARDZERO, a + c); F(FE_UPWARD, a * b); F(FE_DOWNWARD, b * c);
        F(FE_TONEAREST, a / b); F(FE_TOWARDZERO, a / c); F(FE_UPWARD, b / c); F(FE_DOWNWARD, c / a);
        F(FE_TONEAREST, sqrtf(a)); F(FE_DOWNWARD, sqrtf(b)); F(FE_TONEAREST, fmaf(a, b, c)); F(FE_TOWARDZERO, fmaf(a, c, b));
        x = to_d(u, v);
        y = (u & 15u) == 1u ? to_d(w & 0x800FFFFFu, u) : to_d(w, u);
        z = (double)a;
        D(FE_TONEAREST, x + y); D(FE_UPWARD, x + z); D(FE_TOWARDZERO, x * y); D(FE_DOWNWARD, y * z);
        D(FE_TONEAREST, x / y); D(FE_TOWARDZERO, y / x); D(FE_UPWARD, x / z); D(FE_DOWNWARD, z / y);
        D(FE_TONEAREST, sqrt(x)); D(FE_UPWARD, sqrt(y)); D(FE_TONEAREST, fma(x, y, z)); D(FE_DOWNWARD, fma(z, x, y));
        out[i] = f(h, (float)x);
    }
}
