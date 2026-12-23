/* SPDX-License-Identifier: GPL-2.0-only */
/* SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> */
/*
 * /dev/leandro_kvm: registers of an emulated device answered inside KVM.
 *
 * A device process opens the node, maps the shared area, describes the registers and binds the
 * window to a VM. One open file is one window.
 */
#ifndef LEANDRO_KVM_H
#define LEANDRO_KVM_H

#include <linux/ioctl.h>
#include <linux/types.h>

#define LKVM_VERSION 1
#define LKVM_WINDOW_MAX 0x4000		/* bytes of guest physical address space */
#define LKVM_RING 256			/* entries, a power of two */
#define LKVM_WAIT_MAX_US 1000

/* What an access to a 32-bit register does. Reads other than LKVM_PASS return regs[]. */
enum lkvm_policy {
	LKVM_PASS = 0,	/* not ours: the VMM gets it, as without the module */
	LKVM_MEM = 1,	/* a store changes regs[], nobody is told */
	LKVM_POST = 2,	/* a store changes regs[] and goes into the ring */
	LKVM_WAIT = 3,	/* as LKVM_POST, and the vCPU waits until the device is done with it */
};

struct lkvm_entry {
	__u32 offset;	/* in the window */
	__u32 value;
};

/* The shared area, mapped at offset 0 of the file. The module believes none of it. */
struct lkvm_shared {
	__u32 version;
	__u32 ring_entries;
	__u8 pad0[56];

	/* written by the module */
	__u32 head;	/* the next entry it writes */
	__u8 pad1[60];

	/* written by the device */
	__u32 tail;	/* every entry before it is done */
	__u8 pad2[60];
	__u32 sleeping;	/* not 0: signal the eventfd for a new entry */
	__u8 pad3[60];

	/* written by the module: counters, approximate */
	__u64 reads, writes, waits, timeouts, full, wakes;
	__u8 pad4[16];

	struct lkvm_entry ring[LKVM_RING];
	__u8 pad5[4096 - 5 * 64 - LKVM_RING * 8];
	__u8 policy[LKVM_WINDOW_MAX / 4];	/* enum lkvm_policy, one per register */
	__u32 regs[LKVM_WINDOW_MAX / 4];
};

struct lkvm_bind {
	__s32 kvm_fd;	/* the VM */
	__s32 wake_fd;	/* an eventfd */
	__u64 gpa;	/* page aligned */
	__u32 size;	/* whole pages, at most LKVM_WINDOW_MAX */
	__u32 wait_us;	/* the longest wait of LKVM_WAIT, at most LKVM_WAIT_MAX_US */
};

#define LKVM_BIND _IOW('L', 0xE0, struct lkvm_bind)
#define LKVM_UNBIND _IO('L', 0xE1)

#endif
