// SPDX-License-Identifier: MIT
// guestlat: what the small things of a Windows system cost, in ns, as the median of 31 rounds: clocks, exits, calls into the kernel, page faults, wake-ups.
#include <windows.h>
#include <intrin.h>
#include <stdio.h>
#include <stdlib.h>

static double tick; // ns of one TSC tick
static int up(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return (x > y) - (x < y); }
#define LAT(name, n, ...) do { double r[31]; for (int k = 0; k < 31; k++) { unsigned __int64 t = __rdtsc(); for (int i = 0; i < (n); i++) { __VA_ARGS__; } r[k] = (double)(__rdtsc() - t) * tick / (n); } \
  qsort(r, 31, sizeof *r, up); printf("    LAT %-22s %9.1f ns  [%.1f %.1f]\n", name, r[15], r[3], r[27]); } while (0)
static HANDLE ping, pong; static volatile LONG over, turn;
static DWORD WINAPI other(void *p) { (void)p; while (WaitForSingleObject(ping, INFINITE) == 0 && !over) SetEvent(pong); return 0; }
static DWORD WINAPI spinner(void *p) { (void)p; while (!over) if (turn == 1) turn = 0; return 0; }

int main(void) {
  LARGE_INTEGER f, a, b; QueryPerformanceFrequency(&f); QueryPerformanceCounter(&a); unsigned __int64 t = __rdtsc(); do QueryPerformanceCounter(&b); while (b.QuadPart - a.QuadPart < f.QuadPart / 5);
  tick = 1e9 * (double)(b.QuadPart - a.QuadPart) / (double)f.QuadPart / (double)(__rdtsc() - t); printf("    LAT TSC %.0f MHz, QPC %lld Hz\n", 1e3 / tick, f.QuadPart);
  int id[4]; unsigned aux; volatile unsigned __int64 sink = 0; FILETIME ft; SYSTEM_INFO si; GetSystemInfo(&si);
  LAT("rdtsc", 10000, sink += __rdtsc()); LAT("rdtscp", 10000, sink += __rdtscp(&aux)); LAT("cpuid (an exit)", 300, __cpuid(id, 0));
  LAT("QueryPerformanceCounter", 10000, QueryPerformanceCounter(&b)); LAT("precise system time", 10000, GetSystemTimePreciseAsFileTime(&ft)); LAT("GetTickCount64", 10000, sink += GetTickCount64());
  LAT("syscall (SwitchToThread)", 2000, SwitchToThread()); LAT("syscall (bad handle)", 2000, FlushFileBuffers((HANDLE)(ULONG_PTR)0x7ff4)); HANDLE e = CreateEventW(NULL, FALSE, FALSE, NULL); LAT("SetEvent and wait", 2000, SetEvent(e); WaitForSingleObject(e, 0));
  LAT("malloc and free 256", 10000, void *volatile p = malloc(256); free(p));
  LAT("page fault", 512, static char *m; static int n; if (!m || n == 512) { m = VirtualAlloc(NULL, 512 * 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE); n = 0; } m[4096 * n++] = 1);
  char *x = malloc(1 << 26), *y = malloc(1 << 26); memset(x, 1, 1 << 26); memset(y, 1, 1 << 26); LAT("copy 64 MiB, per KiB", 1, memcpy(y, x, 1 << 26)); printf("    LAT (the line above: divide by 65536)\n");
  unsigned long long h = 1; LAT("256 steps of xorshift", 2000, for (int k = 0; k < 256; k++) { h ^= h << 13; h ^= h >> 7; h ^= h << 17; }); sink += h; // no memory, no kernel: the core's own pace
  unsigned *ring = (unsigned *)x; enum { N = 1 << 24 }; for (unsigned i = 0; i < N; i++) ring[i] = i; for (unsigned i = N - 1; i > 0; i--) { h ^= h << 13; h ^= h >> 7; h ^= h << 17; unsigned j = (unsigned)(h % i), s = ring[i]; ring[i] = ring[j]; ring[j] = s; }
  unsigned at = 0; LAT("random read in 64 MiB", 20000, at = ring[at]); sink += at;
  ping = CreateEventW(NULL, FALSE, FALSE, NULL); pong = CreateEventW(NULL, FALSE, FALSE, NULL); HANDLE w = CreateThread(NULL, 0, other, NULL, 0, NULL); LAT("wake a thread and back", 300, SetEvent(ping); WaitForSingleObject(pong, INFINITE));
  over = 1; SetEvent(ping); WaitForSingleObject(w, 1000); over = 0; w = CreateThread(NULL, 0, spinner, NULL, 0, NULL); LAT("spin to a core and back", 2000, turn = 1; while (turn) {}); over = 1; WaitForSingleObject(w, 1000);
  LAT("Sleep(1)", 20, Sleep(1)); return (int)(sink & 0);
}
