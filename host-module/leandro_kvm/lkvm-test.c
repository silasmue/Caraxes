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
static int win_bind(struct win *w, int vm, uint32_t wait_us)
{
	struct lkvm_bind b = { vm, w->wake, MMIO, 0x4000, wait_us };
	return ioctl(w->fd, LKVM_BIND, &b) ? -errno : 0;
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
	struct lkvm_bind ok = { v.fd, w.wake, MMIO, 0x1000, 10 }, b;
#define REFUSED(e, change) do { b = ok; change; CHECK(ioctl(w.fd, LKVM_BIND, &b) == -1 && errno == (e)); } while (0)
	CHECK(w.sh->version == LKVM_VERSION && w.sh->ring_entries == LKVM_RING);
	REFUSED(EBADF, b.kvm_fd = 999);
	REFUSED(EINVAL, b.kvm_fd = w.wake);
	REFUSED(EINVAL, b.kvm_fd = v.vcpu[0]);
	REFUSED(EINVAL, b.kvm_fd = kvm_fd);
	REFUSED(EBADF, b.wake_fd = 999);
	REFUSED(EINVAL, b.wake_fd = v.fd);
	REFUSED(EINVAL, b.gpa += 4);
	REFUSED(EINVAL, b.gpa = ~0xFFFull);
	REFUSED(EINVAL, b.size = 0);
	REFUSED(EINVAL, b.size = 0x800);
	REFUSED(EINVAL, b.size = LKVM_WINDOW_MAX + 0x1000);
	REFUSED(EINVAL, b.wait_us = LKVM_WAIT_MAX_US + 1);
	CHECK(ioctl(w.fd, LKVM_BIND, NULL) == -1 && errno == EFAULT);
	CHECK(ioctl(w.fd, 0x1234, 0) == -1 && errno == ENOTTY);
	CHECK(mmap(NULL, 1 << 20, PROT_READ, MAP_SHARED, w.fd, 0) == MAP_FAILED);
	CHECK(mmap(NULL, 4096, PROT_READ, MAP_SHARED, w.fd, 64 << 12) == MAP_FAILED);
	CHECK(!ioctl(w.fd, LKVM_UNBIND));
	CHECK(!ioctl(w.fd, LKVM_BIND, &ok));
	REFUSED(EBUSY, (void)0);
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
	w.sh->policy[0x90 / 4] = LKVM_MEM;
	w.sh->regs[0x90 / 4] = 0xCAFE;
	CHECK(go(&v, 0, 5000, 0, 0x90, 0, NULL, NULL, &last) == 0 && last == 0xCAFE);
	times(&v, 5000, "read, from the module's memory");
	CHECK(go(&v, 0, 10, 1, 0x90, 0x100, NULL, NULL, NULL) == 0 && w.sh->regs[0x90 / 4] == 0x10A);
	CHECK(w.sh->head == 0);
	/* Neighbours, the window's end, a policy that does not exist. */
	seen = 0;
	CHECK(go(&v, 0, 7, 0, 0x94, 0, count, &seen, NULL) == 7);
	w.sh->policy[0x3FFC / 4] = LKVM_MEM;
	CHECK(go(&v, 0, 7, 0, 0x3FFC, 0, NULL, NULL, NULL) == 0);
	CHECK(go(&v, 0, 7, 0, 0x4000, 0, count, &seen, NULL) == 7);
	CHECK(go(&v, 0, 7, 0, 0x3FFE, 0, count, &seen, NULL) >= 7);
	w.sh->policy[0x90 / 4] = 77;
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
	long exits = go(&v, 0, 5000, 1, 0x10, 0, drain_then, &d, NULL);
	take(&d);
	CHECK(exits == 5000 / (LKVM_RING + 1));
	CHECK(d.bad == 0 && d.expect == 5000 && w.sh->full == (uint64_t)exits);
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
	int n = 5000;
	w.sh->policy[4] = policy;
	CHECK(!win_bind(&w, v.fd, LKVM_WAIT_MAX_US));
	dev_start(&d);
	long exits = 0;
	if (policy == LKVM_POST) {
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
	if (policy == LKVM_WAIT) CHECK(w.sh->waits == (uint64_t)n);
	printf("     %-34s wakes %llu, timeouts %llu\n", "", (unsigned long long)w.sh->wakes, (unsigned long long)w.sh->timeouts);
	win_free(&w); vm_free(&v);
}

static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec / 1e9; }

static void a_dead_device_costs_the_limit(void)
{
	struct vm v = vm_new(1);
	struct win w = win_new();
	w.sh->policy[4] = LKVM_WAIT;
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
	w.sh->policy[4] = LKVM_WAIT;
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
		w.sh->policy[4] = x >> 40 & 3;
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
		w.sh->policy[4] = 1 + n % 3;
		CHECK(!win_bind(&w, v.fd, 20));
		if (n % 2) usleep(200);
		if (n % 3 == 0) CHECK(!ioctl(w.fd, LKVM_UNBIND));
		if (n % 5 == 0) CHECK(!ioctl(w.fd, LKVM_UNBIND) && !win_bind(&w, v.fd, 20));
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
			w.sh->policy[4] = LKVM_WAIT;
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
	RUN(with_device(LKVM_WAIT, 0, "write, waits, device polls"));
	RUN(with_device(LKVM_WAIT, 1, "write, waits, device sleeps"));
	RUN(a_dead_device_costs_the_limit());
	RUN(two_vcpus());
	RUN(hostile_device());
	RUN(churn());
	RUN(killed());
	printf("RESULT %s, %d check(s) failed\n", failed ? "FAIL" : "PASS", failed);
	return failed != 0;
}
