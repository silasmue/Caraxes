// SPDX-License-Identifier: MIT
// launch: block=1000 n=500000
// A block that is no multiple of the warp size (1000 threads, the last warp has 8), the
// counting barriers, and threads that leave the kernel while the others go on to use
// barriers: exited threads must no longer count.
extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    __shared__ unsigned s[1000];
    unsigned t = threadIdx.x, i = blockIdx.x * 1000u + t;
    unsigned x = i < n ? in[i] : 0u, h = x;
    for (unsigned r = 0; r < 6; r++) {
        h += (unsigned)__syncthreads_count((int)((h >> r) & 1u)) * 0x10001u;
        h ^= __syncthreads_and((h & 0xFFFFu) != r) ? 0x100u : 0u;
        h ^= __syncthreads_or((h & 0x3FFu) == r) ? 0x200u : 0u;
        s[(t * 7u + r) % 1000u] = h;
        __syncthreads();
        h = h * 31u + s[(t + 499u) % 1000u];
        __syncthreads();
    }
    if (x % 3u == 0u) {
        if (i < n) out[i] = h;
        return;
    }
    unsigned left = (unsigned)__syncthreads_count(1);
    s[t] = h + left;
    __syncthreads();
    out[i] = s[t] ^ (unsigned)__syncthreads_count((int)(h & 1u));   // here i < n: x is not 0
}
