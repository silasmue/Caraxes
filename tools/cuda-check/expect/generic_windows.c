/* SPDX-License-Identifier: MIT */
void expect_generic_windows(unsigned *out, const unsigned *in, unsigned n) {
    for (unsigned i = 0; i < n; i++) {
        unsigned x = in[i], kind = x % 3u, w0, w1, h, sum = 0;
        unsigned long long q;
        if (kind == 2u && i >= 65536u) kind = 1u;
        w0 = x ^ 0x5A0000u;                                     /* byte 2, little endian */
        w1 = x * 3u;
        q = (((unsigned long long)x << 32) | w1) + w0;
        h = (w0 ^ w1 ^ (unsigned)q ^ ((unsigned)(q >> 32) * 7u)) * 8u + (kind == 0u ? 2u : kind == 1u ? 1u : 4u);
        if (kind != 0u) {
            for (unsigned k = 1; k <= 4; k++) {
                h = h * 31u + sum;
                sum += x + k;
            }
        }
        out[i] = h + sum;
    }
}
