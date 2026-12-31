/* SPDX-License-Identifier: MIT */
void expect_printf_count(unsigned *out, const unsigned *in, unsigned n) {
    for (unsigned i = 0; i < n; i++) out[i] = (in[i] ^ i) + (i % 1024u == 0u ? 6u * 0x10000u + 1u : 0u);
}
