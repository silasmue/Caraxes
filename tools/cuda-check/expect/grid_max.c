/* SPDX-License-Identifier: MIT */
void expect_grid_max(unsigned *out, const unsigned *in, unsigned n) {
    for (unsigned i = 0; i < n; i++) out[i] = (in[i] ^ i) * 0x9E3779B1u + n + 1u + 1u;
}
