/* SPDX-License-Identifier: MIT */
static unsigned word(const unsigned *in, unsigned n, unsigned base, unsigned at) {
    unsigned t = at & 1023u, k = at >> 10, i = base + t;
    return ((i < n ? in[i] : 0u) ^ (k * 0x9E3779B1u)) * (2u * t + 1u);
}

void expect_shared_max(unsigned *out, const unsigned *in, unsigned n) {
    unsigned h[1024];
    for (unsigned base = 0; base < n; base += 1024u) {
        for (unsigned t = 0; t < 1024u; t++) {
            h[t] = 0;
            for (unsigned k = 0; k < 24; k++) h[t] = h[t] * 31u + word(in, n, base, (t * 12u + k * 1021u) % 12288u);
        }
        for (unsigned t = 0; t < 1024u && base + t < n; t++) {
            /* word 12287 - u holds the h of thread u */
            out[base + t] = h[t] ^ h[1023u - ((t * 7u) & 1023u)];
        }
    }
}
