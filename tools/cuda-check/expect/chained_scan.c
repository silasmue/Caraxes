/* SPDX-License-Identifier: MIT */
void expect_chained_scan(unsigned *out, const unsigned *in, unsigned n) {
    unsigned sum = 0;
    for (unsigned i = 0; i < n; i++) out[i] = sum += in[i];
}
