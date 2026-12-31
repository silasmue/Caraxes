/* SPDX-License-Identifier: MIT */
static unsigned eval(unsigned kind, unsigned id, unsigned x) {
    switch (kind) {
    case 0: return x + id * 7u;
    case 1: return x * (2u * id + 1u);
    case 2: return ((x ^ (id * 3u)) + 0x1234567u) ^ id;
    default: return x * 9u + id + 5u - id;
    }
}

void expect_virtual_dispatch(unsigned *out, const unsigned *in, unsigned n) {
    for (unsigned i = 0; i < n; i++) {
        unsigned t = i & 63u, x = in[i], y = x;
        for (unsigned r = 0; r < 4; r++) {
            unsigned j = (i & ~63u) + ((t + 17u * r + 1u) & 63u), o = j < n ? in[j] : 0u;
            y = eval((x >> 2) & 3u, (x >> 16) & 255u, y);
            y = eval(o & 3u, o >> 24, y);
        }
        out[i] = y ^ ((y ^ ((x & 1023u) * 3u)) + 0x1234567u);
    }
}
