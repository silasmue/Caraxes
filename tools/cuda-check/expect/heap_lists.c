/* SPDX-License-Identifier: MIT */
void expect_heap_lists(unsigned *out, const unsigned *in, unsigned n) {
    for (unsigned i = 0; i < n; i++) {
        unsigned t = i & 31u, base = i & ~31u, x = in[i], h = x;
        unsigned p = base + ((t + 5u) & 31u), q = base + ((t + 9u) & 31u);
        h += ((p < n ? in[p] : 0u) * 3u) ^ ((q < n ? in[q] : 0u) ^ 0xA5A5A5A5u);
        for (unsigned k = 1u + (x & 7u); k-- > 0u;) {           /* the list is last in, first out */
            unsigned len = 1u + (x >> (k + 3u)) % 40u;
            for (unsigned j = 0; j < len; j++) h = h * 33u + x + k * 1000u + j;
        }
        out[i] = h;
    }
}
