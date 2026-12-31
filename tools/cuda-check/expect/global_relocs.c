/* SPDX-License-Identifier: MIT */
struct node {
    unsigned v;
    int next, skip;
};
/* The graph of the kernel's module by index: 0-3 n0 to n3, 4-7 more, 8-9 last. */
static const struct node nodes[10] = {{0x11u, -1, -1}, {0x22u, 0, -1}, {0x33u, 1, 0}, {0x44u, 2, 1},
                                      {0x55u, 3, 2},   {0x66u, 2, 3},  {0x77u, 3, 0}, {0x88u, 1, 3},
                                      {0x99u, 7, 5},   {0xAAu, 4, 6}};
static const unsigned rows[4][4] = {{5u, 7u, 9u, 11u}, {2u, 3u, 5u, 7u}, {11u, 13u, 17u, 19u}, {1u, 3u, 5u, 7u}};
static const char *const words[4] = {"turing", "relocation", "gsp", "channel"};

void expect_global_relocs(unsigned *out, const unsigned *in, unsigned n) {
    for (unsigned i = 0; i < n; i++) {
        unsigned x = in[i], h = x;
        for (unsigned r = 0; r < 4; r++) {
            unsigned path = x >> (6u * r);
            int p = 8 + (int)(path & 1u);
            while (p >= 0) {
                h = h * 31u + nodes[p].v;
                path >>= 1;
                p = (path & 1u) ? nodes[p].next : nodes[p].skip;
            }
        }
        h ^= rows[x & 3u][(x >> 2) & 3u] * 0x01000193u;
        for (const char *c = words[(x >> 4) & 3u]; *c; c++) h = (h ^ (unsigned)*c) * 0x01000193u;
        out[i] = h;
    }
}
