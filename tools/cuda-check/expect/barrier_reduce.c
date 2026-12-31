/* SPDX-License-Identifier: MIT */
void expect_barrier_reduce(unsigned *out, const unsigned *in, unsigned n) {
    for (unsigned base = 0; base < n; base += 1000u) {
        unsigned h[1000], s[1000], left = 0, odd = 0;
        for (unsigned t = 0; t < 1000u; t++) h[t] = base + t < n ? in[base + t] : 0u;
        for (unsigned r = 0; r < 6; r++) {
            unsigned count = 0, all = 1, any = 0;
            for (unsigned t = 0; t < 1000u; t++) count += (h[t] >> r) & 1u;
            for (unsigned t = 0; t < 1000u; t++) {
                h[t] += count * 0x10001u;
                if ((h[t] & 0xFFFFu) == r) all = 0;
            }
            for (unsigned t = 0; t < 1000u; t++) {
                if (all) h[t] ^= 0x100u;
                if ((h[t] & 0x3FFu) == r) any = 1;
            }
            for (unsigned t = 0; t < 1000u; t++) {
                if (any) h[t] ^= 0x200u;
                s[(t * 7u + r) % 1000u] = h[t];
            }
            for (unsigned t = 0; t < 1000u; t++) h[t] = h[t] * 31u + s[(t + 499u) % 1000u];
        }
        for (unsigned t = 0; t < 1000u && base + t < n; t++) {
            if (in[base + t] % 3u == 0u) continue;
            left++;
            odd += h[t] & 1u;
        }
        for (unsigned t = 0; t < 1000u && base + t < n; t++)
            out[base + t] = in[base + t] % 3u == 0u ? h[t] : (h[t] + left) ^ odd;
    }
}
