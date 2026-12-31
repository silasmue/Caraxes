/* SPDX-License-Identifier: MIT */
void expect_big_code(unsigned *out, const unsigned *in, unsigned n) {
    for (unsigned i = 0; i < n; i++) {
        unsigned x = in[i], y = i;
        for (unsigned k = 0; k < 2048u; k++) {
            x = (x ^ (y >> (1u + k % 13u))) * (k * 0x9E3779B0u + 0x85A5u + 2u * k);
            y = (y + (x ^ (k * 0x01000193u))) ^ (x << (1u + k % 11u));
        }
        out[i] = x + y;
    }
}
