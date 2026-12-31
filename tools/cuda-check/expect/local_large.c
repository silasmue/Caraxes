/* SPDX-License-Identifier: MIT */
void expect_local_large(unsigned *out, const unsigned *in, unsigned n) {
    for (unsigned i = 0; i < n; i++) {
        unsigned a[2048], x = in[i], p = x & 2047u, h = i;
        for (unsigned k = 0; k < 2048; k++) a[k] = x + k * 0x9E3779B1u;
        for (unsigned k = 0; k < 1024; k++) {
            unsigned v = a[p];
            h = (h ^ v) * 0x01000193u;
            a[p] = h;
            p = (v + (h >> 13) + k) & 2047u;
        }
        for (unsigned k = 0; k < 2048; k++) h = h * 5u + a[k];
        out[i] = h;
    }
}
