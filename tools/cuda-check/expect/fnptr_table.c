/* SPDX-License-Identifier: MIT */
#define SEED 0x9E3779B1u

static unsigned rotl(unsigned x, unsigned s) {
    s &= 31u;
    return (x << s) | (x >> ((32u - s) & 31u));
}
static unsigned op(unsigned k, unsigned a, unsigned b) {
    return (a ^ (k * SEED)) * (2u * k + 1u) + rotl(b, k);
}
static unsigned jump(unsigned k, unsigned x) {
    switch (k & 15u) {
    case 0: return x + 3u;
    case 1: return x * 5u;
    case 2: return x ^ 0x55555555u;
    case 3: return rotl(x, 7);
    case 4: return x - 11u;
    case 5: return ~x;
    case 6: return x * 13u + 1u;
    case 7: return rotl(x, 19) ^ 1u;
    case 8: return x >> 1;
    case 9: return x << 1;
    case 10: return x * x;
    case 11: return x | 0x10101u;
    case 12: return x & 0xFFFEFFFEu;
    case 13: return x + rotl(x, 9);
    case 14: return x ^ (x >> 16);
    default: return x * 0x01000193u;
    }
}

void expect_fnptr_table(unsigned *out, const unsigned *in, unsigned n) {
    for (unsigned i = 0; i < n; i++) {
        unsigned t = i & 63u, peer = (i & ~63u) + ((t + 1u) & 63u);
        unsigned x = in[i], from = (peer < n ? in[peer] : 0u) & 63u;
        for (int r = 0; r < 6; r++) {
            x = op((x >> 5) & 63u, x, i);
            x = jump(x >> 11, x);
        }
        out[i] = op(from, x, t);
    }
}
