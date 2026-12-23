/* SPDX-License-Identifier: GPL-2.0-only */
/* SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> */
/*
 * /dev/leandro_kvm: accesses to an emulated device answered inside KVM.
 *
 * One open file is one window of guest physical address space. The device process opens it, sets
 * it up and maps the shared area. The VMM, which has the VM, gets the file from the device and
 * binds it to an address.
 */
#ifndef LEANDRO_KVM_H
#define LEANDRO_KVM_H

#include <linux/ioctl.h>
#include <linux/types.h>

#define LKVM_VERSION 3
#define LKVM_REGS_MAX 0x4000		/* bytes: a window up to here has a policy per register */
#define LKVM_WINDOW_MAX 0x10000000	/* bytes: a larger one has policy[0] for all of it */
#define LKVM_RING 4096			/* entries, a power of two */
#define LKVM_WAIT_MAX_US 10000

/*
 * What an access does; 0 leaves it to the VMM, as without the module. In a window with a policy
 * per register only aligned 32-bit accesses are the module's. In a larger one every store of 1, 2,
 * 4 or 8 bytes is, and there are no regs[]: LKVM_READ and LKVM_STORE do nothing there.
 */
enum lkvm_policy {
	LKVM_READ = 1,	/* a load returns regs[] */
	LKVM_STORE = 2,	/* a store changes regs[] */
	LKVM_POST = 4,	/* a store goes into the ring */
	LKVM_WAIT = 8,	/* with LKVM_POST: the vCPU waits until the device is done with it */
	LKVM_NOTE = 16,	/* with LKVM_READ: a load signals the eventfd as a store does */
};

struct lkvm_entry {
	__u32 offset;	/* in the window */
	__u32 len;
	__u64 value;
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

	/* written by the module: counters, approximate except reads, which changes with every load */
	__u64 reads, writes, waits, timeouts, full, wakes;
	__u8 pad4[4096 - 4 * 64 - 6 * 8];

	__u8 policy[LKVM_REGS_MAX / 4];	/* enum lkvm_policy, one per register */
	__u32 regs[LKVM_REGS_MAX / 4];
	struct lkvm_entry ring[LKVM_RING];
};

/* The device's part, once per file. */
struct lkvm_setup {
	__s32 wake_fd;	/* an eventfd */
	__u32 size;	/* whole pages, at most LKVM_WINDOW_MAX */
	__u32 wait_us;	/* the longest wait of LKVM_WAIT, at most LKVM_WAIT_MAX_US */
	__u32 reserved;	/* 0 */
};

/*
 * The VMM's part: what ioregionfd (an RFC of 2021, never merged) has KVM do for a sub-region a
 * vfio-user server offers. Binding again moves the window.
 */
struct lkvm_bind {
	__s32 kvm_fd;	/* the VM */
	__u32 flags;	/* LKVM_POSTED_WRITES or 0 */
	__u64 gpa;	/* page aligned */
	__u64 size;	/* of the window: the VMM's check that both mean the same */
};

/* KVM_IOREGION_POSTED_WRITES: a store is done once it is in the ring. Without it every one waits. */
#define LKVM_POSTED_WRITES 2

#define LKVM_SETUP _IOW('L', 0xE2, struct lkvm_setup)
#define LKVM_BIND _IOW('L', 0xE3, struct lkvm_bind)
#define LKVM_UNBIND _IO('L', 0xE1)

#endif
