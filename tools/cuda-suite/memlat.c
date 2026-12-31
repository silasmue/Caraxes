// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
/* memlat <blocks> <MiB> <cycles>: allocate <blocks> times, free them in reverse; median and p90 of both. */
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <cuda.h>
#include "meet.h"
static double us(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1e6 + t.tv_nsec / 1e3; }
static int cmp(const void *a, const void *b) { double x = *(double *)a, y = *(double *)b; return (x > y) - (x < y); }
int main(int c, char **v) {
	if (c < 4) return 1;
	int n = atoi(v[1]), cyc = atoi(v[3]), k = 0; size_t mib = atoi(v[2]);
	CUdevice d; CUcontext x; CUdeviceptr *p = calloc(n, sizeof *p);
	double *a = malloc(8 * n * cyc), *f = malloc(8 * n * cyc);
	if (cuInit(0) || cuDeviceGet(&d, 0) || cuDevicePrimaryCtxRetain(&x, d) || cuCtxSetCurrent(x)) return 1;
	meet(); double st = us();
	for (int i = 0; i < cyc && !(secs() && us() - st > secs() * 1e6); i++, k += n) {
		for (int j = 0; j < n; j++) { double t = us(); if (cuMemAlloc(&p[j], mib << 20)) return 2; a[k + j] = us() - t; }
		for (int j = n - 1; j >= 0; j--) { double t = us(); if (cuMemFree(p[j])) return 3; f[k + j] = us() - t; }
	}
	qsort(a, k, 8, cmp); qsort(f, k, 8, cmp);
	printf("MEMLAT blocks=%d mib=%zu cycles=%d alloc_med_us=%.1f p90=%.1f free_med_us=%.1f p90=%.1f\n", n, mib, k / n, a[k / 2], a[k * 9 / 10], f[k / 2], f[k * 9 / 10]);
	return 0;
}
