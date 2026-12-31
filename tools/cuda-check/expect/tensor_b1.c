/* SPDX-License-Identifier: MIT */
static unsigned ones(unsigned x) {
    unsigned c = 0;
    for (; x; x &= x - 1u) c++;
    return c;
}

void expect_tensor_b1(unsigned *out, const unsigned *in, unsigned n) {
    for (unsigned base = 0; base < n; base += 64u) {
        unsigned a[32], b[32];
        for (unsigned t = 0; t < 32u; t++) {
            a[t] = base + t < n ? in[base + t] : 0u;
            b[t] = base + 32u + t < n ? in[base + 32u + t] : 0u;
        }
        for (unsigned t = 0; t < 64u && base + t < n; t++) {
            const unsigned *ar = &a[(t >> 3) * 4u], *ac = &a[(t & 7u) * 4u];
            const unsigned *br = &b[(t >> 3) * 4u], *bc = &b[(t & 7u) * 4u];
            unsigned x0 = 5, x1 = 5, u = 0;
            int s = 0;
            for (unsigned k = 0; k < 4u; k++) {
                x0 += ones(ar[k] ^ bc[k]);
                x1 += ones(br[k] ^ ac[k]);
            }
            for (unsigned k = 0; k < 32u; k++) {
                unsigned sh = 4u * (k & 7u), w = k >> 3;
                int p = (int)((ar[w] >> sh) & 15u), q = (int)((bc[w] >> sh) & 15u);
                s += (p > 7 ? p - 16 : p) * (q > 7 ? q - 16 : q);
                u += ((br[w] >> sh) & 15u) * ((ac[w] >> sh) & 15u);
            }
            out[base + t] = ((x0 * 1000u + x1) * 1000u) ^ ((unsigned)s * 0x01000193u + u);
        }
    }
}
