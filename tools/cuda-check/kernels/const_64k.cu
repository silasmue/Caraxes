// SPDX-License-Identifier: MIT
// launch: block=256 n=1048576
// 65,536 bytes of __constant__ memory, the whole user constant bank, filled at compile
// time and read with indices that differ between the threads of a warp.
struct Table {
    unsigned v[16380];
    unsigned long long wide;
    unsigned short half[4];
    constexpr __host__ __device__ Table() : v(), wide(0x0123456789ABCDEFull), half() {
        for (unsigned k = 0; k < 16380; k++) v[k] = (k * 0x9E3779B1u) ^ (k >> 3);
        for (unsigned k = 0; k < 4; k++) half[k] = (unsigned short)(0x1111u * (k + 1u));
    }
};
static_assert(sizeof(Table) == 65536, "fills the bank");
__constant__ Table tab = Table();

extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    unsigned i = blockIdx.x * 256u + threadIdx.x;
    if (i >= n) return;
    unsigned x = in[i], h = i;
    for (unsigned k = 0; k < 8; k++) {
        h = h * 33u + tab.v[x % 16380u];
        x = x * 0x01000193u + h;
    }
    h ^= (unsigned)(tab.wide >> (x & 31u)) + tab.half[(x >> 8) & 3u];
    out[i] = h + tab.v[0] + tab.v[16379];
}
