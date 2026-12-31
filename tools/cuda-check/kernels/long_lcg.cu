// SPDX-License-Identifier: MIT
// launch: block=64 n=16384
// 2^26 dependent steps per thread: a kernel much longer than a time slice (a few tenths
// of a second, an estimate), so the desktop and other contexts have to preempt it in the
// middle. The expected value comes from a closed form, whatever the clock.
extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    unsigned i = blockIdx.x * 64u + threadIdx.x;
    if (i >= n) return;
    unsigned x = in[i], c = 2u * i + 1u;
    for (unsigned k = 0; k < (1u << 26); k++) x = x * 0x915F77F5u + c;
    out[i] = x;
}
