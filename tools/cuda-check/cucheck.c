/* SPDX-License-Identifier: MIT */
/* cucheck: CUDA tests that judge themselves, one source for Linux and Windows. Each test runs in a process of its
 * own, so a fault, a crash or a hang ends that test only. See README.md. */
#include "cu.h"
#include <stdarg.h>
#ifdef _WIN32
#include <windows.h>
#else
#include <dlfcn.h>
#include <errno.h>
#include <signal.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#endif

struct cu_api cu;
CUdevice dev;
CUcontext ctx;
const char *self;

int say(int rc, const char *fmt, ...) {
  va_list a;
  va_start(a, fmt);
  printf("  %s: ", rc == SKIPPED ? "skipped" : rc ? "wrong" : "note");
  vprintf(fmt, a);
  putchar('\n');
  va_end(a);
  return rc;
}

const char *cu_name(CUresult r) {
  static char b[96];
  const char *s = "?";
  if (cu.cuGetErrorName) cu.cuGetErrorName(r, &s);
  snprintf(b, sizeof b, "%s (%d)", s ? s : "?", (int)r);
  return b;
}

uint32_t noise(uint32_t i) {
  uint32_t z = i * 0x9E3779B9u + 0x7F4A7C15u;
  z = (z ^ (z >> 16)) * 0x85EBCA6Bu;
  z = (z ^ (z >> 13)) * 0xC2B2AE35u;
  return z ^ (z >> 16);
}

#ifdef _WIN32
static void *symbol(const char *n) {
  static HMODULE h;
  if (!h) h = LoadLibraryA("nvcuda.dll");
  return h ? (void *)GetProcAddress(h, n) : NULL;
}
void nap(unsigned ms) { Sleep(ms); }
double now_ms(void) {
  LARGE_INTEGER f, c;
  QueryPerformanceFrequency(&f);
  QueryPerformanceCounter(&c);
  return 1e3 * (double)c.QuadPart / (double)f.QuadPart;
}
int spawn(char *const argv[], unsigned timeout_ms) {
  char line[4096] = "";
  for (int i = 0; argv[i]; i++) snprintf(line + strlen(line), sizeof line - strlen(line), "%s\"%s\"", i ? " " : "", argv[i]);
  STARTUPINFOA si = {.cb = sizeof si};
  PROCESS_INFORMATION pi;
  if (!CreateProcessA(NULL, line, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi)) return -2;
  DWORD code = 0;
  int rc = -1;
  if (WaitForSingleObject(pi.hProcess, timeout_ms) == WAIT_OBJECT_0) {
    GetExitCodeProcess(pi.hProcess, &code);
    rc = code <= 255 ? (int)code : -2;
  } else {
    TerminateProcess(pi.hProcess, 99);
    if (WaitForSingleObject(pi.hProcess, 30000) != WAIT_OBJECT_0) printf("  the process does not end\n");
  }
  CloseHandle(pi.hThread);
  CloseHandle(pi.hProcess);
  return rc;
}
#else
static void *symbol(const char *n) {
  static void *h;
  if (!h) h = dlopen("libcuda.so.1", RTLD_NOW);
  return h ? dlsym(h, n) : NULL;
}
void nap(unsigned ms) { nanosleep(&(struct timespec){ms / 1000, (long)(ms % 1000) * 1000000}, NULL); }
double now_ms(void) {
  struct timespec t;
  clock_gettime(CLOCK_MONOTONIC, &t);
  return 1e3 * (double)t.tv_sec + 1e-6 * (double)t.tv_nsec;
}
int spawn(char *const argv[], unsigned timeout_ms) {
  fflush(stdout);
  pid_t p = fork();
  if (p < 0) return -2;
  if (!p) {
    execv("/proc/self/exe", argv);
    _exit(127);
  }
  int st;
  double end = now_ms() + timeout_ms;
  while (waitpid(p, &st, WNOHANG) == 0) {
    if (now_ms() > end) {
      kill(p, SIGKILL);
      for (end = now_ms() + 30000; waitpid(p, &st, WNOHANG) == 0; nap(10))
        if (now_ms() > end) {
          printf("  the process does not end\n");
          break;
        }
      return -1;
    }
    nap(2);
  }
  return WIFEXITED(st) ? WEXITSTATUS(st) : -2;
}
#endif

static int start(void) {
#define CU_LOAD(f) *(void **)&cu.f = symbol(CU_STR(f));
#define CU_STR(f) CU_STR_(f)
#define CU_STR_(f) #f
  CU_FNS(CU_LOAD)
  if (!cu.cuInit) return say(FAILED, "no CUDA driver found");
  CK(cu.cuInit(0));
  const char *d = getenv("CUCHECK_DEVICE");
  CK(cu.cuDeviceGet(&dev, d ? atoi(d) : 0));
  CK(cu.cuDevicePrimaryCtxRetain(&ctx, dev));
  CK(cu.cuCtxSetCurrent(ctx));
  return OK;
}

int load(CUmodule *m, const char *ptx) {
  static char log[8192];
  CUjit_option o[] = {CU_JIT_ERROR_LOG_BUFFER, CU_JIT_ERROR_LOG_BUFFER_SIZE_BYTES};
  void *v[] = {log, (void *)(uintptr_t)sizeof log};
  log[0] = 0;
  CUresult r = cu.cuModuleLoadDataEx(m, ptx, 2, o, v);
  return r == CUDA_SUCCESS ? OK : say(FAILED, "loading the PTX: %s\n%s", cu_name(r), log);
}

/* A kernel run(out, in, n) against its twin on the CPU, with the usual n and with an uneven one. */
int run_pure(const struct pure *p) {
  enum { GUARD = 1024 };
  CUmodule m;
  CUfunction f;
  if (p->heap) CK(cu.cuCtxSetLimit(CU_LIMIT_MALLOC_HEAP_SIZE, p->heap));
  if (p->stack) CK(cu.cuCtxSetLimit(CU_LIMIT_STACK_SIZE, p->stack));
  if (load(&m, p->ptx)) return FAILED;
  CK(cu.cuModuleGetFunction(&f, m, "run"));
  size_t words = p->n + GUARD;
  uint32_t *in = malloc(4 * words), *want = calloc(words, 4), *got = malloc(4 * words);
  if (!in || !want || !got) return say(FAILED, "no memory");
  for (size_t i = 0; i < words; i++) in[i] = noise((uint32_t)i);
  CUdeviceptr din, dout;
  CK(cu.cuMemAlloc(&din, 4 * words));
  CK(cu.cuMemAlloc(&dout, 4 * words));
  CK(cu.cuMemcpyHtoD(din, in, 4 * words));
  for (int pass = 0; pass < 2; pass++) {
    unsigned n = pass ? (p->n / 2) | 1 : p->n;
    memset(want, 0, 4 * (size_t)n);
    memset(want + n, 0xA5, 4 * (words - n)); /* what a kernel must leave alone */
    CK(cu.cuMemsetD8(dout, 0xA5, 4 * words));
    CK(cu.cuMemsetD32(dout, 0, n));
    p->expect(want, in, n);
    void *a[] = {&dout, &din, &n};
    CK(cu.cuLaunchKernel(f, (n + p->block - 1) / p->block, 1, 1, p->block, 1, 1, 0, NULL, a, NULL));
    CK(cu.cuCtxSynchronize());
    CK(cu.cuMemcpyDtoH(got, dout, 4 * words));
    for (size_t i = 0; i < words; i++)
      if (got[i] != want[i]) return say(FAILED, "n=%u: word %zu is %08x, not %08x", n, i, got[i], want[i]);
  }
  CK(cu.cuMemFree(din));
  CK(cu.cuMemFree(dout));
  CK(cu.cuModuleUnload(m));
  return OK;
}

const struct pure *pure(const char *name) {
  for (const struct pure *p = pures; p->name; p++)
    if (!strcmp(p->name, name)) return p;
  return NULL;
}

static int run_one(const char *name) {
  int rc = start();
  if (rc) return rc;
  if (pure(name)) return run_pure(pure(name));
  for (const struct test *t = api_tests; t->name; t++)
    if (!strcmp(t->name, name)) return t->run();
  return say(FAILED, "no such test");
}

static int info(void) {
  char name[128] = "";
  int v = 0, a = 0, b = 0;
  size_t mem = 0;
  if (start()) return FAILED;
  cu.cuDriverGetVersion(&v);
  cu.cuDeviceGetName(name, sizeof name, dev);
  cu.cuDeviceGetAttribute(&a, CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR, dev);
  cu.cuDeviceGetAttribute(&b, CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MINOR, dev);
  cu.cuDeviceTotalMem(&mem, dev);
  printf("%s, sm_%d%d, %zu MiB, driver CUDA %d.%d\n", name, a, b, mem >> 20, v / 1000, v % 1000 / 10);
  return OK;
}

static int count[3];
static double child(const char *flag, const char *name, unsigned timeout_s, int *rc) {
  double t = now_ms();
  char *argv[] = {(char *)self, (char *)flag, (char *)name, NULL};
  *rc = spawn(argv, timeout_s * 1000);
  return now_ms() - t;
}
static void judge(const char *name, int flags, unsigned timeout_s) {
  int rc, alive;
  double ms = child("--one", name, timeout_s, &rc);
  const char *w[] = {"ok", "FAIL", "skip"};
  if (rc == -1) printf("  wrong: no end after %u s\n", timeout_s);
  if (rc == -2) printf("  wrong: the process crashed\n");
  if (rc < 0 || rc > 2) rc = FAILED;
  if (flags & FAULT) { /* the card must work for the next program */
    child("--one", "alive", 60, &alive);
    if (alive) printf("  wrong: the card does not work after it\n"), rc = FAILED;
  }
  count[rc]++;
  printf("CASE %s %s %.0f ms\n", name, w[rc], ms);
  fflush(stdout);
}

int main(int argc, char **argv) {
  int faults = 0, list = 0, named = 0, repeat = 1;
  self = argv[0];
  setvbuf(stdout, NULL, _IONBF, 0);
  if (argc == 3 && !strcmp(argv[1], "--one")) return run_one(argv[2]);
  if (argc == 3 && !strcmp(argv[1], "--ipc")) return start() ? FAILED : ipc_child(argv[2]);
  if (argc == 3 && !strcmp(argv[1], "--fd")) return start() ? FAILED : fd_child(argv[2]);
  if (argc == 3 && !strcmp(argv[1], "--info")) return info();
  if (argc >= 2 && !strcmp(argv[1], "--bench")) return info() ? FAILED : bench(argc == 3 ? argv[2] : NULL);
  for (int i = 1; i < argc; i++) {
    if (!strcmp(argv[i], "--faults")) faults = 1;
    else if (!strcmp(argv[i], "--list")) list = 1;
    else if (!strcmp(argv[i], "--repeat") && i + 1 < argc) repeat = atoi(argv[++i]);
    else if (argv[i][0] == '-') return fprintf(stderr, "cucheck [--list] [--faults] [--repeat N] [test...] | --bench [--meet|PART]\n"), 2;
    else named++;
  }
  int rc = 0;
  if (!list) child("--info", "-", 60, &rc);
  if (rc) return printf("CUCHECK no card\n"), 1;
  for (int k = 0; k < repeat; k++) {
    for (int pass = 0; pass < 2; pass++) /* the kernels, then the tests of the API; those that fault are the last of them */
      for (int j = 0;; j++) {
        const struct pure *p = pass ? NULL : &pures[j];
        const struct test *t = &api_tests[pass ? j : 0];
        if (pass ? !t->name : !p->name) break;
        const char *n = pass ? t->name : p->name;
        int flags = pass ? t->flags : 0, hit = !named;
        for (int i = 1; i < argc; i++) hit |= !strcmp(argv[i], n);
        if (!hit || ((flags & FAULT) && !faults && !list)) continue;
        if (list) printf("%s%s\n", n, flags & FAULT ? " (--faults)" : "");
        else judge(n, flags, pass ? t->timeout_s : 60);
      }
  }
  if (list) return 0;
  printf("CUCHECK %d ok, %d failed, %d skipped\n", count[OK], count[FAILED], count[SKIPPED]);
  return count[FAILED] || !count[OK];
}
