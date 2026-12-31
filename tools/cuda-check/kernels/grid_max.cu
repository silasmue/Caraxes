// SPDX-License-Identifier: MIT
// launch: block=1 n=4194304
// Four million blocks of one thread: work distribution instead of work.
extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    unsigned i = blockIdx.x;
    if (i < n) out[i] = (in[i] ^ i) * 0x9E3779B1u + gridDim.x + blockDim.x + __popc(__activemask());
}
