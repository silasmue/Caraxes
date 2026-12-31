// SPDX-License-Identifier: MIT
// launch: block=128 n=262144
// Module-global data that holds addresses of other module-global data: linked nodes,
// arrays of pointers, strings, a pointer into the middle of an array. The loader has to
// patch every one of them with the address the module got.
struct Node {
    unsigned v;
    const Node *next, *skip;
};
__device__ const unsigned odds[6] = {1u, 3u, 5u, 7u, 9u, 11u};
__device__ const unsigned primes[8] = {2u, 3u, 5u, 7u, 11u, 13u, 17u, 19u};
// A graph without cycles: nvcc takes no cycle in initial values.
__device__ const Node n0 = {0x11u, 0, 0}, n1 = {0x22u, &n0, 0}, n2 = {0x33u, &n1, &n0}, n3 = {0x44u, &n2, &n1};
__device__ const Node more[4] = {{0x55u, &n3, &n2}, {0x66u, &n2, &n3}, {0x77u, &n3, &n0}, {0x88u, &n1, &n3}};
__device__ const Node last[2] = {{0x99u, &more[3], &more[1]}, {0xAAu, &more[0], &more[2]}};
__device__ const unsigned *const rows[4] = {&odds[2], primes, &primes[4], odds};
__device__ const char *const words[4] = {"turing", "relocation", "gsp", "channel"};
struct Head {
    const Node *start;
    const unsigned *const *row;
    const char *const *word;
};
__device__ const Head head = {last, rows, words};

extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    unsigned i = blockIdx.x * 128u + threadIdx.x;
    if (i >= n) return;
    unsigned x = in[i], h = x;
    for (unsigned r = 0; r < 4; r++) {
        unsigned path = x >> (6u * r);
        for (const Node *p = &head.start[path & 1u]; p; p = (path & 1u) ? p->next : p->skip) {
            h = h * 31u + p->v;
            path >>= 1;
        }
    }
    h ^= head.row[x & 3u][(x >> 2) & 3u] * 0x01000193u;
    for (const char *c = head.word[(x >> 4) & 3u]; *c; c++) h = (h ^ (unsigned)*c) * 0x01000193u;
    out[i] = h;
}
