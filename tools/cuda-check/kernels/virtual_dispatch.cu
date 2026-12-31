// SPDX-License-Identifier: MIT
// launch: block=64 n=262144
// Virtual calls: vtables in the module's data, objects built in local and in shared
// memory, a second base class (this-pointer thunks) and a virtual base.
#include <new>

struct Root {
    unsigned id;
    __device__ Root(unsigned i) : id(i) {}
    __device__ virtual ~Root() {}
    __device__ virtual unsigned eval(unsigned x) const = 0;
};
struct Extra {
    unsigned e;
    __device__ Extra(unsigned v) : e(v) {}
    __device__ virtual unsigned twist(unsigned x) const { return x + e; }
};
struct Add : Root {
    __device__ Add(unsigned i) : Root(i) {}
    __device__ unsigned eval(unsigned x) const override { return x + id * 7u; }
};
struct Mul : Root {
    __device__ Mul(unsigned i) : Root(i) {}
    __device__ unsigned eval(unsigned x) const override { return x * (2u * id + 1u); }
};
struct Both : Root, Extra {
    __device__ Both(unsigned i) : Root(i), Extra(i * 3u) {}
    __device__ unsigned eval(unsigned x) const override { return twist(x) ^ id; }
    __device__ unsigned twist(unsigned x) const override { return (x ^ e) + 0x1234567u; }
};
struct Left : virtual Extra {
    __device__ Left(unsigned v) : Extra(v) {}
    __device__ virtual unsigned left(unsigned x) const { return x * 3u + e; }
};
struct Diamond : Root, Left {
    __device__ Diamond(unsigned i) : Extra(i + 5u), Root(i), Left(0u) {}
    __device__ unsigned eval(unsigned x) const override { return left(x) - id; }
    __device__ unsigned left(unsigned x) const override { return x * 9u + e; }
};
struct Slot { alignas(16) unsigned char b[64]; };

static __device__ __noinline__ Root *make(Slot *s, unsigned kind, unsigned id) {
    static_assert(sizeof(Diamond) <= sizeof(Slot) && sizeof(Both) <= sizeof(Slot), "slot");
    switch (kind) {
    case 0: return new (s->b) Add(id);
    case 1: return new (s->b) Mul(id);
    case 2: return new (s->b) Both(id);
    default: return new (s->b) Diamond(id);
    }
}
static __device__ __noinline__ unsigned side(const Extra *p, unsigned x) { return p->twist(x); }

extern "C" __global__ void run(unsigned *out, const unsigned *in, unsigned n) {
    __shared__ Slot pool[64];
    __shared__ Root *obj[64];
    unsigned t = threadIdx.x, i = blockIdx.x * 64u + t;
    unsigned x = i < n ? in[i] : 0u;
    obj[t] = make(&pool[t], x & 3u, x >> 24);
    __syncthreads();
    Slot mine;
    Root *own = make(&mine, (x >> 2) & 3u, (x >> 16) & 255u);
    unsigned y = x;
    for (unsigned r = 0; r < 4; r++) {
        y = own->eval(y);
        y = obj[(t + 17u * r + 1u) & 63u]->eval(y);
    }
    Both b(x & 1023u);
    y ^= side(&b, y);
    own->~Root();
    __syncthreads();
    obj[t]->~Root();
    if (i < n) out[i] = y;
}
