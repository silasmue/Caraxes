/* SPDX-License-Identifier: MIT */
/* The tests that need more of the driver API than one launch. */
#include "cu.h"
#ifndef _WIN32
#include <fcntl.h>
#endif

static uint32_t *words(size_t n, uint32_t seed) {
  uint32_t *p = malloc(4 * n);
  for (size_t i = 0; p && i < n; i++) p[i] = noise((uint32_t)i + seed);
  return p;
}
static int same(const uint32_t *got, const uint32_t *want, size_t n, const char *what) {
  for (size_t i = 0; i < n; i++)
    if (got[i] != want[i]) return say(FAILED, "%s: word %zu is %08x, not %08x", what, i, got[i], want[i]);
  return OK;
}
static int kernel(CUfunction *f, const char *name) {
  static CUmodule m;
  if (!m && load(&m, api_ptx)) return FAILED;
  CK(cu.cuModuleGetFunction(f, m, name));
  return OK;
}
static CUresult launch(CUfunction f, unsigned n, CUstream s, void **a) { return cu.cuLaunchKernel(f, (n + 255) / 256, 1, 1, 256, 1, 1, 0, s, a, NULL); }
#define KERNEL(f, name) CUfunction f; if (kernel(&f, name)) return FAILED
#define TRY(call) do { int t_ = (call); if (t_) return t_; } while (0)

static int check_add(CUfunction add) {
  enum { N = 1 << 18 };
  uint32_t *w = words(N, 1), *g = malloc(4 * N);
  CUdeviceptr d;
  unsigned n = N, k = 0x01020304;
  void *a[] = {&d, &n, &k};
  CK(cu.cuMemAlloc(&d, 4 * N));
  CK(cu.cuMemcpyHtoD(d, w, 4 * N));
  CK(launch(add, N, NULL, a));
  CK(cu.cuMemcpyDtoH(g, d, 4 * N));
  CK(cu.cuMemFree(d));
  for (unsigned i = 0; i < N; i++) w[i] += k;
  TRY(same(g, w, N, "add"));
  free(w), free(g);
  return OK;
}
static int alive(void) {
  KERNEL(add, "add");
  return check_add(add);
}

/* -- code: the JIT, the linker, modules ---------------------------------------------------------------- */
static int jit_options(void) {
  static const struct { unsigned level, debug, line; } v[] = {{0, 0, 0}, {1, 0, 1}, {4, 0, 0}, {0, 1, 1}};
  for (unsigned i = 0; i < 4; i++) {
    CUmodule m;
    CUfunction f;
    CUjit_option o[] = {CU_JIT_OPTIMIZATION_LEVEL, CU_JIT_GENERATE_DEBUG_INFO, CU_JIT_GENERATE_LINE_INFO};
    void *a[] = {(void *)(uintptr_t)v[i].level, (void *)(uintptr_t)v[i].debug, (void *)(uintptr_t)v[i].line};
    CK(cu.cuModuleLoadDataEx(&m, api_ptx, 3, o, a));
    CK(cu.cuModuleGetFunction(&f, m, "add"));
    TRY(check_add(f));
    CK(cu.cuModuleUnload(m));
  }
  return OK;
}
#define PTX ".version 6.3\n.target sm_75\n.address_size 64\n"
static const char callee[] = PTX ".visible .func (.param .b32 r) twist(.param .b32 x) {\n.reg .b32 %r<4>;\nld.param.u32 %r1, [x];\n"
  "mul.lo.s32 %r2, %r1, 3;\nadd.s32 %r3, %r2, 1;\nst.param.b32 [r], %r3;\nret;\n}\n";
static const char caller[] = PTX ".extern .func (.param .b32 r) twist(.param .b32 x);\n.visible .global .align 4 .u32 bias = 5;\n"
  ".visible .entry linked(.param .u64 p, .param .u32 v) {\n.reg .b32 %r<5>;\n.reg .b64 %rd<3>;\nld.param.u64 %rd1, [p];\n"
  "cvta.to.global.u64 %rd2, %rd1;\nld.param.u32 %r1, [v];\n{\n.param .b32 a;\nst.param.b32 [a], %r1;\n.param .b32 b;\n"
  "call.uni (b), twist, (a);\nld.param.b32 %r2, [b];\n}\nld.global.u32 %r3, [bias];\nadd.s32 %r4, %r2, %r3;\nst.global.u32 [%rd2], %r4;\nret;\n}\n";
static int link_two(void) {
  CUlinkState s;
  void *bin;
  size_t size, gsize;
  CUmodule m;
  CUfunction f;
  CUdeviceptr d, g;
  unsigned v = 100, bias = 7, got = 0;
  CK(cu.cuLinkCreate(0, NULL, NULL, &s));
  CK(cu.cuLinkAddData(s, CU_JIT_INPUT_PTX, (void *)caller, sizeof caller, "caller", 0, NULL, NULL));
  CK(cu.cuLinkAddData(s, CU_JIT_INPUT_PTX, (void *)callee, sizeof callee, "callee", 0, NULL, NULL));
  CK(cu.cuLinkComplete(s, &bin, &size));
  CK(cu.cuModuleLoadData(&m, bin));
  CK(cu.cuLinkDestroy(s));
  CK(cu.cuModuleGetFunction(&f, m, "linked"));
  CK(cu.cuModuleGetGlobal(&g, &gsize, m, "bias"));
  if (gsize != 4) return say(FAILED, "the global variable has %zu bytes", gsize);
  CK(cu.cuMemcpyHtoD(g, &bias, 4));
  CK(cu.cuMemAlloc(&d, 4));
  void *a[] = {&d, &v};
  CK(cu.cuLaunchKernel(f, 1, 1, 1, 1, 1, 1, 0, NULL, a, NULL));
  CK(cu.cuMemcpyDtoH(&got, d, 4));
  return got == 308 ? OK : say(FAILED, "%u, not 308", got);
}
static int many_modules(void) {
  enum { N = 200 };
  static CUmodule m[N];
  for (int round = 0; round < 2; round++) {
    CUfunction f;
    for (int i = 0; i < N; i++) TRY(load(&m[i], api_ptx));
    for (int i = 0; i < N; i += 37) {
      CK(cu.cuModuleGetFunction(&f, m[i], "add"));
      TRY(check_add(f));
    }
    for (int i = 0; i < N; i++) CK(cu.cuModuleUnload(m[(i * 7) % N]));
  }
  return OK;
}
static int big_param(void) {
  KERNEL(f, "big_param");
  uint32_t *b = words(1000, 3), got[1000], want[1000];
  CUdeviceptr d;
  CK(cu.cuMemAlloc(&d, 4000));
  void *a[] = {b, &d};
  CK(launch(f, 1000, NULL, a));
  CK(cu.cuMemcpyDtoH(got, d, 4000));
  for (unsigned i = 0; i < 1000; i++) want[i] = b[999 - i] ^ i;
  return same(got, want, 1000, "parameters");
}

static int huge_param(void) {
  enum { N = 8188 };
  KERNEL(f, "huge_param");
  static uint32_t got[N], want[N];
  CUdeviceptr d;
  CUstream s;
  uint32_t *b = words(N, 13);
  CK(cu.cuStreamCreate(&s, 0));
  CK(cu.cuMemAlloc(&d, 4 * N));
  void *a[] = {b, &d};
  for (uint32_t r = 0; r < 300; r++) { /* the launch keeps a copy: what is written here afterwards must not show */
    for (unsigned i = 0; i < N; i++) b[i] = noise(i) + r;
    CK(launch(f, N, s, a));
    memset(b, 0xEE, 4 * N);
    if (r % 30) continue;
    CK(cu.cuMemcpyDtoHAsync(got, d, 4 * N, s));
    CK(cu.cuStreamSynchronize(s));
    for (unsigned i = 0; i < N; i++) want[i] = (noise(N - 1 - i) + r) ^ i;
    TRY(same(got, want, N, "parameters"));
  }
  return OK;
}
/* New code at the addresses of old code: what the card has cached of it must go. */
static int new_code(void) {
  enum { KEEP = 5 };
  CUmodule m[KEEP] = {0};
  CUdeviceptr d;
  char src[1024];
  CK(cu.cuMemAlloc(&d, 4));
  for (unsigned r = 0; r < 300; r++) {
    CUfunction f;
    unsigned v = noise(r % 50), got;
    snprintf(src, sizeof src, PTX ".visible .entry c(.param .u64 p) {\n.reg .b32 %%r<2>;\n.reg .b64 %%rd<3>;\nld.param.u64 %%rd1, [p];\n"
      "cvta.to.global.u64 %%rd2, %%rd1;\nmov.b32 %%r1, %u;\nst.global.u32 [%%rd2], %%r1;\nret;\n}\n", v);
    if (m[r % KEEP]) CK(cu.cuModuleUnload(m[r % KEEP]));
    TRY(load(&m[r % KEEP], src));
    CK(cu.cuModuleGetFunction(&f, m[r % KEEP], "c"));
    void *a[] = {&d};
    CK(cu.cuLaunchKernel(f, 1, 1, 1, 1, 1, 1, 0, NULL, a, NULL));
    CK(cu.cuMemcpyDtoH(&got, d, 4));
    if (got != v) return say(FAILED, "module %u stored %08x, not %08x", r, got, v);
  }
  return OK;
}
/* Every age of PTX the driver still promises to compile, and one for a card this is not. */
static int old_ptx(void) {
  static const char *const v[][2] = {{"3.0", "sm_30"}, {"4.0", "sm_50"}, {"5.0", "sm_60"}, {"6.0", "sm_70"}, {"7.0", "sm_75"}, {"8.1", "sm_75"}, {"8.1", "sm_80"}};
  char src[1024], log[1024];
  for (int i = 0; i < 7; i++) {
    CUmodule m;
    CUfunction f;
    CUdeviceptr d;
    unsigned got = 0;
    CUjit_option o[] = {CU_JIT_ERROR_LOG_BUFFER, CU_JIT_ERROR_LOG_BUFFER_SIZE_BYTES};
    void *j[] = {log, (void *)(uintptr_t)sizeof log};
    snprintf(src, sizeof src, ".version %s\n.target %s\n.address_size 64\n.visible .entry c(.param .u64 p) {\n.reg .b32 %%r<2>;\n.reg .b64 %%rd<3>;\n"
      "ld.param.u64 %%rd1, [p];\ncvta.to.global.u64 %%rd2, %%rd1;\nmov.u32 %%r1, %%ctaid.x;\nadd.u32 %%r1, %%r1, 77;\nst.global.u32 [%%rd2], %%r1;\nret;\n}\n", v[i][0], v[i][1]);
    CUresult r = cu.cuModuleLoadDataEx(&m, src, 2, o, j);
    if (i == 6) return r != CUDA_SUCCESS ? OK : say(FAILED, "code for sm_80 was accepted");
    if (r != CUDA_SUCCESS) return say(FAILED, "%s for %s: %s", v[i][0], v[i][1], cu_name(r));
    CK(cu.cuModuleGetFunction(&f, m, "c"));
    CK(cu.cuMemAlloc(&d, 4));
    void *a[] = {&d};
    CK(cu.cuLaunchKernel(f, 1, 1, 1, 1, 1, 1, 0, NULL, a, NULL));
    CK(cu.cuMemcpyDtoH(&got, d, 4));
    if (got != 77) return say(FAILED, "%s for %s: %u, not 77", v[i][0], v[i][1], got);
  }
  return OK;
}
/* The stack of every thread on the card grows and shrinks between launches; 16 KB each are 600 MB on 36 SMs. */
static int stack_limits(void) {
  static const unsigned size[] = {8192, 16384, 8192, 12288};
  struct pure p = *pure("recursion-stack");
  size_t was, now;
  for (int i = 0; i < 4; i++) {
    p.stack = size[i];
    TRY(run_pure(&p));
  }
  CK(cu.cuCtxGetLimit(&was, CU_LIMIT_STACK_SIZE));
  if (cu.cuCtxSetLimit(CU_LIMIT_STACK_SIZE, (size_t)1 << 30) == CUDA_SUCCESS) return say(FAILED, "a stack of 1 GiB per thread was accepted");
  CK(cu.cuCtxGetLimit(&now, CU_LIMIT_STACK_SIZE));
  if (now != was) return say(FAILED, "the refused size changed the limit to %zu", now);
  p.stack = 0;
  return run_pure(&p);
}

/* -- order: streams, contexts, events, the host in between ---------------------------------------------- */
static int many_streams(void) {
  enum { S = 256, N = 4096, R = 10 }; /* more than the card has queues */
  KERNEL(f, "step");
  static CUstream s[S];
  static CUdeviceptr d[S];
  uint32_t got[N], *want = malloc(4 * N);
  unsigned n = N;
  for (int i = 0; i < S; i++) {
    CK(cu.cuStreamCreate(&s[i], CU_STREAM_NON_BLOCKING));
    CK(cu.cuMemAlloc(&d[i], 4 * N));
    CK(cu.cuMemsetD32Async(d[i], (unsigned)i, N, s[i]));
  }
  for (unsigned r = 0; r < R; r++)
    for (int i = 0; i < S; i++) {
      void *a[] = {&d[i], &n, &r};
      CK(launch(f, N, s[i], a));
    }
  CK(cu.cuCtxSynchronize());
  for (int i = 0; i < S; i++) {
    uint32_t v = (uint32_t)i;
    for (unsigned r = 0; r < R; r++) v = v * 3 + r;
    for (int j = 0; j < N; j++) want[j] = v;
    CK(cu.cuMemcpyDtoH(got, d[i], 4 * N));
    TRY(same(got, want, N, "stream"));
  }
  for (int i = 0; i < S; i++) {
    CK(cu.cuStreamDestroy(s[(i * 77) % S]));
    CK(cu.cuMemFree(d[(i * 35) % S]));
  }
  return OK;
}
static int priorities(void) {
  KERNEL(f, "step");
  int p[] = {-5, 0, 5}, got;
  for (int i = 0; i < 3; i++) {
    CUstream s;
    CUdeviceptr d;
    unsigned n = 1, k = 9, v = 0;
    CK(cu.cuStreamCreateWithPriority(&s, 0, p[i]));
    CK(cu.cuStreamGetPriority(s, &got));
    CK(cu.cuMemAlloc(&d, 4));
    CK(cu.cuMemsetD32Async(d, 2, 1, s));
    void *a[] = {&d, &n, &k};
    CK(launch(f, 1, s, a));
    CK(cu.cuMemcpyDtoHAsync(&v, d, 4, s));
    CK(cu.cuStreamSynchronize(s));
    if (v != 15) return say(FAILED, "priority %d (granted %d): %u, not 15", p[i], got, v);
    CK(cu.cuStreamDestroy(s));
  }
  return OK;
}
static int many_contexts(void) {
  enum { C = 6 };
  CUcontext c[C];
  for (int round = 0; round < 2; round++) {
    for (int i = 0; i < C; i++) CK(cu.cuCtxCreate(&c[i], NULL, 0, dev));
    for (int i = 0; i < 2 * C; i++) {
      CUmodule m;
      CUfunction f;
      CK(cu.cuCtxSetCurrent(c[(i * 5) % C]));
      TRY(load(&m, api_ptx));
      CK(cu.cuModuleGetFunction(&f, m, "add"));
      TRY(check_add(f));
      CK(cu.cuModuleUnload(m));
    }
    for (int i = 0; i < C; i++) CK(cu.cuCtxDestroy(c[i]));
  }
  CK(cu.cuCtxSetCurrent(ctx));
  return alive();
}
/* Two streams take turns on one buffer, each waits for the other's event: any reordering changes the result. */
static int events(void) {
  KERNEL(f, "step");
  enum { N = 8192, R = 400 };
  CUstream s[2];
  CUevent e[2], from, to;
  CUdeviceptr d;
  uint32_t *w = words(N, 5), *g = malloc(4 * N);
  unsigned n = N;
  float ms = -1;
  CK(cu.cuMemAlloc(&d, 4 * N));
  CK(cu.cuMemcpyHtoD(d, w, 4 * N));
  for (int i = 0; i < 2; i++) CK(cu.cuStreamCreate(&s[i], 0));
  for (int i = 0; i < 2; i++) CK(cu.cuEventCreate(&e[i], CU_EVENT_DISABLE_TIMING));
  CK(cu.cuEventCreate(&from, 0));
  CK(cu.cuEventCreate(&to, 0));
  CK(cu.cuEventRecord(from, s[0]));
  for (unsigned r = 0; r < R; r++) {
    void *a[] = {&d, &n, &r};
    if (r) CK(cu.cuStreamWaitEvent(s[r & 1], e[~r & 1], 0));
    CK(launch(f, N, s[r & 1], a));
    CK(cu.cuEventRecord(e[r & 1], s[r & 1]));
  }
  CK(cu.cuEventRecord(to, s[1]));
  CK(cu.cuEventSynchronize(to));
  CK(cu.cuEventElapsedTime(&ms, from, to));
  if (!(ms > 0 && ms < 60000)) return say(FAILED, "the events are %f ms apart", ms);
  CK(cu.cuMemcpyDtoH(g, d, 4 * N));
  for (unsigned r = 0; r < R; r++)
    for (unsigned i = 0; i < N; i++) w[i] = w[i] * 3 + r;
  return same(g, w, N, "turns");
}
static void CUDA_CB halve(void *p) {
  uint32_t *h = p;
  for (int i = 0; i < 1024; i++) h[i] >>= 1;
}
static int callbacks(void) {
  KERNEL(f, "step");
  CUstream s;
  CUdeviceptr d;
  uint32_t *h, *w = words(1024, 9);
  unsigned n = 1024, k = 11;
  CK(cu.cuMemAllocHost((void **)&h, 4096));
  CK(cu.cuMemAlloc(&d, 4096));
  CK(cu.cuStreamCreate(&s, 0));
  memcpy(h, w, 4096);
  void *a[] = {&d, &n, &k};
  for (int r = 0; r < 100; r++) {
    CK(cu.cuMemcpyHtoDAsync(d, h, 4096, s));
    CK(launch(f, n, s, a));
    CK(cu.cuMemcpyDtoHAsync(h, d, 4096, s));
    CK(cu.cuLaunchHostFunc(s, halve, h));
    for (int i = 0; i < 1024; i++) w[i] = (w[i] * 3 + k) >> 1;
  }
  CK(cu.cuStreamSynchronize(s));
  return same(h, w, 1024, "after the host's turn");
}
/* The kernel runs until the host writes to memory both see. */
static int host_flag(void) {
  KERNEL(f, "wait_flag");
  volatile uint32_t *h;
  CUdeviceptr d, out;
  CUstream s;
  CK(cu.cuMemHostAlloc((void **)&h, 4096, CU_MEMHOSTALLOC_DEVICEMAP));
  CK(cu.cuMemHostGetDevicePointer(&d, (void *)h, 0));
  h[0] = h[512] = 0;
  out = d + 2048;
  CK(cu.cuStreamCreate(&s, 0));
  void *a[] = {&d, &out};
  CK(cu.cuLaunchKernel(f, 1, 1, 1, 1, 1, 1, 0, s, a, NULL));
  CUresult q = cu.cuStreamQuery(s);
  nap(50);
  if (q != CUDA_ERROR_NOT_READY || cu.cuStreamQuery(s) != CUDA_ERROR_NOT_READY || h[512]) return say(FAILED, "the kernel did not wait");
  h[0] = 41;
  CK(cu.cuStreamSynchronize(s));
  return h[512] == 42 ? OK : say(FAILED, "%u, not 42", h[512]);
}

/* A stream stops until the host has written the right value, and tells it when it goes on. */
static int semaphores(void) {
  NEED(cu.cuStreamWaitValue32);
  KERNEL(f, "step");
  static const struct { unsigned flags, want, early, late; } v[] = {
    {CU_STREAM_WAIT_VALUE_EQ, 7, 8, 7}, {CU_STREAM_WAIT_VALUE_GEQ, 7, 6, 9}, {CU_STREAM_WAIT_VALUE_AND, 4, 3, 6}};
  volatile uint32_t *h;
  CUdeviceptr sem, d;
  CUstream s;
  unsigned n = 1024, got = 0;
  CK(cu.cuMemHostAlloc((void **)&h, 4096, CU_MEMHOSTALLOC_DEVICEMAP));
  CK(cu.cuMemHostGetDevicePointer(&sem, (void *)h, 0));
  CK(cu.cuMemAlloc(&d, 4 * n));
  CK(cu.cuMemsetD32(d, 1, n));
  CK(cu.cuStreamCreate(&s, 0));
  for (unsigned i = 0, sum = 1; i < 6; i++) {
    unsigned c = i % 3, k = i;
    unsigned long long done = 0x1122334455667700ull + i;
    void *a[] = {&d, &n, &k};
    h[0] = v[c].early;
    *(volatile unsigned long long *)&h[16] = 0;
    CUstreamBatchMemOpParams w = {.waitValue = {.operation = CU_STREAM_MEM_OP_WAIT_VALUE_32, .address = sem, .value = v[c].want, .flags = v[c].flags}};
    CUresult r = i < 3 ? cu.cuStreamWaitValue32(s, sem, v[c].want, v[c].flags) : cu.cuStreamBatchMemOp(s, 1, &w, 0);
    if (r == CUDA_ERROR_NOT_SUPPORTED) return say(SKIPPED, "this driver has no memory operations in streams");
    CK(r);
    CK(launch(f, n, s, a));
    CK(cu.cuStreamWriteValue64(s, sem + 64, done, 0));
    for (int t = 0; t < 5; t++, nap(10))
      if (cu.cuStreamQuery(s) != CUDA_ERROR_NOT_READY || h[16]) return say(FAILED, "case %u did not wait", i);
    h[0] = v[c].late;
    CK(cu.cuStreamSynchronize(s));
    if (*(volatile unsigned long long *)&h[16] != done) return say(FAILED, "case %u wrote %llx", i, *(volatile unsigned long long *)&h[16]);
    sum = sum * 3 + k;
    CK(cu.cuMemcpyDtoH(&got, d + 4 * (n - 1), 4));
    if (got != sum) return say(FAILED, "case %u: %u, not %u", i, got, sum);
  }
  return OK;
}
/* All blocks of a grid wait for each other, so the card has to hold all of them; one more must be refused. */
static int grid_sync(void) {
  enum { B = 128, R = 100 };
  KERNEL(f, "grid_sync");
  int per, sms;
  unsigned rounds = R, got[R], bad;
  CUdeviceptr d, e;
  CK(cu.cuOccupancyMaxActiveBlocksPerMultiprocessor(&per, f, B, 0));
  CK(cu.cuDeviceGetAttribute(&sms, CU_DEVICE_ATTRIBUTE_MULTIPROCESSOR_COUNT, dev));
  CK(cu.cuMemAlloc(&d, 4 * R + 4));
  CK(cu.cuMemsetD32(d, 0, R + 1));
  e = d + 4 * R;
  void *a[] = {&d, &e, &rounds};
  unsigned blocks = (unsigned)(per * sms);
  CK(cu.cuLaunchCooperativeKernel(f, blocks, 1, 1, B, 1, 1, 0, NULL, a));
  CK(cu.cuCtxSynchronize());
  CK(cu.cuMemcpyDtoH(got, d, 4 * R));
  CK(cu.cuMemcpyDtoH(&bad, e, 4));
  for (int i = 0; i < R; i++)
    if (got[i] != blocks * B || bad) return say(FAILED, "round %d counted %u of %u, %u threads went on early", i, got[i], blocks * B, bad);
  CUresult r = cu.cuLaunchCooperativeKernel(f, blocks + 1, 1, 1, B, 1, 1, 0, NULL, a);
  return r == CUDA_ERROR_COOPERATIVE_LAUNCH_TOO_LARGE ? OK : say(FAILED, "one block too many: %s", cu_name(r));
}
/* Long kernels in one context and short ones in another: the card has to save and restore the long ones. */
static int two_contexts(void) {
  enum { L = 3, S = 400 };
  const struct pure *p = pure("long-lcg");
  unsigned n = p->n;
  uint32_t *in = words(n, 71), *want = malloc(4 * n), *got = malloc(4 * n);
  CUdeviceptr din, out[L], d;
  CUcontext other;
  CUmodule m;
  CUfunction f, g;
  CK(cu.cuMemAlloc(&din, 4 * n));
  CK(cu.cuMemcpyHtoD(din, in, 4 * n));
  p->expect(want, in, n);
  TRY(load(&m, p->ptx));
  CK(cu.cuModuleGetFunction(&f, m, "run"));
  CK(cu.cuCtxCreate(&other, NULL, 0, dev));
  TRY(load(&m, api_ptx));
  CK(cu.cuModuleGetFunction(&g, m, "step"));
  CK(cu.cuMemAlloc(&d, 4 * n));
  CK(cu.cuMemcpyHtoD(d, in, 4 * n));
  CK(cu.cuCtxSetCurrent(ctx));
  double t = now_ms(), worst = 0;
  for (int i = 0; i < L; i++) {
    CK(cu.cuMemAlloc(&out[i], 4 * n));
    void *a[] = {&out[i], &din, &n};
    CK(cu.cuLaunchKernel(f, (n + p->block - 1) / p->block, 1, 1, p->block, 1, 1, 0, NULL, a, NULL));
  }
  CUresult busy = cu.cuStreamQuery(NULL);
  CK(cu.cuCtxSetCurrent(other));
  for (unsigned k = 0; k < S; k++) {
    void *a[] = {&d, &n, &k};
    double b = now_ms();
    CK(launch(g, n, NULL, a));
    CK(cu.cuCtxSynchronize());
    if (now_ms() - b > worst) worst = now_ms() - b;
  }
  double mid = now_ms();
  CK(cu.cuMemcpyDtoH(got, d, 4 * n));
  for (unsigned k = 0; k < S; k++)
    for (unsigned i = 0; i < n; i++) in[i] = in[i] * 3 + k;
  TRY(same(got, in, n, "short kernels"));
  CK(cu.cuCtxDestroy(other));
  CK(cu.cuCtxSetCurrent(ctx));
  CK(cu.cuCtxSynchronize());
  say(OK, "%d long kernels %s, %d short ones beside them: %.0f of %.0f ms, the slowest %.1f ms", L, busy == CUDA_ERROR_NOT_READY ? "ran" : "were already done", S, mid - t, now_ms() - t, worst);
  for (int i = 0; i < L; i++) {
    CK(cu.cuMemcpyDtoH(got, out[i], 4 * n));
    TRY(same(got, want, n, "long kernel"));
  }
  return OK;
}

/* -- memory ------------------------------------------------------------------------------------------- */
/* Copies and fills of odd sizes at odd addresses, against a model in host memory. */
static int odd_copies(void) {
  enum { SIZE = 3 << 20 };
  unsigned char *model[2], *h;
  CUdeviceptr d[2];
  CK(cu.cuMemAllocHost((void **)&h, SIZE));
  for (int i = 0; i < 2; i++) {
    model[i] = (unsigned char *)words(SIZE / 4, (uint32_t)i * 77);
    CK(cu.cuMemAlloc(&d[i], SIZE));
    CK(cu.cuMemcpyHtoD(d[i], model[i], SIZE));
  }
  for (uint32_t r = 0; r < 600; r++) {
    uint32_t span = noise(r * 5) % 4 ? 5000 : SIZE / 2, len = noise(r * 5 + 1) % span + 1, x = noise(r * 5 + 2) % (SIZE - len),
             y = noise(r * 5 + 3) % (SIZE - len), v = noise(r * 5 + 4), b = v & 1;
    switch (r % 5) {
    case 0: memcpy(model[b] + y, model[!b] + x, len); CK(cu.cuMemcpyDtoD(d[b] + y, d[!b] + x, len)); break;
    case 1: memcpy(model[b] + y, h + x, len); CK(cu.cuMemcpyHtoD(d[b] + y, h + x, len)); break;
    case 2: CK(cu.cuMemcpyDtoH(h + x, d[b] + y, len)); if (memcmp(h + x, model[b] + y, len)) return say(FAILED, "copy %u of %u bytes", r, len); break;
    case 3: memset(model[b] + y, (int)(v >> 8 & 255), len); CK(cu.cuMemsetD8(d[b] + y, (unsigned char)(v >> 8), len)); break;
    default: y &= ~3u; for (uint32_t i = 0; i < len / 4; i++) memcpy(model[b] + y + 4 * i, &v, 4); CK(cu.cuMemsetD32(d[b] + y, v, len / 4));
    }
  }
  for (int i = 0; i < 2; i++) {
    CK(cu.cuMemcpyDtoH(h, d[i], SIZE));
    TRY(same((uint32_t *)h, (uint32_t *)model[i], SIZE / 4, "buffer"));
  }
  return OK;
}
static int copy_3d(void) {
  enum { W = 61, H = 37, D = 11, P = 80 };
  uint32_t *w = words(P * H * D, 21), *g = calloc(P * H * D, 4);
  CUdeviceptr d;
  size_t pitch;
  CK(cu.cuMemAllocPitch(&d, &pitch, W * 4, H * D, 4));
  CUDA_MEMCPY3D c = {.srcMemoryType = CU_MEMORYTYPE_HOST, .srcHost = w, .srcPitch = P * 4, .srcHeight = H, .dstMemoryType = CU_MEMORYTYPE_DEVICE,
    .dstDevice = d, .dstPitch = pitch, .dstHeight = H, .WidthInBytes = W * 4, .Height = H, .Depth = D};
  CK(cu.cuMemcpy3D(&c));
  CUDA_MEMCPY3D b = {.srcMemoryType = CU_MEMORYTYPE_DEVICE, .srcDevice = d, .srcPitch = pitch, .srcHeight = H, .dstMemoryType = CU_MEMORYTYPE_HOST,
    .dstHost = g, .dstPitch = P * 4, .dstHeight = H, .WidthInBytes = W * 4, .Height = H, .Depth = D};
  CK(cu.cuMemcpy3D(&b));
  for (int i = 0; i < P * H * D; i++)
    if (g[i] != (i % P < W ? w[i] : 0)) return say(FAILED, "word %d is %08x", i, g[i]);
  return OK;
}
static int host_memory(void) {
  KERNEL(f, "step");
  enum { N = 1 << 16 };
  unsigned n = N, k = 3;
  uint32_t *w = words(N, 31), *h[3];
  char *raw = malloc(4 * N + 8192);
  CK(cu.cuMemHostAlloc((void **)&h[0], 4 * N, CU_MEMHOSTALLOC_DEVICEMAP));
  CK(cu.cuMemHostAlloc((void **)&h[1], 4 * N, CU_MEMHOSTALLOC_DEVICEMAP | CU_MEMHOSTALLOC_WRITECOMBINED));
  h[2] = (uint32_t *)(((uintptr_t)raw + 4095) & ~(uintptr_t)4095);
  CK(cu.cuMemHostRegister(h[2], 4 * N, CU_MEMHOSTREGISTER_DEVICEMAP));
  for (int i = 0; i < 3; i++) memcpy(h[i], w, 4 * N);
  for (unsigned i = 0; i < N; i++) w[i] = w[i] * 3 + k;
  for (int i = 0; i < 3; i++) {
    CUdeviceptr d;
    void *a[] = {&d, &n, &k};
    CK(cu.cuMemHostGetDevicePointer(&d, h[i], 0));
    CK(launch(f, N, NULL, a));
    CK(cu.cuCtxSynchronize());
    TRY(same(h[i], w, N, i == 0 ? "pinned" : i == 1 ? "write-combined" : "registered"));
  }
  CK(cu.cuMemHostUnregister(h[2]));
  return OK;
}
/* Addresses reserved and backed by hand, one piece of memory at two of them. */
static int virtual_memory(void) {
  NEED(cu.cuMemCreate);
  KERNEL(f, "step");
  CUmemAllocationProp p = {.type = CU_MEM_ALLOCATION_TYPE_PINNED, .location = {.type = CU_MEM_LOCATION_TYPE_DEVICE, .id = dev}};
  CUmemAccessDesc rw = {.location = p.location, .flags = CU_MEM_ACCESS_FLAGS_PROT_READWRITE};
  size_t g;
  CK(cu.cuMemGetAllocationGranularity(&g, &p, CU_MEM_ALLOC_GRANULARITY_MINIMUM));
  unsigned n = 4096, k = 1;
  uint32_t *w = words(n, 41), got[4096];
  for (int round = 0; round < 8; round++) {
    CUdeviceptr va;
    CUmemGenericAllocationHandle h[2];
    CK(cu.cuMemAddressReserve(&va, 4 * g, 0, 0, 0));
    for (int i = 0; i < 2; i++) CK(cu.cuMemCreate(&h[i], g, &p, 0));
    CK(cu.cuMemMap(va, g, 0, h[0], 0));
    CK(cu.cuMemMap(va + g, g, 0, h[1], 0));
    CK(cu.cuMemMap(va + 3 * g, g, 0, h[0], 0));
    CK(cu.cuMemSetAccess(va, 2 * g, &rw, 1));
    CK(cu.cuMemSetAccess(va + 3 * g, g, &rw, 1));
    CUdeviceptr across = va + g - 4 * n / 2, alias = va + 4 * g - 4 * n / 2;
    CK(cu.cuMemcpyHtoD(across, w, 4 * n));
    void *a[] = {&across, &n, &k};
    CK(launch(f, n, NULL, a));
    CK(cu.cuMemcpyDtoH(got, across, 4 * n));
    for (unsigned i = 0; i < n; i++) w[i] = w[i] * 3 + k;
    TRY(same(got, w, n, "across two pieces"));
    CK(cu.cuMemcpyDtoH(got, alias, 4 * n / 2));
    TRY(same(got, w, n / 2, "at the second address"));
    CK(cu.cuMemUnmap(va, 2 * g));
    CK(cu.cuMemUnmap(va + 3 * g, g));
    for (int i = 0; i < 2; i++) CK(cu.cuMemRelease(h[i]));
    CK(cu.cuMemAddressFree(va, 4 * g));
  }
  return OK;
}
/* The page tables change between kernels: pieces of memory move to other addresses, their contents with them. */
static int remap(void) {
  NEED(cu.cuMemCreate);
  enum { P = 32 };
  KERNEL(f, "step");
  CUmemAllocationProp p = {.type = CU_MEM_ALLOCATION_TYPE_PINNED, .location = {.type = CU_MEM_LOCATION_TYPE_DEVICE, .id = dev}};
  CUmemAccessDesc rw = {.location = p.location, .flags = CU_MEM_ACCESS_FLAGS_PROT_READWRITE};
  CUmemGenericAllocationHandle h[P];
  CUdeviceptr va;
  size_t g;
  uint32_t model[P], *got;
  CK(cu.cuMemGetAllocationGranularity(&g, &p, CU_MEM_ALLOC_GRANULARITY_MINIMUM));
  unsigned n = (unsigned)(P * g / 4);
  got = malloc(P * g);
  CK(cu.cuMemAddressReserve(&va, P * g, 0, 0, 0));
  for (int i = 0; i < P; i++) CK(cu.cuMemCreate(&h[i], g, &p, 0));
  for (unsigned r = 0; r < 12; r++) {
    unsigned step = 2 * (noise(r) % (P / 2)) + 1; /* odd: every piece once */
    for (unsigned i = 0; i < P; i++) CK(cu.cuMemMap(va + i * g, g, 0, h[(i * step + r) % P], 0));
    CK(cu.cuMemSetAccess(va, P * g, &rw, 1));
    if (!r)
      for (unsigned i = 0; i < P; i++) {
        CK(cu.cuMemsetD32(va + i * g, i, g / 4));
        model[(i * step + r) % P] = i;
      }
    void *a[] = {&va, &n, &r};
    CK(launch(f, n, NULL, a));
    CK(cu.cuMemcpyDtoH(got, va, P * g));
    for (int i = 0; i < P; i++) model[i] = model[i] * 3 + r;
    for (unsigned i = 0; i < n; i++)
      if (got[i] != model[(i / (g / 4) * step + r) % P]) return say(FAILED, "round %u: word %u is %08x", r, i, got[i]);
    for (unsigned i = 0; i < P; i++) CK(cu.cuMemUnmap(va + (i * 5 % P) * g, g));
  }
  for (int i = 0; i < P; i++) CK(cu.cuMemRelease(h[i]));
  CK(cu.cuMemAddressFree(va, P * g));
  return OK;
}
/* Atomic operations of many streams on the same words, in the card's memory and across PCIe in the host's. There every
 * attempt of the compare-and-swap loop is a round trip and their number grows with the square of the threads. */
static int shared_atomics(void) {
  enum { S = 16 };
  static const unsigned n[2] = {256, 4096};
  static const char *const where[2] = {"in the host's memory", "in the card's memory"};
  KERNEL(f, "sys_atomics");
  CUstream s[S];
  uint32_t *h, g[6];
  CUdeviceptr d[2];
  CK(cu.cuMemHostAlloc((void **)&h, 4096, CU_MEMHOSTALLOC_DEVICEMAP));
  CK(cu.cuMemHostGetDevicePointer(&d[0], h, 0));
  CK(cu.cuMemAlloc(&d[1], 4096));
  memset(h, 0, 4096);
  CK(cu.cuMemsetD32(d[1], 0, 1024));
  for (unsigned i = 0; i < S; i++) CK(cu.cuStreamCreate(&s[i], 0));
  for (unsigned k = 1; k <= 2 * S; k++)
    for (int m = 0; m < 2; m++) {
      void *a[] = {&d[m], (void *)&n[m], &k};
      CK(launch(f, n[m], s[k % S], a));
    }
  CK(cu.cuCtxSynchronize());
  for (int m = 0; m < 2; m++) {
    uint32_t sum = 0, most = 0, x = 0, ks = 0;
    for (unsigned k = 1; k <= 2 * S; ks += k++)
      for (unsigned i = 0; i < n[m]; i++) sum += k + i, most = i * k > most ? i * k : most, x ^= (i + 1) * 0x9E3779B1u * k;
    uint32_t want[6] = {sum, most, x, 3 * n[m] * 2 * S, n[m] * ks, n[m] * ks};
    if (m) CK(cu.cuMemcpyDtoH(g, d[1], sizeof g));
    TRY(same(m ? g : h, want, 6, where[m]));
  }
  return OK;
}
static int stream_pool(void) {
  NEED(cu.cuMemAllocAsync);
  KERNEL(f, "step");
  CUstream s;
  unsigned n = 65536;
  uint32_t *g = malloc(4 * n);
  CK(cu.cuStreamCreate(&s, 0));
  for (unsigned r = 0; r < 200; r++) {
    CUdeviceptr d;
    unsigned v = 0;
    void *a[] = {&d, &n, &r};
    CK(cu.cuMemAllocAsync(&d, 4 * n * (r % 7 + 1), s));
    CK(cu.cuMemsetD32Async(d, r, n, s));
    CK(launch(f, n, s, a));
    CK(cu.cuMemcpyDtoHAsync(r % 50 ? &v : g, d, r % 50 ? 4 : 4 * n, s));
    CK(cu.cuMemFreeAsync(d, s));
    CK(cu.cuStreamSynchronize(s));
    if (r % 50 == 0) v = g[n - 1];
    if (v != 4 * r) return say(FAILED, "round %u: %u, not %u", r, v, 4 * r);
  }
  return OK;
}
static int ipc(void) {
  CUdeviceptr d, din, out;
  struct { CUipcMemHandle mem; CUipcEventHandle event; } h;
  const struct pure *p = pure("long-lcg");
  CUmodule m;
  CUfunction late;
  CUevent e;
  KERNEL(step, "step");
  uint32_t *w = words(65536, 51), *g = malloc(4 * 65536);
  char hex[2 * sizeof h + 1];
  unsigned n = 65536, k = 5;
  CK(cu.cuMemAlloc(&d, 4 * 65536));
  CK(cu.cuMemcpyHtoD(d, w, 4 * 65536));
  CUresult r = cu.cuIpcGetMemHandle(&h.mem, d);
  if (r == CUDA_ERROR_NOT_SUPPORTED) return say(SKIPPED, "this driver shares no memory between processes this way");
  CK(r);
  CK(cu.cuEventCreate(&e, CU_EVENT_INTERPROCESS | CU_EVENT_DISABLE_TIMING));
  CK(cu.cuIpcGetEventHandle(&h.event, e));
  for (size_t i = 0; i < sizeof h; i++) snprintf(hex + 2 * i, 3, "%02x", ((unsigned char *)&h)[i]);
  /* A long kernel, then a change of the shared memory; the other process has to wait for both. */
  TRY(load(&m, p->ptx));
  CK(cu.cuModuleGetFunction(&late, m, "run"));
  CK(cu.cuMemAlloc(&din, 4 * p->n));
  CK(cu.cuMemAlloc(&out, 4 * p->n));
  void *a[] = {&out, &din, (void *)&p->n}, *b[] = {&d, &n, &k};
  for (int i = 0; i < 4; i++) CK(cu.cuLaunchKernel(late, p->n / p->block, 1, 1, p->block, 1, 1, 0, NULL, a, NULL));
  CK(launch(step, n, NULL, b));
  CK(cu.cuEventRecord(e, NULL));
  char *argv[] = {(char *)self, "--ipc", hex, NULL};
  if (spawn(argv, 30000)) return say(FAILED, "the other process failed");
  CK(cu.cuMemcpyDtoH(g, d, 4 * 65536));
  for (int i = 0; i < 65536; i++) w[i] = w[i] * 3 + k + 7;
  return same(g, w, 65536, "changed by both processes");
}
int ipc_child(const char *hex) {
  struct { CUipcMemHandle mem; CUipcEventHandle event; } h;
  CUdeviceptr d;
  CUevent e;
  unsigned n = 65536, k = 7, b;
  for (size_t i = 0; i < sizeof h; i++) {
    if (sscanf(hex + 2 * i, "%2x", &b) != 1) return FAILED;
    ((unsigned char *)&h)[i] = (unsigned char)b;
  }
  KERNEL(f, "add");
  CK(cu.cuIpcOpenMemHandle(&d, h.mem, CU_IPC_MEM_LAZY_ENABLE_PEER_ACCESS));
  CK(cu.cuIpcOpenEventHandle(&e, h.event));
  if (cu.cuEventQuery(e) == CUDA_SUCCESS) say(OK, "the event had already happened");
  CK(cu.cuStreamWaitEvent(NULL, e, 0));
  void *a[] = {&d, &n, &k};
  CK(launch(f, n, NULL, a));
  CK(cu.cuCtxSynchronize());
  CK(cu.cuIpcCloseMemHandle(d));
  return OK;
}

/* Memory passed to another process as a file descriptor. */
static int share_fd(void) {
#ifdef _WIN32
  return say(SKIPPED, "file descriptors are Linux only");
#else
  NEED(cu.cuMemExportToShareableHandle);
  CUmemAllocationProp p = {.type = CU_MEM_ALLOCATION_TYPE_PINNED, .requestedHandleTypes = CU_MEM_HANDLE_TYPE_POSIX_FILE_DESCRIPTOR, .location = {.type = CU_MEM_LOCATION_TYPE_DEVICE, .id = dev}};
  CUmemAccessDesc rw = {.location = p.location, .flags = CU_MEM_ACCESS_FLAGS_PROT_READWRITE};
  CUmemGenericAllocationHandle h;
  CUdeviceptr va;
  uint32_t *w = words(65536, 81), *g = malloc(4 * 65536);
  size_t size = 2 << 20;
  int fd;
  char num[16];
  CK(cu.cuMemAddressReserve(&va, size, 0, 0, 0));
  CK(cu.cuMemCreate(&h, size, &p, 0));
  CK(cu.cuMemMap(va, size, 0, h, 0));
  CK(cu.cuMemSetAccess(va, size, &rw, 1));
  CK(cu.cuMemcpyHtoD(va, w, 4 * 65536));
  CK(cu.cuMemExportToShareableHandle(&fd, h, CU_MEM_HANDLE_TYPE_POSIX_FILE_DESCRIPTOR, 0));
  fcntl(fd, F_SETFD, 0);
  snprintf(num, sizeof num, "%d", fd);
  char *argv[] = {(char *)self, "--fd", num, NULL};
  if (spawn(argv, 30000)) return say(FAILED, "the other process failed");
  CK(cu.cuMemcpyDtoH(g, va, 4 * 65536));
  for (int i = 0; i < 65536; i++) w[i] += 9;
  return same(g, w, 65536, "changed by the other process");
#endif
}
int fd_child(const char *fd) {
  CUmemAccessDesc rw = {.location = {.type = CU_MEM_LOCATION_TYPE_DEVICE, .id = dev}, .flags = CU_MEM_ACCESS_FLAGS_PROT_READWRITE};
  CUmemGenericAllocationHandle h;
  CUdeviceptr va;
  unsigned n = 65536, k = 9;
  KERNEL(f, "add");
  CK(cu.cuMemImportFromShareableHandle(&h, (void *)(uintptr_t)atoi(fd), CU_MEM_HANDLE_TYPE_POSIX_FILE_DESCRIPTOR));
  CK(cu.cuMemAddressReserve(&va, 2 << 20, 0, 0, 0));
  CK(cu.cuMemMap(va, 2 << 20, 0, h, 0));
  CK(cu.cuMemSetAccess(va, 2 << 20, &rw, 1));
  void *a[] = {&va, &n, &k};
  CK(launch(f, n, NULL, a));
  CK(cu.cuCtxSynchronize());
  return OK;
}

/* -- textures and surfaces: block-linear memory --------------------------------------------------------- */
static int array_copy(CUarray arr, void *h, size_t w, size_t rows, size_t d, int up) {
  CUDA_MEMCPY3D c = {.WidthInBytes = w * 4, .Height = rows, .Depth = d};
  if (up) c.srcMemoryType = CU_MEMORYTYPE_HOST, c.srcHost = h, c.srcPitch = w * 4, c.srcHeight = rows, c.dstMemoryType = CU_MEMORYTYPE_ARRAY, c.dstArray = arr;
  else c.dstMemoryType = CU_MEMORYTYPE_HOST, c.dstHost = h, c.dstPitch = w * 4, c.dstHeight = rows, c.srcMemoryType = CU_MEMORYTYPE_ARRAY, c.srcArray = arr;
  CK(cu.cuMemcpy3D(&c));
  return OK;
}
static int textures(void) {
  static const unsigned size[][3] = {{1027, 513, 0}, {64, 64, 0}, {131, 67, 9}};
  for (int i = 0; i < 3; i++) {
    unsigned w = size[i][0], h = size[i][1], l = size[i][2], d = l ? l : 1, n = w * h * d;
    KERNEL(f, l ? "tex_layers" : "tex_2d");
    uint32_t *in = words(n, 61), *out = malloc(4 * n);
    CUDA_ARRAY3D_DESCRIPTOR a = {.Width = w, .Height = h, .Depth = l, .Format = CU_AD_FORMAT_UNSIGNED_INT32, .NumChannels = 1, .Flags = l ? CUDA_ARRAY3D_LAYERED : 0};
    CUarray arr;
    CUtexObject t;
    CUdeviceptr o;
    CK(cu.cuArray3DCreate(&arr, &a));
    TRY(array_copy(arr, in, w, h, d, 1));
    CUDA_RESOURCE_DESC r = {.resType = CU_RESOURCE_TYPE_ARRAY, .res.array.hArray = arr};
    CUDA_TEXTURE_DESC td = {.addressMode = {CU_TR_ADDRESS_MODE_CLAMP, CU_TR_ADDRESS_MODE_CLAMP, CU_TR_ADDRESS_MODE_CLAMP}, .filterMode = CU_TR_FILTER_MODE_POINT, .flags = CU_TRSF_READ_AS_INTEGER};
    CK(cu.cuTexObjectCreate(&t, &r, &td, NULL));
    CK(cu.cuMemAlloc(&o, 4 * (size_t)n));
    void *p[] = {&o, &t, &w, &h, &d};
    CK(launch(f, n, NULL, p));
    CK(cu.cuMemcpyDtoH(out, o, 4 * (size_t)n));
    TRY(same(out, in, n, l ? "layered texture" : "texture"));
    CK(cu.cuTexObjectDestroy(t));
    CK(cu.cuArrayDestroy(arr));
    CK(cu.cuMemFree(o));
    free(in), free(out);
  }
  return OK;
}
static int surfaces(void) {
  KERNEL(f, "surf_3d");
  unsigned w = 77, h = 45, d = 19, n = w * h * d, k = 5;
  uint32_t *g = malloc(4 * n);
  CUDA_ARRAY3D_DESCRIPTOR a = {.Width = w, .Height = h, .Depth = d, .Format = CU_AD_FORMAT_UNSIGNED_INT32, .NumChannels = 1, .Flags = CUDA_ARRAY3D_SURFACE_LDST};
  CUarray arr;
  CUsurfObject s;
  CK(cu.cuArray3DCreate(&arr, &a));
  CUDA_RESOURCE_DESC r = {.resType = CU_RESOURCE_TYPE_ARRAY, .res.array.hArray = arr};
  CK(cu.cuSurfObjectCreate(&s, &r));
  void *p[] = {&s, &w, &h, &d, &k};
  CK(launch(f, n, NULL, p));
  CK(cu.cuCtxSynchronize());
  TRY(array_copy(arr, g, w, h, d, 0));
  for (unsigned i = 0; i < n; i++)
    if (g[i] != i * 2654435761u + k) return say(FAILED, "voxel %u is %08x", i, g[i]);
  return OK;
}

static int graph(void) {
  KERNEL(f, "step");
  enum { N = 4096 };
  CUgraph g;
  CUgraphExec x;
  CUgraphNode set, one, two, copy;
  CUdeviceptr d;
  CUstream s;
  unsigned n = N, k1 = 1, k2 = 2;
  uint32_t *h;
  CK(cu.cuMemAlloc(&d, 4 * N));
  CK(cu.cuMemAllocHost((void **)&h, 4 * N));
  CK(cu.cuStreamCreate(&s, 0));
  CK(cu.cuGraphCreate(&g, 0));
  CUDA_MEMSET_NODE_PARAMS m = {.dst = d, .value = 7, .elementSize = 4, .width = N, .height = 1};
  CK(cu.cuGraphAddMemsetNode(&set, g, NULL, 0, &m, ctx));
  void *a1[] = {&d, &n, &k1}, *a2[] = {&d, &n, &k2};
  CUDA_KERNEL_NODE_PARAMS kp = {.func = f, .blockDimX = 256, .blockDimY = 1, .blockDimZ = 1, .gridDimX = N / 256, .gridDimY = 1, .gridDimZ = 1, .kernelParams = a1};
  CK(cu.cuGraphAddKernelNode(&one, g, &set, 1, &kp));
  kp.kernelParams = a2;
  CK(cu.cuGraphAddKernelNode(&two, g, &one, 1, &kp));
  CUDA_MEMCPY3D c = {.srcMemoryType = CU_MEMORYTYPE_DEVICE, .srcDevice = d, .dstMemoryType = CU_MEMORYTYPE_HOST, .dstHost = h, .WidthInBytes = 4 * N, .Height = 1, .Depth = 1};
  CK(cu.cuGraphAddMemcpyNode(&copy, g, &two, 1, &c, ctx));
  CK(cu.cuGraphInstantiate(&x, g, 0));
  for (int r = 0; r < 100; r++) {
    memset(h, 0, 4 * N);
    CK(cu.cuGraphLaunch(x, s));
    CK(cu.cuStreamSynchronize(s));
    for (int i = 0; i < N; i++)
      if (h[i] != (7 * 3 + 1) * 3 + 2) return say(FAILED, "launch %d: word %d is %u, not 68", r, i, h[i]);
  }
  CK(cu.cuGraphExecDestroy(x));
  CK(cu.cuGraphDestroy(g));
  return OK;
}

/* A loop whose end a kernel decides. */
static int graph_loop(void) {
  NEED(cu.cuGraphConditionalHandleCreate);
  CUmodule m;
  CUfunction f;
  CUgraph g;
  CUgraphExec x;
  CUgraphNode loop, body;
  CUgraphConditionalHandle c;
  CUdeviceptr left, rounds;
  unsigned got[2];
  TRY(load(&m, cond_ptx));
  CK(cu.cuModuleGetFunction(&f, m, "again"));
  CK(cu.cuMemAlloc(&left, 8));
  rounds = left + 4;
  CK(cu.cuGraphCreate(&g, 0));
  CK(cu.cuGraphConditionalHandleCreate(&c, g, ctx, 1, CU_GRAPH_COND_ASSIGN_DEFAULT));
  CUgraphNodeParams q = {.type = CU_GRAPH_NODE_TYPE_CONDITIONAL};
  q.conditional.handle = c, q.conditional.type = CU_GRAPH_COND_TYPE_WHILE, q.conditional.size = 1, q.conditional.ctx = ctx;
  CK(cu.cuGraphAddNode(&loop, g, NULL, NULL, 0, &q));
  void *a[] = {&left, &rounds, &c};
  CUDA_KERNEL_NODE_PARAMS kp = {.func = f, .blockDimX = 1, .blockDimY = 1, .blockDimZ = 1, .gridDimX = 1, .gridDimY = 1, .gridDimZ = 1, .kernelParams = a};
  CK(cu.cuGraphAddKernelNode(&body, q.conditional.phGraph_out[0], NULL, 0, &kp));
  CK(cu.cuGraphInstantiate(&x, g, 0));
  for (unsigned r = 1; r < 200; r += 33) {
    CK(cu.cuMemsetD32(left, r, 1));
    CK(cu.cuMemsetD32(rounds, 0, 1));
    CK(cu.cuGraphLaunch(x, NULL));
    CK(cu.cuCtxSynchronize());
    CK(cu.cuMemcpyDtoH(got, left, 8));
    if (got[0] || got[1] != r) return say(FAILED, "%u rounds, not %u", got[1], r);
  }
  return OK;
}

/* -- faults: the driver must name the right error, and only this program may suffer --------------------- */
static int fault(const char *name, unsigned long long extra, const int *codes) {
  KERNEL(f, name);
  CUdeviceptr d;
  CK(cu.cuMemAlloc(&d, 4096));
  CK(cu.cuMemsetD8(d, 0, 4096));
  void *a[] = {&d, &extra};
  CK(cu.cuLaunchKernel(f, 1, 1, 1, 1, 1, 1, 0, NULL, a, NULL));
  double t = now_ms();
  CUresult r = cu.cuCtxSynchronize();
  say(OK, "%s after %.0f ms", cu_name(r), now_ms() - t);
  for (int i = 0; codes[i]; i++)
    if ((int)r == codes[i]) return OK;
  return say(FAILED, "not the expected error");
}
#define FAULTS(fn, kernel, extra, ...) static int fn(void) { static const int c[] = {__VA_ARGS__, 0}; return fault(kernel, extra, c); }
/* A read, a write and an atomic operation, at an address never mapped, at NULL and in memory just freed. */
static int poke(unsigned how, int where) {
  KERNEL(f, "poke");
  CUdeviceptr out, gone;
  CK(cu.cuMemAlloc(&out, 4096));
  CK(cu.cuMemAlloc(&gone, 64 << 20)); /* large enough not to stay in a pool of the driver */
  CK(cu.cuMemsetD8(gone, 0, 64 << 20));
  CK(cu.cuMemFree(gone));
  unsigned long long at = where == 0 ? 0x123456789000ull : where == 1 ? 0 : gone + (32 << 20);
  void *a[] = {&at, &how, &out};
  CK(cu.cuLaunchKernel(f, 1, 1, 1, 1, 1, 1, 0, NULL, a, NULL));
  CUresult r = cu.cuCtxSynchronize();
  return r == CUDA_ERROR_ILLEGAL_ADDRESS ? OK : say(FAILED, "%s, not an illegal address", cu_name(r));
}
#define POKE(fn, how, where) static int fn(void) { return poke(how, where); }
POKE(bad_read, 0, 0) POKE(bad_write, 1, 0) POKE(bad_atomic, 2, 0) POKE(null_read, 0, 1) POKE(null_write, 1, 1) POKE(freed_read, 0, 2) POKE(freed_write, 1, 2)
FAULTS(failing_assert, "failing_assert", 1, CUDA_ERROR_ASSERT) /* it fails in thread n / 2, and there is one */
/* Host memory registered as read-only: a kernel may read it, a store must fail and change nothing. */
static int read_only(void) {
  KERNEL(f, "poke");
  int can = 0;
  unsigned how = 0, got = 0;
  uint32_t *h = (uint32_t *)(((uintptr_t)malloc(12288) + 4095) & ~(uintptr_t)4095);
  CUdeviceptr d, out;
  CK(cu.cuDeviceGetAttribute(&can, CU_DEVICE_ATTRIBUTE_READ_ONLY_HOST_REGISTER_SUPPORTED, dev));
  if (!can) return say(SKIPPED, "this driver registers no memory as read-only");
  for (int i = 0; i < 1024; i++) h[i] = noise((uint32_t)i);
  CK(cu.cuMemHostRegister(h, 4096, CU_MEMHOSTREGISTER_DEVICEMAP | CU_MEMHOSTREGISTER_READ_ONLY));
  CK(cu.cuMemHostGetDevicePointer(&d, h, 0));
  CK(cu.cuMemAlloc(&out, 4));
  void *a[] = {&d, &how, &out};
  CK(cu.cuLaunchKernel(f, 1, 1, 1, 1, 1, 1, 0, NULL, a, NULL));
  CK(cu.cuMemcpyDtoH(&got, out, 4));
  if (got != noise(0)) return say(FAILED, "read %08x", got);
  how = 1;
  CK(cu.cuLaunchKernel(f, 1, 1, 1, 1, 1, 1, 0, NULL, a, NULL));
  CUresult r = cu.cuCtxSynchronize();
  say(OK, "%s", cu_name(r));
  if (h[0] != noise(0)) return say(FAILED, "the store went through");
  return r != CUDA_SUCCESS ? OK : say(FAILED, "the store was lost without an error");
}
/* Other programs fault while this one computes. */
static int beside_faults(void) {
  static const char *const other[] = {"bad-write", "misaligned", "bad-write"};
  struct pure p = *pure("long-lcg");
  uint32_t *in = words(p.n, 91), *want = malloc(4 * p.n), *got = malloc(4 * p.n);
  CUdeviceptr din, out;
  CUmodule m;
  CUfunction f;
  CK(cu.cuMemAlloc(&din, 4 * p.n));
  CK(cu.cuMemAlloc(&out, 4 * p.n));
  CK(cu.cuMemcpyHtoD(din, in, 4 * p.n));
  p.expect(want, in, p.n);
  TRY(load(&m, p.ptx));
  CK(cu.cuModuleGetFunction(&f, m, "run"));
  void *a[] = {&out, &din, &p.n};
  for (int i = 0; i < 3; i++) {
    CK(cu.cuMemsetD8(out, 0, 4 * p.n));
    for (int j = 0; j < 4; j++) CK(cu.cuLaunchKernel(f, p.n / p.block, 1, 1, p.block, 1, 1, 0, NULL, a, NULL));
    char *argv[] = {(char *)self, "--one", (char *)other[i], NULL};
    if (spawn(argv, 60000)) return say(FAILED, "%s beside this program", other[i]);
    CK(cu.cuCtxSynchronize());
    CK(cu.cuMemcpyDtoH(got, out, 4 * p.n));
    TRY(same(got, want, p.n, "beside a fault"));
  }
  return OK;
}
FAULTS(misaligned, "misaligned", 0, CUDA_ERROR_MISALIGNED_ADDRESS)
FAULTS(trapped, "trapped", 0, CUDA_ERROR_LAUNCH_FAILED, CUDA_ERROR_ILLEGAL_INSTRUCTION)
FAULTS(too_deep, "too_deep", 0, CUDA_ERROR_LAUNCH_FAILED, CUDA_ERROR_HARDWARE_STACK_ERROR, CUDA_ERROR_ILLEGAL_ADDRESS)
/* The fetch of the instruction faults like a read does (GPCCLIENT_GCC, CUDA 13 on Linux and Windows). */
FAULTS(bad_call, "bad_call", 0x7ffff000, CUDA_ERROR_ILLEGAL_ADDRESS, CUDA_ERROR_INVALID_PC, CUDA_ERROR_ILLEGAL_INSTRUCTION, CUDA_ERROR_LAUNCH_FAILED)
/* Windows ends it after its timeout. On Linux nothing does: the program leaves with the card still busy. */
static int endless(void) {
#ifdef _WIN32
  static const int c[] = {CUDA_ERROR_LAUNCH_TIMEOUT, CUDA_ERROR_LAUNCH_FAILED, CUDA_ERROR_UNKNOWN, 0};
  return fault("endless", 0, c);
#else
  KERNEL(f, "endless");
  CUdeviceptr d;
  CUstream s;
  CK(cu.cuMemAlloc(&d, 4));
  CK(cu.cuMemsetD32(d, 0, 1));
  CK(cu.cuStreamCreate(&s, 0));
  void *a[] = {&d};
  CK(cu.cuLaunchKernel(f, 1, 1, 1, 1, 1, 1, 0, s, a, NULL));
  nap(1000);
  if (cu.cuStreamQuery(s) != CUDA_ERROR_NOT_READY) return say(FAILED, "it ended");
  _Exit(OK);
#endif
}

const struct test api_tests[] = {
  {"alive", alive, 0, 60}, {"jit-options", jit_options, 0, 60}, {"old-ptx", old_ptx, 0, 60}, {"link", link_two, 0, 60},
  {"many-modules", many_modules, 0, 120}, {"new-code", new_code, 0, 60}, {"big-param", big_param, 0, 60}, {"huge-param", huge_param, 0, 60},
  {"stack-limits", stack_limits, 0, 60},
  {"many-streams", many_streams, 0, 60}, {"priorities", priorities, 0, 60}, {"many-contexts", many_contexts, 0, 120},
  {"two-contexts", two_contexts, 0, 60}, {"events", events, 0, 60}, {"callbacks", callbacks, 0, 60}, {"host-flag", host_flag, 0, 30},
  {"semaphores", semaphores, 0, 30}, {"grid-sync", grid_sync, 0, 30}, {"graph", graph, 0, 60}, {"graph-loop", graph_loop, 0, 60},
  {"odd-copies", odd_copies, 0, 60}, {"copy-3d", copy_3d, 0, 60}, {"host-memory", host_memory, 0, 60}, {"shared-atomics", shared_atomics, 0, 60},
  {"virtual-memory", virtual_memory, 0, 60}, {"remap", remap, 0, 60}, {"stream-pool", stream_pool, 0, 60}, {"ipc", ipc, 0, 60},
  {"share-fd", share_fd, 0, 60}, {"textures", textures, 0, 60}, {"surfaces", surfaces, 0, 60},
  {"bad-read", bad_read, FAULT, 60}, {"bad-write", bad_write, FAULT, 60}, {"bad-atomic", bad_atomic, FAULT, 60},
  {"null-read", null_read, FAULT, 60}, {"null-write", null_write, FAULT, 60}, {"freed-read", freed_read, FAULT, 60},
  {"freed-write", freed_write, FAULT, 60}, {"read-only", read_only, FAULT, 60}, {"misaligned", misaligned, FAULT, 60},
  {"trap", trapped, FAULT, 60}, {"assert", failing_assert, FAULT, 60}, {"too-deep", too_deep, FAULT, 60}, {"bad-call", bad_call, FAULT, 60},
  {"beside-faults", beside_faults, FAULT, 120}, {"endless", endless, FAULT, 60}, {0}};
