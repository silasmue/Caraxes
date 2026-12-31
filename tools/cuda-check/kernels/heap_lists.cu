// SPDX-License-Identifier: MIT
// launch: block=32 n=16384 heap=67108864
// malloc and free in the kernel: a linked list per thread with nodes of many sizes, and
// a block of memory that one thread allocates, all threads use and another thread frees.
// A NULL from malloc gives 0xBAD00001 in the word it belongs to.
struct Node {
    Node *next;
    unsigned len;
    unsigned data[1];
};

extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    __shared__ unsigned *common;
    unsigned t = threadIdx.x, i = blockIdx.x * 32u + t;
    unsigned x = i < n ? in[i] : 0u, h = x;
    bool bad = false;

    Node *head = 0;
    unsigned count = 1u + (x & 7u);
    for (unsigned k = 0; k < count; k++) {
        unsigned len = 1u + (x >> (k + 3u)) % 40u;
        Node *p = (Node *)malloc(sizeof(Node) + len * sizeof(unsigned));
        if (!p) { bad = true; break; }
        p->len = len;
        p->next = head;
        for (unsigned j = 0; j < len; j++) p->data[j] = x + k * 1000u + j;
        head = p;
    }
    if (t == 0) common = (unsigned *)malloc(64u * sizeof(unsigned));
    __syncthreads();
    unsigned *c = common;
    if (c) {
        c[t] = x * 3u;
        c[32u + t] = x ^ 0xA5A5A5A5u;
    }
    __syncthreads();
    if (c) h += c[(t + 5u) & 31u] ^ c[32u + ((t + 9u) & 31u)];
    else bad = true;
    __syncthreads();
    if (t == 31u) free(c);

    while (head) {
        Node *p = head;
        for (unsigned j = 0; j < p->len; j++) h = h * 33u + p->data[j];
        head = p->next;
        free(p);
    }
    if (i < n) out[i] = bad ? 0xBAD00001u : h;
}
