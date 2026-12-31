/* SPDX-License-Identifier: MIT */
void expect_warp_handshake(unsigned *out, const unsigned *in, unsigned n) {
    for (unsigned base = 0; base < n; base += 32u) {
        unsigned h[32], sum = 0;
        for (unsigned t = 0; t < 32u; t++) {
            h[t] = base + t < n ? in[base + t] : 0u;
            sum += h[t] | 1u;
        }
        for (unsigned t = 0; t < 32u; t += 2u) {
            for (unsigned r = 0; r < 8u; r++) {
                h[t + 1u] = (h[t + 1u] ^ h[t]) * 0x01000193u;
                h[t] = h[t + 1u] * 3u + r;
            }
        }
        for (unsigned t = 0; t < 32u && base + t < n; t++) out[base + t] = h[t] + sum * 32u;
    }
}
