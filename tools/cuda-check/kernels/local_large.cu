// SPDX-License-Identifier: MIT
// launch: block=64 n=65536
// 8 KiB of local memory per thread as one array: the driver has to enlarge the local
// memory of the whole card (about 300 MB for 36 SMs of 1024 threads, an estimate).
extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    unsigned a[2048];
    unsigned i = blockIdx.x * 64u + threadIdx.x;
    if (i >= n) return;
    unsigned x = in[i];
    for (unsigned k = 0; k < 2048; k++) a[k] = x + k * 0x9E3779B1u;
    unsigned p = x & 2047u, h = i;
    for (unsigned k = 0; k < 1024; k++) {
        unsigned v = a[p];
        h = (h ^ v) * 0x01000193u;
        a[p] = h;
        p = (v + (h >> 13) + k) & 2047u;
    }
    for (unsigned k = 0; k < 2048; k++) h = h * 5u + a[k];
    out[i] = h;
}
