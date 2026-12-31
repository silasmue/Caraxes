/* SPDX-License-Identifier: MIT */
void expect_warp_ops(unsigned *out, const unsigned *in, unsigned n) {
    /* Blocks of 96 are whole warps: the warp starts at a multiple of 32. */
    for (unsigned base = 0; base < n; base += 32u) {
        unsigned v[32], bits = 0, all = 1, any = 0, same = 1;
        for (unsigned l = 0; l < 32u; l++) {
            v[l] = base + l < n ? in[base + l] : 0u;
            bits |= ((v[l] >> 3) & 1u) << l;
            if (v[l] == 0xFFFFFFFFu) all = 0;
            if ((v[l] & 31u) == 0u) any = 1;
            if ((v[l] & 1u) != (v[0] & 1u)) same = 0;
        }
        for (unsigned l = 0; l < 32u && base + l < n; l++) {
            unsigned x = v[l], h = 0, eq = 0, group = x & 3u, size = 0, rank = 0, member[32], g;
            for (unsigned k = 0; k < 32u; k++) {
                if ((v[k] & 7u) == (x & 7u)) eq |= 1u << k;
                if ((v[k] & 3u) == group) {
                    if (k == l) rank = size;
                    member[size++] = k;
                }
            }
            h = h * 31u + v[(l * 7u + 3u) & 31u];
            h = h * 31u + v[l >= 5u ? l - 5u : l];
            h = h * 31u + v[l + 9u < 32u ? l + 9u : l];
            h = h * 31u + v[l ^ 21u];
            h = h * 31u + v[(l & 24u) + ((l + 1u) & 7u)];
            h = h * 31u + bits;
            h = h * 31u + all;
            h = h * 31u + any;
            h = h * 31u + eq;
            h = h * 31u + (same ? 0xFFFFFFFFu : 0u);
            h = h * 31u + same;
            if (group == 0u) g = v[member[(rank + 1u) % size]] + 1u;
            else if (group == 1u) g = v[member[(rank + 1u) % size]] * 3u;
            else if (group == 2u) {
                g = 0;
                for (unsigned k = 0; k < size; k++) g |= ((v[member[k]] >> 2) & 1u) << member[k];
                g ^= size;
            } else {
                g = 0;
                for (unsigned k = 0; k < size; k++) g += v[member[k]] ^ k;
            }
            out[base + l] = h * 31u + g;
        }
    }
}
