/* SPDX-License-Identifier: MIT */
#include <string.h>

static unsigned mix(unsigned x) {
    x ^= x >> 15;
    x *= 0x9E3779B1u;
    x ^= x >> 13;
    return x;
}

void expect_atomics_32(unsigned *out, const unsigned *in, unsigned n) {
    memset(out, 0, n * sizeof *out);
    for (unsigned base = 0; base < n; base += 128u) {
        unsigned a = 0xFFFFFFFFu, lo = 0xFFFFFFFFu, hi = 0, sum = 0, inc = 7, dec = 0, cas = 0, w;
        for (unsigned t = 0; t < 128u; t++) {
            unsigned x = base + t < n ? in[base + t] : 0u, m = mix(x);
            a &= m | mix(x + 1u) | mix(x + 2u) | 0x80000001u;
            if (m < lo) lo = m;
            if (m > hi) hi = m;
            sum += mix(x + 3u);
            inc = inc >= 100u ? 0u : inc + 1u;
            dec = dec == 0u || dec > 50u ? 50u : dec - 1u;
            cas += x * x;
        }
        w = a ^ lo ^ hi ^ sum ^ (inc << 8) ^ (dec << 16) ^ cas;
        for (unsigned i = base; i < base + 128u && i < n; i++) {
            for (unsigned r = 0; r < 4; r++) {
                unsigned j = (unsigned)((i * 5ull + r * 40961ull) % n), v = mix((in[i] + r) ^ w);
                switch (j & 7u) {
                case 0: out[j] += v; break;
                case 1: out[j] -= v; break;
                case 2: out[j] |= v & (0x11111111u << (r & 3u)); break;
                case 3: out[j] ^= v; break;
                case 4: if (v > out[j]) out[j] = v; break;
                case 5: if ((v ^ 0x80000000u) < (out[j] ^ 0x80000000u)) out[j] = v; break;   /* signed */
                case 6: out[j] += 1u; break;
                default: out[j] += v * v; break;
                }
            }
        }
    }
}
