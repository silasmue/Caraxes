/* SPDX-License-Identifier: MIT */
static unsigned level(unsigned x, unsigned depth) {
    unsigned la = 1u + x % 60u, lb = 1u + (x >> 7) % 30u, f = x, h;
    for (unsigned k = 0; k < la; k++) f = (f ^ (x * (k + 1u))) * 0x01000193u;
    h = depth ? level(f, depth - 1u) : 0x811C9DC5u;
    for (unsigned k = 0; k < la; k++) h = (h ^ (x * (k + 1u))) * 0x01000193u;
    for (unsigned k = 0; k < lb; k++) h = (h ^ (x ^ (k * 0x9E3779B1u))) * 0x01000193u;
    return h;
}

void expect_alloca_dynamic(unsigned *out, const unsigned *in, unsigned n) {
    for (unsigned i = 0; i < n; i++) {
        unsigned x = in[i], h = 0;
        for (unsigned r = 0; r < 4; r++) h += level(x + r, (x >> (8u * r)) & 7u);
        out[i] = h;
    }
}
