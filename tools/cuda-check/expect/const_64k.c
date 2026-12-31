/* SPDX-License-Identifier: MIT */
static unsigned v(unsigned k) { return (k * 0x9E3779B1u) ^ (k >> 3); }

void expect_const_64k(unsigned *out, const unsigned *in, unsigned n) {
    const unsigned long long wide = 0x0123456789ABCDEFull;
    for (unsigned i = 0; i < n; i++) {
        unsigned x = in[i], h = i;
        for (unsigned k = 0; k < 8; k++) {
            h = h * 33u + v(x % 16380u);
            x = x * 0x01000193u + h;
        }
        h ^= (unsigned)(wide >> (x & 31u)) + 0x1111u * (((x >> 8) & 3u) + 1u);
        out[i] = h + v(0) + v(16379);
    }
}
