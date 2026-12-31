// SPDX-License-Identifier: MIT
// kvmstat.so: LD_PRELOAD for a VMM. Writes KVM's own statistics of every vCPU to $KVMSTAT, once a second: exits, interrupts, halts.
// The VMM is not changed. The descriptor is taken as the vCPU is made, for a running one holds its lock: start the VMM with --seccomp false.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <linux/kvm.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

enum { MAX = 64, NAMES = 128 };
static _Atomic int vcpu[MAX]; static _Atomic int count;
static int (*next)(int, unsigned long, ...);

int ioctl(int fd, unsigned long req, ...) {
  va_list a; va_start(a, req); void *p = va_arg(a, void *); va_end(a);
  if (!next) next = (int (*)(int, unsigned long, ...))dlsym(RTLD_NEXT, "ioctl");
  int r = next(fd, req, p);
  if (r >= 0 && (unsigned)req == (unsigned)KVM_CREATE_VCPU) { int i = count; if (i < MAX) { vcpu[i] = next(r, KVM_GET_STATS_FD, NULL) + 1; count = i + 1; } }
  return r;
}

static struct one { int fd; struct kvm_stats_header h; int n; struct { char name[64]; unsigned off, size; uint64_t was; } s[NAMES]; } st[MAX];
static int open_one(struct one *o, int fd) {
  o->fd = fd; if (o->fd < 0) return -1;
  if (pread(o->fd, &o->h, sizeof o->h, 0) != sizeof o->h) return -1;
  size_t d = sizeof(struct kvm_stats_desc) + o->h.name_size; char *b = malloc(d);
  for (unsigned i = 0; i < o->h.num_desc && o->n < NAMES; i++) {
    if (pread(o->fd, b, d, o->h.desc_offset + i * d) != (ssize_t)d) break;
    struct kvm_stats_desc *k = (void *)b; if (k->size != 1 || (k->flags & KVM_STATS_TYPE_MASK) != KVM_STATS_TYPE_CUMULATIVE) continue;
    snprintf(o->s[o->n].name, 64, "%s", k->name); o->s[o->n].off = o->h.data_offset + k->offset; o->n++; }
  free(b); return 0;
}

static void *run(void *f) {
  int have = 0; char *path = f;
  for (;;) { sleep(1);
    for (; have < count && have < MAX; have++) if (open_one(st + have, vcpu[have] - 1)) { FILE *o = fopen(path, "a"); if (o) fprintf(o, "vCPU %d: no statistics\n", have), fclose(o); }
    if (!have) continue;
    static uint64_t sum[NAMES], top[NAMES]; memset(sum, 0, sizeof sum); int best = 0; uint64_t most = 0; static uint64_t d[MAX][NAMES];
    for (int i = 0; i < have; i++) { uint64_t e = 0; for (int k = 0; k < st[i].n; k++) { uint64_t v = 0; if (pread(st[i].fd, &v, 8, st[i].s[k].off) != 8) v = st[i].s[k].was; d[i][k] = v - st[i].s[k].was; st[i].s[k].was = v; sum[k] += d[i][k]; if (!strcmp(st[i].s[k].name, "exits")) e = d[i][k]; }
      if (e > most) most = e, best = i; }
    memcpy(top, d[best], sizeof top); FILE *o = fopen(path, "a"); if (!o) continue; char t[16]; time_t n = time(NULL); strftime(t, sizeof t, "%T", localtime(&n));
    fprintf(o, "%s all", t); for (int k = 0; k < st[0].n; k++) if (sum[k]) fprintf(o, " %s=%lu", st[0].s[k].name, sum[k]);
    fprintf(o, "\n%s vcpu%d", t, best); for (int k = 0; k < st[0].n; k++) if (top[k]) fprintf(o, " %s=%lu", st[0].s[k].name, top[k]); fprintf(o, "\n"); fclose(o); } return NULL;
}

__attribute__((constructor)) static void start(void) {
  next = (int (*)(int, unsigned long, ...))dlsym(RTLD_NEXT, "ioctl"); const char *f = getenv("KVMSTAT"); pthread_t t;
  if (f && *f && !pthread_create(&t, NULL, run, strdup(f))) pthread_detach(t);
}
