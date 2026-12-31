/* SPDX-License-Identifier: GPL-2.0-only OR MIT */
/* SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> */
/*
 * /dev/leandro_uvm: graphics and compute channels in a VA space whose page tables the caller
 * writes itself, and the replayable faults of those channels. README.md has the order of calls.
 *
 * One open file is one session: one VA space, its channels and its faults. Only the process that
 * attached it may use it. Handles are the caller's own RM handles; the RM refuses a client of
 * another process.
 *
 * Every ioctl returns 0 or an errno. -EIO means the RM refused; `rm_status` has its NV_STATUS.
 */
#ifndef LEANDRO_UVM_H
#define LEANDRO_UVM_H

#include <linux/ioctl.h>
#include <linux/types.h>

#define LUVM_RESOURCES_MAX	14
#define LUVM_CHANNELS_MAX	1024	/* of a session; CUDA has 20 per context, all in one VA space */
#define LUVM_FAULTS_MAX		256	/* open faults of a session */
#define LUVM_PTES_MAX		(1 << 20) /* bytes per LUVM_PTES */

/*
 * Attach a VA space: IS_EXTERNALLY_OWNED | ENABLE_PAGE_FAULTING, its page directory already set.
 * Needs CAP_SYS_ADMIN. The session keeps `uvm_fd` open until it ends, and with it nvidia-uvm
 * loaded and the GPU registered there.
 */
struct luvm_attach {
	__u8 gpu_uuid[16];
	__u32 h_client;
	__u32 h_vaspace;
	__s32 uvm_fd;		/* /dev/nvidia-uvm, initialized, with this GPU registered */
	__s32 event_fd;		/* signalled for each new fault; -1: none */
	__u32 timeout_ms;	/* stop a channel whose fault stays open this long; 0: 10 s */
	__u32 big_page_size;	/* out */
	__u32 rm_status;	/* out */
	__u32 reserved;		/* 0 */
};

#define LUVM_ENGINE_GR		1
#define LUVM_ENGINE_CE		2

/* A context buffer the caller has to map before LUVM_BIND. */
struct luvm_resource {
	__u64 size;		/* a multiple of page_size */
	__u64 align;		/* of its VA */
	__u32 page_size;	/* 4 KiB, 64 KiB or 2 MiB */
	__u32 rm_id;		/* a buffer with the same id is shared by the channels of a TSG */
	__u32 sysmem;
	__u32 reserved;
};

/*
 * Retain a channel of the VA space and report its faults from now on. A graphics channel needs its
 * compute or 3D object first: that is what allocates the context buffers.
 */
struct luvm_retain {
	__u32 h_channel;
	__u32 channel;		/* out: names the channel below, never 0 */
	__u32 engine;		/* out: LUVM_ENGINE_* */
	__u32 runlist;		/* out */
	__u32 chid;		/* out */
	__u32 tsg;		/* out */
	__u32 subctx;		/* out: VEID, 0xffffffff without a subcontext */
	__u32 sysmem;		/* out: the instance block is in system memory */
	__u64 instance;		/* out: its address */
	__u32 clear_faulted_token; /* out: for the CLEAR_FAULTED host method */
	__u32 resources;	/* out: valid entries of resource[] */
	__u32 rm_status;	/* out */
	__u32 reserved;		/* 0 */
	struct luvm_resource resource[LUVM_RESOURCES_MAX]; /* out */
};

/*
 * The PTEs of a context buffer as the RM builds them, one per page of `page_size`. Write them into
 * the tables unchanged. A 2 MiB PTE is 16 bytes (`pte_size`), the others 8.
 */
struct luvm_ptes {
	__u32 channel;
	__u32 resource;		/* index in resource[] */
	__u64 offset;		/* in the buffer, a multiple of page_size */
	__u64 ptes;		/* user pointer */
	__u32 bytes;		/* room there, at most LUVM_PTES_MAX */
	__u32 count;		/* out: PTEs written */
	__u64 remaining;	/* out: PTEs of the buffer after those */
	__u32 pte_size;		/* out */
	__u32 rm_status;	/* out */
};

/*
 * Tell the RM where the context buffers are mapped. They must be mapped and the TLB invalidated:
 * the module cannot check that, and the card loads the context through these addresses. Use VAs
 * below 2^40. After this the channel can be scheduled.
 */
struct luvm_bind {
	__u32 channel;
	__u32 count;		/* as `resources` */
	__u64 va[LUVM_RESOURCES_MAX];
	__u32 rm_status;	/* out */
	__u32 reserved;		/* 0 */
};

/* Preempt and disable a channel, and forget its open faults. It cannot be started again. */
struct luvm_stop {
	__u32 channel;
	__u32 immediate;	/* 0: wait for it to become idle first, up to the RM's timeout */
};

struct luvm_repaired {
	__u32 id;
	__u32 pad;
	__u64 gpu_ns;		/* the GPU's clock once the page was mapped and the TLB invalidated */
};

/* What became of a session. */
struct luvm_stats {
	__u64 faults;		/* reported, or waiting for read() */
	__u64 repeats;		/* packets for a fault that was open already, or repaired since */
	__u64 dropped;		/* packets lost to a full table; the access faults again */
	__u64 late;		/* packets of stopped channels */
	__u64 missed;		/* packets the probes missed, all clients together */
	__u32 open;		/* faults not acknowledged yet */
	__u32 timeouts;		/* channels stopped after timeout_ms */
};

/* Fault types and accesses, numbered as in nvidia-uvm. */
#define LUVM_FAULT_PDE		0
#define LUVM_FAULT_PTE		1
#define LUVM_FAULT_ATOMIC	2
#define LUVM_FAULT_WRITE	3	/* a write to a read-only page */
#define LUVM_FAULT_READ		4
#define LUVM_FAULT_FATAL	5	/* this and above: mapping the page does not help */

#define LUVM_ACCESS_PREFETCH	0
#define LUVM_ACCESS_READ	1
#define LUVM_ACCESS_WRITE	2
#define LUVM_ACCESS_ATOMIC_WEAK	3
#define LUVM_ACCESS_ATOMIC	4

#define LUVM_F_REPLAYABLE	1	/* else the engine waits for CLEAR_FAULTED */
#define LUVM_F_PHYSICAL		2	/* `va` is a physical address */
#define LUVM_F_HUB		4	/* the client is in the hub, not in a GPC */

/*
 * read() returns whole records, each fault once. poll() and the eventfd announce them. A fault is
 * open until LUVM_ACK or LUVM_REPAIRED takes its id; packets for the same channel and page only
 * count until then. After LUVM_REPAIRED that also holds for those of accesses before `gpu_ns`: the
 * card writes them in bursts, and nvidia-uvm reads them long after.
 */
struct luvm_fault {
	__u32 id;
	__u32 channel;
	__u64 va;		/* 4 KiB aligned */
	__u64 gpu_ns;		/* the GPU's clock when it faulted */
	__u64 host_ns;		/* CLOCK_MONOTONIC when the module saw it */
	__u8 type;		/* LUVM_FAULT_* */
	__u8 access;		/* LUVM_ACCESS_* */
	__u8 flags;		/* LUVM_F_* */
	__u8 gpc;
	__u16 client;
	__u16 veid;
	__u32 repeats;		/* up to this read() */
	__u32 accesses;		/* 1 << access of every packet up to this read() */
};

#define LUVM_ATTACH	_IOWR('L', 0xF0, struct luvm_attach)
#define LUVM_RETAIN	_IOWR('L', 0xF1, struct luvm_retain)
#define LUVM_PTES	_IOWR('L', 0xF2, struct luvm_ptes)
#define LUVM_BIND	_IOWR('L', 0xF3, struct luvm_bind)
#define LUVM_STOP	_IOW('L', 0xF4, struct luvm_stop)
#define LUVM_RELEASE	_IOW('L', 0xF5, __u32)	/* a channel; stops it if that has not been done */
#define LUVM_ACK	_IOW('L', 0xF6, __u32)	/* a fault: repaired, or not to be repaired */
#define LUVM_STATS	_IOR('L', 0xF7, struct luvm_stats)
#define LUVM_REPAIRED	_IOW('L', 0xF8, struct luvm_repaired)

#endif
