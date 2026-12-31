/* SPDX-License-Identifier: MIT */
void expect_reg_spill(unsigned *out, const unsigned *in, unsigned n) {
    for (unsigned i = 0; i < n; i++) {
        unsigned v[320], x = in[i], h = i;
        for (unsigned k = 0; k < 320u; k++) {
            x = (x ^ (x >> 13)) * 0x9E3779B1u + k;
            v[k] = x;
        }
        for (unsigned r = 0; r < 64u; r++)
            for (unsigned k = 0; k < 320u; k++) v[k] = v[k] * 0x01000193u + (v[(k * 7u + 101u) % 320u] ^ r);
        for (unsigned k = 0; k < 320u; k++) h = h * 31u + v[k];
        out[i] = h;
    }
}
