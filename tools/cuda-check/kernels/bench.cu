// SPDX-License-Identifier: MIT
// The kernels bench.c times.
#define I (blockIdx.x * blockDim.x + threadIdx.x)

extern "C" {
__global__ void empty() {}
__global__ void add(unsigned *p, unsigned n, unsigned k) { if (I < n) p[I] += k; }
__global__ void mad(float *out, unsigned rounds, float a) { // four chains, so that the latency of one does not show
  float x = I * 1e-9f, y = x + 1, z = x + 2, w = x + 3;
  for (unsigned i = 0; i < rounds; i += 4) { x = x * a + y; y = y * a + z; z = z * a + w; w = w * a + x; }
  if (x + y + z + w == 1234.5f) out[0] = x; }
__global__ void triad(float *a, const float *b, const float *c, unsigned n) { if (I < n) a[I] = b[I] + 3 * c[I]; }
__global__ void gather(unsigned *out, const unsigned *p, unsigned mask, unsigned steps) { // random reads, each after the one before
  unsigned at = I * 0x9E3779B1u & mask;
  for (unsigned i = 0; i < steps; i++) at = (p[at] + I) & mask;
  if (at == 0xffffffff) *out = at; }
}
