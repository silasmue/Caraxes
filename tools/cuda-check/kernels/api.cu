// SPDX-License-Identifier: MIT
// The kernels api.c launches.
#include <assert.h>
#include <cooperative_groups.h>
#define I (blockIdx.x * blockDim.x + threadIdx.x)
struct big { unsigned w[1000]; };
struct huge { unsigned w[8188]; }; // with a pointer behind it 32,760 bytes; 32,764 are the most a launch takes

extern "C" {
__global__ void add(unsigned *p, unsigned n, unsigned k) { if (I < n) p[I] += k; }
__global__ void step(unsigned *p, unsigned n, unsigned k) { if (I < n) p[I] = p[I] * 3 + k; } // the order shows
__global__ void wait_flag(const volatile unsigned *flag, volatile unsigned *out) { while (!*flag) {} *out = *flag + 1; }
__global__ void big_param(struct big b, unsigned *out) { if (I < 1000) out[I] = b.w[999 - I] ^ I; }
__global__ void huge_param(struct huge b, unsigned *out) { if (I < 8188) out[I] = b.w[8187 - I] ^ I; }
__global__ void sys_atomics(unsigned *c, unsigned n, unsigned k) { // every word ends the same in whatever order
  if (I >= n) return;
  atomicAdd(c, k + I);
  atomicMax(c + 1, I * k);
  atomicXor(c + 2, (I + 1) * 0x9E3779B1u * k);
  for (unsigned old = c[3], was;; old = was) if ((was = atomicCAS(c + 3, old, old + 3)) == old) break;
  atomicAdd((unsigned long long *)(c + 4), 0x100000001ull * k); }
__global__ void grid_sync(unsigned *count, unsigned *bad, unsigned rounds) { // needs all blocks on the card at once
  for (unsigned r = 0; r < rounds; r++) {
    atomicAdd(count + r, 1);
    cooperative_groups::this_grid().sync();
    if (((volatile unsigned *)count)[r] != gridDim.x * blockDim.x) atomicAdd(bad, 1);
  } }
__global__ void tex_2d(unsigned *out, cudaTextureObject_t t, unsigned w, unsigned h) {
  if (I < w * h) out[I] = tex2D<unsigned>(t, (float)(I % w) + 0.5f, (float)(I / w) + 0.5f); }
__global__ void tex_layers(unsigned *out, cudaTextureObject_t t, unsigned w, unsigned h, unsigned d) {
  if (I < w * h * d) out[I] = tex2DLayered<unsigned>(t, (float)(I % w) + 0.5f, (float)(I / w % h) + 0.5f, I / (w * h)); }
__global__ void surf_3d(cudaSurfaceObject_t s, unsigned w, unsigned h, unsigned d, unsigned k) {
  if (I < w * h * d) surf3Dwrite(I * 2654435761u + k, s, I % w * 4, I / w % h, I / (w * h)); }

__global__ void poke(unsigned long long at, unsigned how, unsigned *out) {
  unsigned *p = (unsigned *)at;
  if (how == 0) *out = *(volatile unsigned *)p;
  else if (how == 1) *(volatile unsigned *)p = 0xBAD;
  else atomicAdd(p, 1); }
__global__ void failing_assert(unsigned *p, unsigned n) {
  assert(I != n / 2);
  if (I < n) p[I] = I; }
__global__ void misaligned(unsigned *out) { *(volatile unsigned *)((char *)out + 1) = 1; }
__global__ void trapped(unsigned *out) { *out = 1; asm volatile("trap;"); }
__global__ void endless(volatile unsigned *p) { while (*p != 0x600D) {} }
}

__device__ __noinline__ unsigned deep(unsigned x, volatile unsigned *p) { return p[x & 7] + deep(x + 1, p) * 3; }
extern "C" __global__ void too_deep(unsigned *p) { *p = deep(*p, p); }
typedef unsigned (*fn)(unsigned);
extern "C" __global__ void bad_call(unsigned *p, unsigned long long to) { *p = ((fn)to)(1); }
