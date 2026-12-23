// SPDX-License-Identifier: GPL-2.0-only
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
/*
 * lkvm-test: checks /dev/leandro_kvm with throwaway VMs, and times a register access.
 *
 * Needs /dev/kvm and the module, no GPU. Run it in a VM first: a bug in the module takes down the
 * kernel it is loaded in.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/kvm.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "leandro_kvm.h"

#define DIE(what) do { fprintf(stderr, "%s:%d %s: %s\n", __FILE__, __LINE__, what, strerror(errno)); exit(1); } while (0)
#define CHECK(c) do { if (!(c)) { printf("FAIL %s:%d %s\n", __func__, __LINE__, #c); failed++; } } while (0)
#define LOAD(p) __atomic_load_n(&(p), __ATOMIC_ACQUIRE)
#define STORE(p, v) __atomic_store_n(&(p), (v), __ATOMIC_RELEASE)
static int failed;

/* ---- a VM whose vCPUs do nothing but access one register ---- */
#define RAM (4u << 20)
#define MMIO 0x10000000ull
#define NMAX 20000
struct params { uint64_t n, mmio, samples, write, last, tag; };

/* rdi = params: n times one timed 32-bit access; a store carries tag + 1, 2, 3, ... */
extern const char guest_start[], guest_end[];
asm(".pushsection .rodata\nguest_start:\n"
    "  mov 0(%rdi), %r8\n  mov 8(%rdi), %r9\n  mov 16(%rdi), %r11\n  mov 24(%rdi), %r13\n  mov 40(%rdi), %r14\n  mov $1, %rbx\n"
    "1:lfence\n  rdtsc\n  lfence\n  shl $32, %rdx\n  or %rdx, %rax\n  mov %rax, %rbp\n"
    "  test %r13, %r13\n  jnz 2f\n  mov (%r9), %r12d\n  jmp 3f\n"
    "2:lea (%r14,%rbx), %eax\n  mov %eax, (%r9)\n"
    "3:lfence\n  rdtsc\n  shl $32, %rdx\n  or %rdx, %rax\n  sub %rbp, %rax\n  mov %rax, (%r11,%rbx,8)\n"
    "  inc %rbx\n  cmp %r8, %rbx\n  jbe 1b\n  mov %r12, 32(%rdi)\n  hlt\nguest_end:\n.popsection\n");

struct vm { int fd, vcpu[2]; struct kvm_run *run[2]; uint8_t *ram; int khz; };

static int kvm_fd;

static struct vm vm_new(int vcpus)
{
	struct vm v = { .fd = ioctl(kvm_fd, KVM_CREATE_VM, 0) };
	if (v.fd < 0) DIE("create vm");
	v.ram = mmap(NULL, RAM, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	struct kvm_userspace_memory_region mr = { .memory_size = RAM, .userspace_addr = (uintptr_t)v.ram };
	if (v.ram == MAP_FAILED || ioctl(v.fd, KVM_SET_USER_MEMORY_REGION, &mr)) DIE("memory");
	*(uint64_t *)(v.ram + 0x1000) = 0x2003;
	*(uint64_t *)(v.ram + 0x2000) = 0x3003;
	for (uint64_t i = 0; i < 512; i++) ((uint64_t *)(v.ram + 0x3000))[i] = i << 21 | 0x83;
	memcpy(v.ram + 0x8000, guest_start, guest_end - guest_start);
	for (int i = 0; i < vcpus; i++) {
		v.vcpu[i] = ioctl(v.fd, KVM_CREATE_VCPU, i);
		v.run[i] = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, v.vcpu[i], 0);
		if (v.vcpu[i] < 0 || v.run[i] == MAP_FAILED) DIE("vcpu");
		static struct { struct kvm_cpuid2 h; struct kvm_cpuid_entry2 e[256]; } id;
		id.h.nent = 256;
		if (ioctl(kvm_fd, KVM_GET_SUPPORTED_CPUID, &id) || ioctl(v.vcpu[i], KVM_SET_CPUID2, &id)) DIE("cpuid");
		struct kvm_sregs s;
		if (ioctl(v.vcpu[i], KVM_GET_SREGS, &s)) DIE("sregs");
		struct kvm_segment cs = { .limit = ~0u, .selector = 8, .type = 11, .present = 1, .s = 1, .l = 1, .g = 1 }, ds = cs;
		ds.type = 3; ds.l = 0; ds.db = 1; ds.selector = 16;
		s.cs = cs; s.ds = s.es = s.ss = s.fs = s.gs = ds;
		s.cr3 = 0x1000; s.cr4 = 0x20; s.cr0 = 0x80000011; s.efer = 0x500;
		if (ioctl(v.vcpu[i], KVM_SET_SREGS, &s)) DIE("sregs");
	}
	v.khz = ioctl(v.vcpu[0], KVM_GET_TSC_KHZ, 0);
	return v;
}

static void vm_free(struct vm *v)
{
	for (int i = 0; i < 2; i++) if (v->run[i]) { munmap(v->run[i], 4096); close(v->vcpu[i]); }
	close(v->fd);
	munmap(v->ram, RAM);
}

/* The VMM's side: what the module passes on ends here. */
typedef void exit_fn(void *ctx, int write, uint32_t *val);

static long go(struct vm *v, int i, int n, int write, uint32_t reg, uint32_t tag, exit_fn *f, void *ctx, uint32_t *last)
{
	struct params *p = (struct params *)(v->ram + 0x4000 + 0x100 * i);
	*p = (struct params){ n, MMIO + reg, 0x100000 + 0x40000 * i, write, 0, tag };
	struct kvm_regs r = { .rip = 0x8000, .rflags = 2, .rdi = 0x4000 + 0x100 * i };
	if (ioctl(v->vcpu[i], KVM_SET_REGS, &r)) DIE("regs");
	struct kvm_mp_state mp = { .mp_state = KVM_MP_STATE_RUNNABLE };
	ioctl(v->vcpu[i], KVM_SET_MP_STATE, &mp);
	for (long exits = 0;; exits++) {
		if (ioctl(v->vcpu[i], KVM_RUN, 0)) { if (errno == EINTR) continue; DIE("KVM_RUN"); }
		struct kvm_run *k = v->run[i];
		if (k->exit_reason == KVM_EXIT_HLT) { if (last) *last = p->last; return exits; }
		if (k->exit_reason != KVM_EXIT_MMIO) { printf("exit reason %u\n", k->exit_reason); exit(1); }
		uint32_t x = 0;
		if (k->mmio.is_write) memcpy(&x, k->mmio.data, 4);
		if (f) f(ctx, k->mmio.is_write, &x);
		if (!k->mmio.is_write) memcpy(k->mmio.data, &x, 4);
	}
}

static int cmp(const void *a, const void *b) { uint64_t x = *(uint64_t *)a, y = *(uint64_t *)b; return x < y ? -1 : x > y; }
static void times(struct vm *v, int n, const char *what)
{
	uint64_t *s = (uint64_t *)(v->ram + 0x100000) + 1;
	qsort(s, n, 8, cmp);
	double us = 1e3 / v->khz;
	printf("TIME %-34s p10 %7.2f  p50 %7.2f  p90 %7.2f  p99 %7.2f us\n", what, s[n / 10] * us, s[n / 2] * us, s[n * 9 / 10] * us, s[n * 99 / 100] * us);
}

/* ---- a window ---- */
struct win { int fd, wake; struct lkvm_shared *sh; };

static struct win win_new(void)
{
	struct win w = { .fd = open("/dev/leandro_kvm", O_RDWR | O_CLOEXEC), .wake = eventfd(0, EFD_CLOEXEC) };
	if (w.fd < 0 || w.wake < 0) DIE("/dev/leandro_kvm");
	w.sh = mmap(NULL, sizeof(*w.sh), PROT_READ | PROT_WRITE, MAP_SHARED, w.fd, 0);
	if (w.sh == MAP_FAILED) DIE("mmap");
	return w;
}
static void win_free(struct win *w) { munmap(w->sh, sizeof(*w->sh)); close(w->fd); close(w->wake); }
static uint32_t bind_flags = LKVM_POSTED_WRITES;
static int win_place(struct win *w, int vm, uint64_t gpa, uint32_t size)
{
	struct lkvm_bind b = { .kvm_fd = vm, .flags = bind_flags, .gpa = gpa, .size = size };
	return ioctl(w->fd, LKVM_BIND, &b) ? -errno : 0;
}
static int win_setup(struct win *w, uint32_t size, uint32_t wait_us)
{
	struct lkvm_setup s = { .wake_fd = w->wake, .size = size, .wait_us = wait_us };
	return ioctl(w->fd, LKVM_SETUP, &s) ? -errno : 0;
}
static int win_bind(struct win *w, int vm, uint32_t wait_us)
{
	int r = win_setup(w, 0x4000, wait_us);
	return r ? r : win_place(w, vm, MMIO, 0x4000);
}

/* ---- the device ---- */
struct dev { struct win *w; atomic_int stop; int sleeps; uint32_t expect, bad; long taken; pthread_t t; };

static void take(struct dev *d)
{
	struct lkvm_shared *sh = d->w->sh;
	uint32_t t = sh->tail;
	while (t != LOAD(sh->head)) {
		struct lkvm_entry e = sh->ring[t % LKVM_RING];
		if (e.value != ++d->expect) d->bad++;
		d->taken++;
		STORE(sh->regs[e.offset / 4], 0); /* done: not busy any more */
		STORE(sh->tail, ++t);
	}
}
static void *device(void *arg)
{
	struct dev *d = arg;
	struct lkvm_shared *sh = d->w->sh;
	while (!atomic_load(&d->stop)) {
		take(d);
		if (!d->sleeps) { __builtin_ia32_pause(); continue; }
		__atomic_store_n(&sh->sleeping, 1, __ATOMIC_SEQ_CST);
		if (__atomic_load_n(&sh->head, __ATOMIC_SEQ_CST) == sh->tail) {
			struct pollfd p = { .fd = d->w->wake, .events = POLLIN };
			uint64_t c;
			if (poll(&p, 1, 100) == 1 && read(d->w->wake, &c, 8) != 8) DIE("eventfd");
		}
		STORE(sh->sleeping, 0);
	}
	take(d);
	return NULL;
}
static void dev_start(struct dev *d) { if (pthread_create(&d->t, NULL, device, d)) DIE("thread"); }
static void dev_stop(struct dev *d) { atomic_store(&d->stop, 1); pthread_join(d->t, NULL); }

/* ---- tests ---- */
static void bad_binds(void)
{
	struct vm v = vm_new(1);
	struct win w = win_new();
	struct lkvm_setup sok = { .wake_fd = w.wake, .size = 0x1000, .wait_us = 10 }, t;
	struct lkvm_bind ok = { .kvm_fd = v.fd, .gpa = MMIO, .size = 0x1000 }, b;
#define REFUSED(cmd, x, good, e, change) do { x = good; change; CHECK(ioctl(w.fd, cmd, &x) == -1 && errno == (e)); } while (0)
	CHECK(w.sh->version == LKVM_VERSION && w.sh->ring_entries == LKVM_RING);
	REFUSED(LKVM_BIND, b, ok, ENXIO, (void)0);	/* nothing set up yet */
	REFUSED(LKVM_SETUP, t, sok, EBADF, t.wake_fd = 999);
	REFUSED(LKVM_SETUP, t, sok, EINVAL, t.wake_fd = v.fd);
	REFUSED(LKVM_SETUP, t, sok, EINVAL, t.size = 0);
	REFUSED(LKVM_SETUP, t, sok, EINVAL, t.size = 0x800);
	REFUSED(LKVM_SETUP, t, sok, EINVAL, t.size = LKVM_WINDOW_MAX + 0x1000);
	REFUSED(LKVM_SETUP, t, sok, EINVAL, t.wait_us = LKVM_WAIT_MAX_US + 1);
	REFUSED(LKVM_SETUP, t, sok, EINVAL, t.reserved = 1);
	CHECK(ioctl(w.fd, LKVM_SETUP, NULL) == -1 && errno == EFAULT);
	CHECK(!ioctl(w.fd, LKVM_SETUP, &sok));
	REFUSED(LKVM_SETUP, t, sok, EBUSY, (void)0);
	REFUSED(LKVM_BIND, b, ok, EBADF, b.kvm_fd = 999);
	REFUSED(LKVM_BIND, b, ok, EINVAL, b.kvm_fd = w.wake);
	REFUSED(LKVM_BIND, b, ok, EINVAL, b.kvm_fd = v.vcpu[0]);
	REFUSED(LKVM_BIND, b, ok, EINVAL, b.kvm_fd = kvm_fd);
	REFUSED(LKVM_BIND, b, ok, EINVAL, b.gpa += 4);
	REFUSED(LKVM_BIND, b, ok, EINVAL, b.gpa = ~0xFFFull);
	REFUSED(LKVM_BIND, b, ok, EINVAL, b.size = 0x2000);
	REFUSED(LKVM_BIND, b, ok, EINVAL, b.flags = 1);
	REFUSED(LKVM_BIND, b, ok, EINVAL, b.flags = LKVM_POSTED_WRITES | 4);
	CHECK(ioctl(w.fd, LKVM_BIND, NULL) == -1 && errno == EFAULT);
	CHECK(ioctl(w.fd, 0x1234, 0) == -1 && errno == ENOTTY);
	CHECK(mmap(NULL, 1 << 20, PROT_READ, MAP_SHARED, w.fd, 0) == MAP_FAILED);
	CHECK(mmap(NULL, 4096, PROT_READ, MAP_SHARED, w.fd, 64 << 12) == MAP_FAILED);
	CHECK(!ioctl(w.fd, LKVM_UNBIND));
	CHECK(!ioctl(w.fd, LKVM_BIND, &ok));
	CHECK(!ioctl(w.fd, LKVM_UNBIND));
	win_free(&w); vm_free(&v);
}

static void count(void *ctx, int write, uint32_t *val) { (void)write; ++*(long *)ctx; *val = 0x55; }

static void memory_and_pass(void)
{
	struct vm v = vm_new(1);
	struct win w = win_new();
	long seen = 0;
	uint32_t last;
	CHECK(!win_bind(&w, v.fd, 10));
	/* Everything passes until the device says otherwise. */
	CHECK(go(&v, 0, 5000, 0, 0x90, 0, count, &seen, &last) == 5000 && seen == 5000 && last == 0x55);
	times(&v, 5000, "read, VMM's own thread answers");
	w.sh->policy[0x90 / 4] = LKVM_READ | LKVM_STORE;
	w.sh->regs[0x90 / 4] = 0xCAFE;
	CHECK(go(&v, 0, 5000, 0, 0x90, 0, NULL, NULL, &last) == 0 && last == 0xCAFE);
	times(&v, 5000, "read, from the module's memory");
	CHECK(go(&v, 0, 10, 1, 0x90, 0x100, NULL, NULL, NULL) == 0 && w.sh->regs[0x90 / 4] == 0x10A);
	CHECK(w.sh->head == 0);
	/* The device may take the loads or the stores alone. */
	seen = 0;
	w.sh->policy[0x90 / 4] = LKVM_READ;
	CHECK(go(&v, 0, 7, 1, 0x90, 0, count, &seen, NULL) == 7);
	w.sh->policy[0x90 / 4] = LKVM_STORE;
	CHECK(go(&v, 0, 7, 0, 0x90, 0, count, &seen, NULL) == 7);
	/* Neighbours, the window's end, a wait without a ring. */
	seen = 0;
	CHECK(go(&v, 0, 7, 0, 0x94, 0, count, &seen, NULL) == 7);
	w.sh->policy[0x3FFC / 4] = LKVM_READ;
	CHECK(go(&v, 0, 7, 0, 0x3FFC, 0, NULL, NULL, NULL) == 0);
	CHECK(go(&v, 0, 7, 0, 0x4000, 0, count, &seen, NULL) == 7);
	CHECK(go(&v, 0, 7, 0, 0x3FFE, 0, count, &seen, NULL) >= 7);
	w.sh->policy[0x90 / 4] = LKVM_WAIT | 0x40;
	CHECK(go(&v, 0, 7, 1, 0x90, 0, count, &seen, NULL) == 7);
	win_free(&w); vm_free(&v);
}

/* On an exit the VMM empties the ring first, then takes its own store: the order holds. */
static void drain_then(void *ctx, int write, uint32_t *val)
{
	struct dev *d = ctx;
	(void)write;
	take(d);
	if (*val != ++d->expect) d->bad++;
}

static void ring_order_when_full(void)
{
	struct vm v = vm_new(1);
	struct win w = win_new();
	struct dev d = { .w = &w };
	w.sh->policy[4] = LKVM_POST;
	CHECK(!win_bind(&w, v.fd, 10));
	long exits = go(&v, 0, 20000, 1, 0x10, 0, drain_then, &d, NULL);
	take(&d);
	CHECK(exits == 20000 / (LKVM_RING + 1));
	CHECK(d.bad == 0 && d.expect == 20000 && w.sh->full == (uint64_t)exits);
	/* A tail that makes no sense only sends the stores the long way. */
	STORE(w.sh->tail, w.sh->head + 5);
	long seen = 0;
	CHECK(go(&v, 0, 5, 1, 0x10, 0, count, &seen, NULL) == 5);
	win_free(&w); vm_free(&v);
}

static void with_device(int policy, int sleeps, const char *what)
{
	struct vm v = vm_new(1);
	struct win w = win_new();
	struct dev d = { .w = &w, .sleeps = sleeps };
	int n = 5000, waits = policy & LKVM_WAIT || !(bind_flags & LKVM_POSTED_WRITES);
	w.sh->policy[4] = policy;
	CHECK(!win_bind(&w, v.fd, 1000));
	dev_start(&d);
	long exits = 0;
	if (!waits) {
		/* Never more than one ring at a time, so nothing overtakes it. */
		for (int done = 0; done < n; done += 200) {
			exits += go(&v, 0, 200, 1, 0x10, done, NULL, NULL, NULL);
			while (LOAD(w.sh->tail) != LOAD(w.sh->head)) __builtin_ia32_pause();
		}
		times(&v, 200, what);
	} else {
		exits = go(&v, 0, n, 1, 0x10, 0, NULL, NULL, NULL);
		times(&v, n, what);
	}
	dev_stop(&d);
	CHECK(exits == 0 && d.bad == 0 && d.taken == n);
	CHECK(w.sh->waits == (waits ? (uint64_t)n : 0));
	printf("     %-34s wakes %llu, timeouts %llu\n", "", (unsigned long long)w.sh->wakes, (unsigned long long)w.sh->timeouts);
	win_free(&w); vm_free(&v);
}

/* A window larger than the registers: one policy, every store goes into the ring. */
static void large_window(void)
{
	struct vm v = vm_new(1);
	struct win w = win_new();
	uint32_t size = 32u << 20;
	long seen = 0;
	w.sh->policy[0] = 0xFF & ~LKVM_WAIT;
	CHECK(!win_setup(&w, size, 10) && win_place(&w, v.fd, MMIO, 0x4000) == -EINVAL && !win_place(&w, v.fd, MMIO, size));
	CHECK(go(&v, 0, 100, 1, size - 4, 7, NULL, NULL, NULL) == 0 && w.sh->head == 100);
	for (uint32_t i = 0; i < 100; i++) CHECK(w.sh->ring[i].offset == size - 4 && w.sh->ring[i].len == 4 && w.sh->ring[i].value == 8 + i);
	CHECK(go(&v, 0, 3, 1, 0x12345, 0, NULL, NULL, NULL) == 0 && w.sh->ring[100].offset == 0x12345);
	times(&v, 3, "write, posted, nobody looks");
	/* Loads, and what lies past the end, are the VMM's. */
	CHECK(go(&v, 0, 7, 0, 0x100, 0, count, &seen, NULL) == 7);
	CHECK(go(&v, 0, 7, 1, size, 0, count, &seen, NULL) == 7);
	/* KVM cuts a store at the end of a page. */
	CHECK(go(&v, 0, 7, 1, size - 2, 0, count, &seen, NULL) == 7);
	CHECK(w.sh->head == 110 && w.sh->ring[103].len == 2 && w.sh->ring[103].offset == size - 2);
	win_free(&w); vm_free(&v);
}

/* The page is also a read-only slot: loads are memory, stores still reach the window. */
static void under_a_read_only_slot(void)
{
	struct vm v = vm_new(1);
	struct win w = win_new();
	uint32_t *page = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0), last;
	struct kvm_userspace_memory_region mr = { .slot = 1, .flags = KVM_MEM_READONLY, .guest_phys_addr = MMIO, .memory_size = 4096, .userspace_addr = (uintptr_t)page };
	if (page == MAP_FAILED || ioctl(v.fd, KVM_SET_USER_MEMORY_REGION, &mr)) DIE("read-only slot");
	struct dev d = { .w = &w };
	page[4] = 0xABCD;
	w.sh->policy[4] = LKVM_POST | LKVM_WAIT;
	CHECK(!win_bind(&w, v.fd, 1000));
	dev_start(&d);
	CHECK(go(&v, 0, 5000, 1, 0x10, 0, NULL, NULL, NULL) == 0);
	times(&v, 5000, "write to a read-only page, waits");
	CHECK(go(&v, 0, 100, 0, 0x10, 0, NULL, NULL, &last) == 0 && last == 0xABCD);
	dev_stop(&d);
	CHECK(d.bad == 0 && d.taken == 5000 && w.sh->reads == 0 && page[4] == 0xABCD);
	win_free(&w); vm_free(&v);
	munmap(page, 4096);
}

/* Moving the window: the old address is the VMM's again. */
static void moved(void)
{
	struct vm v = vm_new(1);
	struct win w = win_new();
	long seen = 0;
	w.sh->policy[4] = LKVM_READ;
	CHECK(!win_bind(&w, v.fd, 10) && !win_place(&w, v.fd, MMIO + 0x100000, 0x4000));
	CHECK(go(&v, 0, 5, 0, 0x10, 0, count, &seen, NULL) == 5);
	CHECK(go(&v, 0, 5, 0, 0x100010, 0, NULL, NULL, NULL) == 0);
	/* A refused move leaves it where it was. */
	CHECK(win_place(&w, v.fd, MMIO + 1, 0x4000) == -EINVAL && go(&v, 0, 5, 0, 0x100010, 0, NULL, NULL, NULL) == 0);
	win_free(&w); vm_free(&v);
}

static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec / 1e9; }

static void a_dead_device_costs_the_limit(void)
{
	struct vm v = vm_new(1);
	struct win w = win_new();
	w.sh->policy[4] = LKVM_POST | LKVM_WAIT;
	CHECK(!win_bind(&w, v.fd, 200));
	double t = now();
	CHECK(go(&v, 0, 100, 1, 0x10, 0, NULL, NULL, NULL) == 0);
	t = now() - t;
	CHECK(w.sh->timeouts == 100 && t >= 0.02 && t < 0.5);
	win_free(&w); vm_free(&v);
}

struct run { struct vm *v; int i, n, write; uint32_t tag; exit_fn *f; void *ctx; atomic_int *stop; };
static void *runner(void *arg)
{
	struct run *r = arg;
	do go(r->v, r->i, r->n, r->write, 0x10, r->tag, r->f, r->ctx, NULL); while (r->stop && !atomic_load(r->stop));
	return NULL;
}

static void two_vcpus(void)
{
	struct vm v = vm_new(2);
	struct win w = win_new();
	uint32_t next[2] = { 0, 0 }, bad = 0, t = 0;
	long taken = 0;
	w.sh->policy[4] = LKVM_POST | LKVM_WAIT;
	CHECK(!win_bind(&w, v.fd, LKVM_WAIT_MAX_US));
	struct run r[2] = { { &v, 0, 5000, 1, 0, NULL, NULL, NULL }, { &v, 1, 5000, 1, 1u << 24, NULL, NULL, NULL } };
	pthread_t p[2];
	for (int i = 0; i < 2; i++) pthread_create(&p[i], NULL, runner, &r[i]);
	double end = now() + 30;
	while (taken < 10000 && now() < end) {
		if (t == LOAD(w.sh->head)) continue;
		uint32_t x = w.sh->ring[t % LKVM_RING].value;
		if ((x & 0xFFFFFF) != ++next[x >> 24 & 1]) bad++;
		taken++;
		STORE(w.sh->tail, ++t);
	}
	for (int i = 0; i < 2; i++) pthread_join(p[i], NULL);
	CHECK(taken == 10000 && bad == 0 && next[0] == 5000 && next[1] == 5000);
	win_free(&w); vm_free(&v);
}

/* Loads that announce themselves: every one counted, whoever makes it, and none unsignalled. */
static void loads_are_counted(void)
{
	struct vm v = vm_new(2);
	struct win w = win_new();
	uint64_t c = 0;
	int n = 20000;
	struct run r[2] = { { &v, 0, n, 0, 0, NULL, NULL, NULL }, { &v, 1, n, 0, 0, NULL, NULL, NULL } };
	pthread_t p[2];
	w.sh->policy[4] = LKVM_READ | LKVM_NOTE;
	w.sh->regs[4] = 0xF1;
	CHECK(!win_bind(&w, v.fd, 10));
	/* Awake, the device looks for itself. */
	CHECK(go(&v, 0, 5, 0, 0x10, 0, NULL, NULL, NULL) == 0 && w.sh->reads == 5 && w.sh->wakes == 0);
	STORE(w.sh->sleeping, 1);
	for (int i = 0; i < 2; i++) pthread_create(&p[i], NULL, runner, &r[i]);
	for (int i = 0; i < 2; i++) pthread_join(p[i], NULL);
	CHECK(w.sh->reads == 5 + 2 * (uint64_t)n && w.sh->head == 0);
	CHECK(read(w.wake, &c, 8) == 8 && c == 2 * (uint64_t)n);
	times(&v, n, "read, from the module's memory, announced");
	win_free(&w); vm_free(&v);
}

/* The device writes rubbish all over the shared area while the vCPUs run. */
static void hostile_device(void)
{
	struct vm v = vm_new(2);
	struct win w = win_new();
	atomic_int stop = 0;
	CHECK(!win_bind(&w, v.fd, 50));
	struct run r[2] = { { &v, 0, 500, 1, 0, NULL, NULL, &stop }, { &v, 1, 500, 0, 0, NULL, NULL, &stop } };
	pthread_t p[2];
	for (int i = 0; i < 2; i++) pthread_create(&p[i], NULL, runner, &r[i]);
	uint64_t x = 88172645463325252ull;
	double end = now() + 3;
	while (now() < end) for (int i = 0; i < 1000; i++) {
		x ^= x << 13; x ^= x >> 7; x ^= x << 17;
		uint32_t at = x % (sizeof(*w.sh) / 4);
		((volatile uint32_t *)w.sh)[at] = x >> 32;
		w.sh->policy[4] = x >> 40 & 15;
		if (i % 50 == 0) w.sh->tail = x & 1 ? w.sh->head : x >> 32;
	}
	atomic_store(&stop, 1);
	for (int i = 0; i < 2; i++) pthread_join(p[i], NULL);
	win_free(&w); vm_free(&v);
}

/* Bind and unbind under running vCPUs, and close the files in every order. */
static void churn(void)
{
	struct vm v = vm_new(2);
	atomic_int stop = 0;
	struct run r[2] = { { &v, 0, 200, 1, 0, NULL, NULL, &stop }, { &v, 1, 200, 0, 0, NULL, NULL, &stop } };
	pthread_t p[2];
	for (int i = 0; i < 2; i++) pthread_create(&p[i], NULL, runner, &r[i]);
	double end = now() + 3;
	long n = 0;
	for (; now() < end; n++) {
		struct win w = win_new();
		w.sh->policy[4] = 1 + n % 15;
		CHECK(!win_bind(&w, v.fd, 20));
		if (n % 2) usleep(200);
		if (n % 3 == 0) CHECK(!ioctl(w.fd, LKVM_UNBIND));
		if (n % 5 == 0) CHECK(!ioctl(w.fd, LKVM_UNBIND) && !win_place(&w, v.fd, MMIO, 0x4000));
		if (n % 7 == 0) CHECK(!win_place(&w, v.fd, MMIO + 0x10000, 0x4000) && !win_place(&w, v.fd, MMIO, 0x4000));
		win_free(&w);
	}
	atomic_store(&stop, 1);
	for (int i = 0; i < 2; i++) pthread_join(p[i], NULL);
	vm_free(&v);
	printf("     %ld binds under two running vCPUs\n", n);
	/* The VM goes first. */
	for (int i = 0; i < 50; i++) {
		struct vm u = vm_new(1);
		struct win w = win_new();
		CHECK(!win_bind(&w, u.fd, 20));
		vm_free(&u);
		if (i % 2) CHECK(!ioctl(w.fd, LKVM_UNBIND));
		win_free(&w);
	}
}

/* SIGKILL for the VMM, and for the device, in the middle of it. */
static void killed(void)
{
	for (int i = 0; i < 40; i++) {
		pid_t pid = fork();
		if (pid < 0) DIE("fork");
		if (!pid) {
			struct vm v = vm_new(1);
			struct win w = win_new();
			struct dev d = { .w = &w, .sleeps = i & 1 };
			w.sh->policy[4] = LKVM_POST | LKVM_WAIT;
			if (win_bind(&w, v.fd, 500)) _exit(3);
			if (i % 4 < 3) dev_start(&d);
			for (;;) go(&v, 0, 1000, 1, 0x10, 0, NULL, NULL, NULL);
		}
		usleep(20000 + 3000 * (i % 7));
		int st;
		kill(pid, SIGKILL);
		waitpid(pid, &st, 0);
		CHECK(WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL);
	}
}

int main(void)
{
	setvbuf(stdout, NULL, _IOLBF, 0);
	kvm_fd = open("/dev/kvm", O_RDWR | O_CLOEXEC);
	if (kvm_fd < 0) DIE("/dev/kvm");
#define RUN(call) do { int f = failed; double t = now(); call; printf("%s %s (%.1f s)\n", failed == f ? "ok  " : "FAIL", #call, now() - t); } while (0)
	RUN(bad_binds());
	RUN(memory_and_pass());
	RUN(ring_order_when_full());
	RUN(with_device(LKVM_POST, 0, "write, posted, device polls"));
	RUN(with_device(LKVM_POST, 1, "write, posted, device sleeps"));
	RUN(with_device(LKVM_POST | LKVM_WAIT, 0, "write, waits, device polls"));
	RUN(with_device(LKVM_POST | LKVM_WAIT, 1, "write, waits, device sleeps"));
	bind_flags = 0;
	RUN(with_device(LKVM_POST, 1, "write, window not posted"));
	bind_flags = LKVM_POSTED_WRITES;
	RUN(large_window());
	RUN(under_a_read_only_slot());
	RUN(moved());
	RUN(a_dead_device_costs_the_limit());
	RUN(two_vcpus());
	RUN(loads_are_counted());
	RUN(hostile_device());
	RUN(churn());
	RUN(killed());
	printf("RESULT %s, %d check(s) failed\n", failed ? "FAIL" : "PASS", failed);
	return failed != 0;
}
