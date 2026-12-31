/* SPDX-License-Identifier: MIT */
/* cucheck --bench: the speed of what CUDA programs do all the time, the same sections on every system. Every section
 * has a slot of its own. With --meet the first one starts with the next full minute, so that two programs, on the host
 * or in two guests with a correct clock, always measure the same section at the same time. With the name of a part only that
 * part runs. */
#include "cu.h"
#include <time.h>
#ifdef _WIN32
#include <windows.h>
static double wall_ms(void) {
  FILETIME t;
  GetSystemTimePreciseAsFileTime(&t);
  return (double)(((unsigned long long)t.dwHighDateTime << 32 | t.dwLowDateTime) / 10) / 1e3;
}
#else
static double wall_ms(void) {
  struct timespec t;
  clock_gettime(CLOCK_REALTIME, &t);
  return 1e3 * (double)t.tv_sec + 1e-6 * (double)t.tv_nsec;
}
#endif

enum { SLOT = 2000, WORK = 1500, MOST = 20000, MB = 1 << 20 };
extern const char bench_ptx[];
static double first_slot, stop; /* on the clock of now_ms(); first_slot 0: no meeting */
static int slot;

/* Waits for the slot of the next section. What a section prepares, it prepares before. */
static void begin(void) {
  if (first_slot != 0) {
    double at = first_slot + slot * (double)SLOT;
    if (now_ms() > at + 50) say(OK, "slot %d starts %.0f ms late", slot, now_ms() - at);
    while (now_ms() < at) nap(at - now_ms() > 3 ? (unsigned)(at - now_ms()) - 2 : 0);
  }
  slot++;
  stop = now_ms() + WORK;
}

struct times { double v[MOST]; int n; };
static struct times one, two;
static int more(void) { return now_ms() < stop && one.n < MOST; }
static void put(struct times *t, double v) { if (t->n < MOST) t->v[t->n++] = v; }
static int order(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return (x > y) - (x < y); }
/* The median and the tenth and ninetieth part of a hundred; rate: v is work / ms. */
static void report(struct times *t, const char *name, const char *unit) {
  qsort(t->v, (size_t)t->n, sizeof *t->v, order);
  if (t->n) printf("BENCH %-26s %10.4g %-9s [%.4g %.4g] n=%d\n", name, t->v[t->n / 2], unit, t->v[t->n / 10], t->v[t->n * 9 / 10], t->n);
  t->n = 0;
}

static CUmodule mod;
#define KERNEL(f, name) CUfunction f; CK(cu.cuModuleGetFunction(&f, mod, name))
#define ARGS(...) (void *[]){__VA_ARGS__}
#define GO(f, threads, ...) CK(cu.cuLaunchKernel(f, ((threads) + 255) / 256, 1, 1, 256, 1, 1, 0, NULL, ARGS(__VA_ARGS__), NULL))
#define SYNC() CK(cu.cuCtxSynchronize())

static int programs(void) { /* a whole program: start, one kernel, end */
  char *argv[] = {(char *)self, "--one", "alive", NULL};
  for (begin(); more();) {
    double t = now_ms();
    if (spawn(argv, 60000)) return say(FAILED, "the program failed");
    put(&one, now_ms() - t);
  }
  report(&one, "program", "ms");
  for (begin(); more();) {
    CUcontext c;
    double t = now_ms();
    CK(cu.cuCtxCreate(&c, NULL, 0, dev));
    double u = now_ms();
    CK(cu.cuCtxDestroy(c));
    put(&one, u - t), put(&two, now_ms() - u);
    CK(cu.cuCtxSetCurrent(ctx));
  }
  report(&one, "context-create", "ms"), report(&two, "context-destroy", "ms");
  return OK;
}

static int launches(void) {
  enum { K = 256 };
  KERNEL(f, "empty");
  GO(f, 1, NULL);
  SYNC();
  for (begin(); more();) {
    double t = now_ms();
    for (int i = 0; i < K; i++) GO(f, 1, NULL);
    put(&one, 1e3 * (now_ms() - t) / K);
    SYNC();
    put(&two, 1e3 * (now_ms() - t) / K);
  }
  report(&one, "launch", "us"), report(&two, "launch-queue-of-256", "us");
  for (begin(); more();) {
    double t = now_ms();
    GO(f, 1, NULL);
    SYNC();
    put(&one, 1e3 * (now_ms() - t));
  }
  report(&one, "launch-and-wait", "us");
  CUcontext c;
  CUmodule m;
  CUfunction g;
  CK(cu.cuCtxCreate(&c, NULL, CU_CTX_SCHED_BLOCKING_SYNC, dev));
  if (load(&m, bench_ptx)) return FAILED;
  CK(cu.cuModuleGetFunction(&g, m, "empty"));
  for (begin(); more();) {
    double t = now_ms();
    GO(g, 1, NULL);
    SYNC();
    put(&one, 1e3 * (now_ms() - t));
  }
  report(&one, "launch-and-sleep", "us");
  CK(cu.cuCtxDestroy(c));
  CK(cu.cuCtxSetCurrent(ctx));
  return OK;
}

static int allocations(void) {
  static const struct { size_t size; const char *a, *f; } k[] = {{MB, "alloc-1M", "free-1M"}, {64 * MB, "alloc-64M", "free-64M"}};
  for (int i = 0; i < 2; i++) {
    for (begin(); more();) {
      CUdeviceptr d;
      double t = now_ms();
      CK(cu.cuMemAlloc(&d, k[i].size));
      double u = now_ms();
      CK(cu.cuMemFree(d));
      put(&one, 1e3 * (u - t)), put(&two, 1e3 * (now_ms() - u));
    }
    report(&one, k[i].a, "us"), report(&two, k[i].f, "us");
  }
  return OK;
}

static int copies(void) {
  enum { BIG = 64 * MB, SMALL = 4096 };
  void *pinned, *plain = malloc(BIG);
  CUdeviceptr d, e;
  CK(cu.cuMemAllocHost(&pinned, BIG));
  CK(cu.cuMemAlloc(&d, 2 * (size_t)BIG));
  CK(cu.cuMemAlloc(&e, 2 * (size_t)BIG));
  if (!plain) return say(FAILED, "no memory");
  memset(plain, 1, BIG), memset(pinned, 1, BIG);
  CK(cu.cuMemsetD8(d, 1, 2 * (size_t)BIG));
  static const struct { int host, down; size_t size; const char *name; } k[] = {
    {1, 0, SMALL, "to-card-4K"}, {1, 1, SMALL, "to-host-4K"}, {1, 0, BIG, "to-card-pinned"}, {1, 1, BIG, "to-host-pinned"},
    {0, 0, BIG, "to-card-pageable"}, {0, 1, BIG, "to-host-pageable"}};
  for (int i = 0; i < 6; i++) {
    void *h = k[i].host ? pinned : plain;
    for (begin(); more();) {
      double t = now_ms();
      if (k[i].down) CK(cu.cuMemcpyDtoH(h, d, k[i].size));
      else CK(cu.cuMemcpyHtoD(d, h, k[i].size));
      SYNC();
      t = now_ms() - t;
      put(&one, k[i].size == SMALL ? 1e3 * t : 1e-6 * BIG / t);
    }
    report(&one, k[i].name, k[i].size == SMALL ? "us" : "GB/s");
  }
  for (begin(); more();) {
    double t = now_ms();
    for (int i = 0; i < 8; i++) CK(cu.cuMemcpyDtoD(e, d, 2 * (size_t)BIG));
    SYNC();
    put(&one, 1e-6 * 16 * BIG / (now_ms() - t));
  }
  report(&one, "on-the-card", "GB/s");
  CK(cu.cuMemFree(d));
  CK(cu.cuMemFree(e));
  CK(cu.cuMemFreeHost(pinned));
  free(plain);
  return OK;
}

static int kernels(void) {
  enum { T = 1 << 20, ROUNDS = 1 << 15, W = 32 * MB };
  KERNEL(mad, "mad");
  KERNEL(triad, "triad");
  KERNEL(gather, "gather");
  KERNEL(add, "add");
  CUdeviceptr d[3];
  for (int i = 0; i < 3; i++) {
    CK(cu.cuMemAlloc(&d[i], 4 * (size_t)W));
    CK(cu.cuMemsetD32(d[i], 0x9E3779B1u * (unsigned)i, W));
  }
  unsigned rounds = ROUNDS, n = W, mask = W - 1, steps = 64, few = 1024, k = 1;
  float a = 0.25f;
  for (begin(); more();) {
    double t = now_ms();
    GO(mad, T, &d[0], &rounds, &a);
    SYNC();
    put(&one, 1e-9 * 2 * T * ROUNDS / (now_ms() - t)); /* 1e9 operations / ms are 1e12 / s */
  }
  report(&one, "multiply-add", "TFLOP/s");
  for (begin(); more();) {
    double t = now_ms();
    for (int i = 0; i < 8; i++) GO(triad, W, &d[0], &d[1], &d[2], &n);
    SYNC();
    put(&one, 1e-6 * 8 * 12 * W / (now_ms() - t));
  }
  report(&one, "triad", "GB/s");
  for (begin(); more();) {
    double t = now_ms();
    GO(gather, T, &d[0], &d[1], &mask, &steps);
    SYNC();
    put(&one, 1e-6 * T * 64 / (now_ms() - t)); /* 1e6 reads / ms are 1e9 / s */
  }
  report(&one, "random-reads", "G/s");
  uint32_t *h = calloc(few, 4);
  if (!h) return say(FAILED, "no memory");
  for (begin(); more();) { /* a step of a small reinforcement learning loop: data in, a kernel, the answer back */
    double t = now_ms();
    for (int i = 0; i < 16; i++) {
      CK(cu.cuMemcpyHtoD(d[0], h, 4 * few));
      GO(add, few, &d[0], &few, &k);
      CK(cu.cuMemcpyDtoH(h, d[0], 4 * few));
    }
    put(&one, 16e3 / (now_ms() - t));
  }
  report(&one, "round-trips", "1/s");
  if (h[few - 1] % 16) return say(FAILED, "the round trips lost one");
  for (int i = 0; i < 3; i++) CK(cu.cuMemFree(d[i]));
  free(h);
  return OK;
}

static int managed(void) {
  enum { W = 32 * MB };
  KERNEL(add, "add");
  CUdeviceptr d;
  unsigned n = W, k = 1;
  for (begin(); more();) { /* the first write to new memory, on the card */
    CK(cu.cuMemAllocManaged(&d, 4 * (size_t)W, CU_MEM_ATTACH_GLOBAL));
    double t = now_ms();
    GO(add, W, &d, &n, &k);
    SYNC();
    put(&one, now_ms() - t);
    CK(cu.cuMemFree(d));
  }
  report(&one, "managed-first-touch-128M", "ms");
  CK(cu.cuMemAllocManaged(&d, 4 * (size_t)W, CU_MEM_ATTACH_GLOBAL));
  uint32_t *h = (uint32_t *)(uintptr_t)d, sum = 0;
  memset(h, 0, 4 * (size_t)W);
  for (begin(); more();) { /* there and back: the card changes all of it, the CPU reads every page */
    double t = now_ms();
    GO(add, W, &d, &n, &k);
    SYNC();
    double u = now_ms();
    for (size_t i = 0; i < W; i += 1024) sum += h[i];
    put(&one, u - t), put(&two, now_ms() - u);
  }
  if (!sum || h[W - 1024] != h[0]) return say(FAILED, "the managed memory is wrong");
  report(&one, "managed-to-card-128M", "ms"), report(&two, "managed-to-host-128M", "ms");
  CK(cu.cuMemFree(d));
  return OK;
}

int bench(const char *how) { /* how: NULL, "--meet" or the name of the only part to run */
  static const char *const names[] = {"programs", "launches", "allocations", "copies", "kernels", "managed"};
  int meet = how && !strcmp(how, "--meet"), only = -1;
  if (how && !meet) {
    for (int i = 0; i < 6; i++) if (!strcmp(how, names[i])) only = i;
    if (only < 0) return say(FAILED, "no part %s", how);
  }
  if (load(&mod, bench_ptx)) return FAILED;
  if (meet) {
    double w = wall_ms(), wait = 60000 - (double)((unsigned long long)w % 60000);
    first_slot = now_ms() + wait + (wait < 2000 ? 60000 : 0);
  }
  static int (*const part[])(void) = {programs, launches, allocations, copies, kernels, managed};
  static const int slots[] = {2, 3, 2, 7, 4, 2};
  int rc = OK, at = 0;
  for (int i = 0; i < 6; i++) {
    if (only >= 0 && i != only) continue;
    slot = at;
    one.n = two.n = 0;
    CK(cu.cuCtxSetCurrent(ctx));
    rc |= part[i](); /* one part that fails does not end the others, and they keep their slots */
    at += slots[i];
  }
  printf("BENCH-END %s\n", rc ? "FAIL" : "ok");
  return rc;
}
