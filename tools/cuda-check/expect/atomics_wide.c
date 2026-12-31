/* SPDX-License-Identifier: MIT */
#include <string.h>

static unsigned mix(unsigned x) {
    x ^= x >> 15;
    x *= 0x9E3779B1u;
    x ^= x >> 13;
    return x;
}

void expect_atomics_wide(unsigned *out, const unsigned *in, unsigned n) {
    const unsigned long long top = 1ull << 63;
    unsigned pairs = n / 2u;
    memset(out, 0, n * sizeof *out);
    if (n & 1u) out[n - 1u] = in[n - 1u] ^ 0xC3C3C3C3u;
    for (unsigned i = 0; i < n && pairs; i++) {
        for (unsigned r = 0; r < 3; r++) {
            unsigned j = (unsigned)((i * 3ull + r * 10007ull) % pairs), x = in[i];
            unsigned long long v = ((unsigned long long)mix(x + r) << 32) | mix(x ^ (r + 9u)), a;
            memcpy(&a, &out[2u * j], sizeof a);
            switch (j & 7u) {
            case 0: a += v; break;
            case 1: a ^= v; break;
            case 2: a |= v & 0x0101010101010101ull; break;
            case 3: if (v > a) a = v; break;
            case 4: if ((v ^ top) < (a ^ top)) a = v; break;    /* signed */
            case 5: {
                double d;
                memcpy(&d, &a, sizeof d);
                d += (double)(v & 0xFFFFFu);
                memcpy(&a, &d, sizeof d);
                break;
            }
            case 6: {
                float f[2];
                memcpy(f, &a, sizeof f);
                f[0] += (float)(v & 255u);
                f[1] += (float)((v >> 8) & 255u);
                memcpy(&a, f, sizeof f);
                break;
            }
            default:
                if (j & 8u) {
                    a += v * v;
                } else {
                    unsigned long long s = 0;
                    for (unsigned k = 0; k < 64u; k += 16u) s |= (((a >> k) + (v >> k)) & 0xFFFFull) << k;
                    a = s;
                }
            }
            memcpy(&out[2u * j], &a, sizeof a);
        }
    }
}
