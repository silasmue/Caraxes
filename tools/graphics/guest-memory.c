// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
// LD_PRELOAD: a native program with the memory attributes the emulated device gives a guest.
// GUEST_MEMORY is a comma list, default "volatile":
//   volatile      every GPU mapping of system memory the driver asked GPU cacheable for gets
//                 NVOS46_FLAGS_GPU_CACHEABLE_NO (the device with CARAXES_SYSMEM_GPU_CACHE=0);
//   uncompressed  no allocation asks for compression (the device with CARAXES_COMPRESSION=off).
// Both only take something away: no cache maintenance and no clear becomes missing. Build:
// cc -O2 -Wall -shared -fPIC -o guest-memory.so guest-memory.c. Counts at exit on stderr.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>

enum {
    ESC_VID_HEAP_CONTROL = 0x4a, ESC_MAP_MEMORY_DMA = 0x57,  // nv_escape.h
    ALLOC_SIZE = 2,                    // NVOS32 function
    COMPR = 3 << 12,                   // NVOS32_ATTR_COMPR
    SLOTS = 1 << 16,
};

// The memory handles seen, `client << 32 | handle`, and whether each is cacheable system memory.
static uint64_t keys[SLOTS];
static uint8_t cacheable[SLOTS];
static unsigned maps, lost, allocs;
static uint64_t bytes;
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;

static int asked(const char *what)
{
    const char *v = getenv("GUEST_MEMORY");
    return strstr(v ? v : "volatile", what) != NULL;
}

static int slot(uint32_t client, uint32_t handle)
{
    uint64_t key = (uint64_t)client << 32 | handle;
    uint32_t at = (uint32_t)((key * UINT64_C(0x9e3779b97f4a7c15)) >> 48);
    for (int i = 0; i < 64; i++, at = (at + 1) % SLOTS) {
        if (!keys[at]) keys[at] = key;
        if (keys[at] == key) return (int)at;
    }
    lost++;
    return -1;
}

int ioctl(int fd, unsigned long request, ...)
{
    static int (*next)(int, unsigned long, void *);
    if (!next) next = (int (*)(int, unsigned long, void *))dlsym(RTLD_NEXT, "ioctl");
    va_list ap;
    va_start(ap, request);
    void *arg = va_arg(ap, void *);
    va_end(ap);
    unsigned nr = _IOC_TYPE(request) == 'F' ? _IOC_NR(request) : 0;
    uint32_t *w = arg;
    // NVOS32: hRoot 0, function 2, status 5, hMemory 11, attr 14, attr2 36 (32-bit words).
    int alloc = nr == ESC_VID_HEAP_CONTROL && _IOC_SIZE(request) >= 184 && w[2] == ALLOC_SIZE;
    if (alloc && (w[14] & COMPR) && asked("uncompressed")) {
        w[14] &= ~(uint32_t)COMPR;
        __atomic_add_fetch(&allocs, 1, __ATOMIC_RELAXED);
    }
    if (nr == ESC_MAP_MEMORY_DMA && _IOC_SIZE(request) >= 64 && asked("volatile")) {
        // NVOS46: hClient 0, hMemory 3, length 6, flags 8; GPU_CACHEABLE is 18:17.
        pthread_mutex_lock(&lock);
        int at = slot(w[0], w[3]);
        if (at >= 0 && cacheable[at]) {
            w[8] = (w[8] & ~(3u << 17)) | 2u << 17;
            maps++;
            bytes += *(uint64_t *)(void *)(w + 6);
        }
        pthread_mutex_unlock(&lock);
    }
    int r = next(fd, request, arg);
    if (alloc && !r && !w[5]) {
        // LOCATION (attr 26:25) is 1 for PCI, GPU_CACHEABLE (attr2 3:2) 1 for YES.
        pthread_mutex_lock(&lock);
        int at = slot(w[0], w[11]);
        if (at >= 0) cacheable[at] = (w[14] >> 25 & 3) == 1 && (w[36] >> 2 & 3) == 1;
        pthread_mutex_unlock(&lock);
    }
    return r;
}

__attribute__((destructor)) static void report(void)
{
    if (maps || lost || allocs)
        fprintf(stderr, "guest-memory: %u map(s) of %llu KiB made volatile, %u handle(s) lost, "
                "%u allocation(s) made uncompressed\n", maps, (unsigned long long)(bytes >> 10), lost, allocs);
}
