/* SPDX-License-Identifier: MIT */
static unsigned odd(unsigned x, unsigned depth);

static unsigned even(unsigned x, unsigned depth) {
    unsigned keep[8], r;
    for (unsigned k = 0; k < 8; k++) keep[k] = x * (2u * k + 1u) + depth;
    r = depth ? odd(x ^ keep[x & 7u], depth - 1u) : x;
    for (unsigned k = 0; k < 8; k++) r = r * 31u + keep[(r + k) & 7u];
    return r;
}
static unsigned odd(unsigned x, unsigned depth) {
    unsigned keep[6], r;
    for (unsigned k = 0; k < 6; k++) keep[k] = (x >> k) ^ (depth * 0x01010101u);
    r = depth ? even(x + keep[x % 6u], depth - 1u) : ~x;
    for (unsigned k = 0; k < 6; k++) r = (r ^ keep[(r + k) % 6u]) * 0x01000193u;
    return r;
}
static unsigned tree(unsigned x, unsigned depth) {
    unsigned a, b;
    if (depth == 0u) return x * 0x9E3779B1u;
    a = tree(x + 1u, depth - 1u);
    b = tree(x ^ a, depth - 1u);
    return a - b * 3u;
}

void expect_recursion_stack(unsigned *out, const unsigned *in, unsigned n) {
    for (unsigned i = 0; i < n; i++) {
        unsigned x = in[i];
        out[i] = even(x, x % 121u) ^ tree(x, (x >> 8) % 7u);
    }
}
