/* SPDX-License-Identifier: MIT */
void expect_long_lcg(unsigned *out, const unsigned *in, unsigned n) {
    /* 26 doublings of x -> m x + a c: m^(2^26) and 1 + m + ... + m^(2^26 - 1) */
    unsigned m = 0x915F77F5u, a = 1u;
    for (int k = 0; k < 26; k++) {
        a *= m + 1u;
        m *= m;
    }
    for (unsigned i = 0; i < n; i++) out[i] = m * in[i] + a * (2u * i + 1u);
}
