// SPDX-License-Identifier: MIT
// launch: block=64 n=32768
// 64 MiB of module-global memory without an initial value (the loader allocates it) and
// a memory-hard walk like scrypt's: each thread fills 512 words, then reads and rewrites
// them in an order that depends on the data. Neighbouring words are 128 KiB apart, so
// nearly every access needs another page-table entry.
#define LANES 32768u
#define WORDS 512u
__device__ unsigned lanes[WORDS][LANES];

extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    unsigned i = blockIdx.x * 64u + threadIdx.x;
    if (i >= n) return;
    unsigned x = in[i] ^ i;
    for (unsigned k = 0; k < WORDS; k++) {
        x = (x ^ (x >> 15)) * 0x9E3779B1u + k;
        lanes[k][i] = x;
    }
    for (unsigned k = 0; k < 2u * WORDS; k++) {
        unsigned j = (x >> 7) % WORDS;
        x = (x + lanes[j][i]) * 0x01000193u;
        x ^= x >> 11;
        lanes[j][i] = x ^ k;
    }
    for (unsigned k = 0; k < WORDS; k++) x = x * 5u + lanes[k][i];
    out[i] = x;
}
