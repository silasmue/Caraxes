// SPDX-License-Identifier: MIT
// launch: block=96 n=786432
// Shuffles, votes and matches, for the whole warp and for groups inside a warp that take
// different branches at the same time with different masks.
extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    unsigned i = blockIdx.x * 96u + threadIdx.x, lane = threadIdx.x & 31u;
    unsigned x = i < n ? in[i] : 0u, all = 0xFFFFFFFFu, h = 0;

    h = h * 31u + __shfl_sync(all, x, (lane * 7u + 3u) & 31u);
    h = h * 31u + __shfl_up_sync(all, x, 5u);
    h = h * 31u + __shfl_down_sync(all, x, 9u);
    h = h * 31u + __shfl_xor_sync(all, x, 21u);
    h = h * 31u + __shfl_sync(all, x, (lane + 1u) & 7u, 8);     // inside groups of 8
    h = h * 31u + __ballot_sync(all, (x >> 3) & 1u);
    h = h * 31u + (__all_sync(all, x != 0xFFFFFFFFu) ? 1u : 0u);
    h = h * 31u + (__any_sync(all, (x & 31u) == 0u) ? 1u : 0u);
    h = h * 31u + __match_any_sync(all, x & 7u);
    int same = 0;
    h = h * 31u + __match_all_sync(all, (unsigned long long)(x & 1u) << 40, &same);
    h = h * 31u + (same ? 1u : 0u);

    // Four groups by the low bits of the data, each with its own mask.
    unsigned group = x & 3u, m = __match_any_sync(all, group), size = __popc(m);
    unsigned rank = __popc(m & ((1u << lane) - 1u));
    unsigned next = __fns(m, 0, (int)((rank + 1u) % size) + 1);
    unsigned g;
    if (group == 0u) g = __shfl_sync(m, x, next) + 1u;
    else if (group == 1u) g = __shfl_sync(m, x * 3u, next);
    else if (group == 2u) g = __ballot_sync(m, x & 4u) ^ size;
    else {
        g = 0;
        for (unsigned k = 0; k < size; k++) g += __shfl_sync(m, x ^ k, __fns(m, 0, (int)k + 1));
    }
    __syncwarp();
    h = h * 31u + g;
    if (i < n) out[i] = h;
}
