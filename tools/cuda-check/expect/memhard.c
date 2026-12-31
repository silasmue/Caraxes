/* SPDX-License-Identifier: MIT */
void expect_memhard(unsigned *out, const unsigned *in, unsigned n) {
    for (unsigned i = 0; i < n; i++) {
        unsigned lane[512], x = in[i] ^ i;
        for (unsigned k = 0; k < 512u; k++) {
            x = (x ^ (x >> 15)) * 0x9E3779B1u + k;
            lane[k] = x;
        }
        for (unsigned k = 0; k < 1024u; k++) {
            unsigned j = (x >> 7) % 512u;
            x = (x + lane[j]) * 0x01000193u;
            x ^= x >> 11;
            lane[j] = x ^ k;
        }
        for (unsigned k = 0; k < 512u; k++) x = x * 5u + lane[k];
        out[i] = x;
    }
}
