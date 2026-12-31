/* SPDX-License-Identifier: MIT */
static int s8(unsigned word, unsigned byte) {
    int v = (int)((word >> (8u * (byte & 3u))) & 255u);
    return v > 127 ? v - 256 : v;
}
static int u8(unsigned word, unsigned byte) { return (int)((word >> (8u * (byte & 3u))) & 255u); }

void expect_tensor_s8(unsigned *out, const unsigned *in, unsigned n) {
    for (unsigned base = 0; base < n; base += 256u) {
        unsigned a[8][64], b[8][64], sum[256] = {0};
        for (unsigned t = 0; t < 256u; t++) {
            unsigned x = base + t < n ? in[base + t] : 0u, m = t >> 6, k = t & 63u;
            a[m][k] = x;
            a[m + 4u][k] = x * 0x9E3779B1u;
            b[m][63u - k] = x ^ 0x5A5A5A5Au;
            b[m + 4u][k] = x * 0x01000193u;
        }
        for (unsigned w = 0; w < 8u; w++) {
            for (unsigned r = 0; r < 16u; r++) {
                for (unsigned c = 0; c < 16u; c++) {
                    int acc = (int)w;
                    for (unsigned k = 0; k < 16u; k++) {
                        unsigned p = r * 16u + k, q = c * 16u + k;   /* row major, column major */
                        acc += s8(a[w][p >> 2], p) * s8(b[w][q >> 2], q);
                        p = k * 16u + r;                             /* column major, row major */
                        q = k * 16u + c;
                        acc += u8(b[w][p >> 2], p) * u8(a[w][q >> 2], q);
                    }
                    sum[r * 16u + c] = sum[r * 16u + c] * 3u + (unsigned)acc;
                }
            }
        }
        for (unsigned t = 0; t < 256u && base + t < n; t++) out[base + t] = sum[t];
    }
}
