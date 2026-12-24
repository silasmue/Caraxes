// SPDX-License-Identifier: GPL-2.0-only OR MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
/*
 * leandro_uvm: what nvidia-uvm does for CUDA's channels, for the channels of a process that writes
 * its own page tables. It works next to an unmodified nvidia-uvm.
 *
 * - The RM schedules a graphics channel in an externally owned VA space only after
 *   nvUvmInterfaceBindChannelResources(). nvidia.ko exports that family of calls, and this module
 *   makes them for the caller.
 * - nvidia-uvm owns the one replayable fault buffer. It takes a fault of a channel it does not know
 *   for a stale one: it flushes the buffer and replays, and the access faults again until somebody
 *   has mapped the page. Return probes on the two functions that parse a packet read each packet
 *   after nvidia-uvm has parsed it, and hand on those of our channels. Nothing is changed.
 *
 * Every RM object is found through the caller's own handles, in the caller's context: the RM lets a
 * kernel client duplicate objects only of the current process (cliresShareCallback_IMPL). That is
 * also the only proof nvidia-uvm has; it ignores rmCtrlFd.
 */
#define pr_fmt(fmt) KBUILD_MODNAME ": " fmt

#include <linux/capability.h>
#include <linux/delay.h>
#include <linux/eventfd.h>
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/hashtable.h>
#include <linux/hash.h>
#include <linux/jiffies.h>
#include <linux/kprobes.h>
#include <linux/list.h>
#include <linux/miscdevice.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/pid.h>
#include <linux/poll.h>
#include <linux/rculist.h>
#include <linux/sched.h>
#include <linux/slab.h>
#include <linux/uaccess.h>
#include <linux/wait.h>
#include <linux/workqueue.h>

#include "uvm_linux.h"
#include "nv_uvm_interface.h"
#include "uvm_types.h"
#include "uvm_hal_types.h"
#include "leandro_uvm.h"

#ifdef CONFIG_PREEMPT_RT
#error "the probe handlers wake readers with preemption off"
#endif

/*
 * How long no packet of a stopped channel may have come before its instance block is given back. A
 * packet still in the buffer would else be taken for one of the block's next owner. nvidia-uvm
 * flushes the buffer instead, which is not open to us.
 */
#define QUIET_MS	20
#define QUIET_MAX_MS	1000
#define TIMEOUT_MS	10000
#define TIMEOUT_MAX_MS	60000
#define VA_LIMIT	(1ULL << 40)
#define REPAIRED_BITS	9

struct session;

struct channel {
	struct hlist_node node;		/* instances */
	struct session *session;
	u64 instance;
	uvm_aperture_t aperture;
	u32 id;
	bool bound;
	bool stopped;			/* under the session's fault lock */
	unsigned long last;		/* jiffies of its last packet, or of the stop */
	struct list_head gone;		/* in `parting`, */
	unsigned long parted;		/* since then */
	void *rm;
	UvmGpuChannelInstanceInfo info;
};

struct fault {
	struct luvm_fault f;
	u32 gen;
	bool read;
};

struct session {
	struct mutex lock;		/* every ioctl and the watchdog */
	bool attached;
	struct pid *owner;
	u32 h_client;

	/* What is held, in the order it was taken. */
	struct file *uvm;
	struct eventfd_ctx *event;
	NvProcessorUuid uuid;
	bool registered;
	uvmGpuSessionHandle rm;
	uvmGpuDeviceHandle device;
	uvmGpuAddressSpaceHandle vas;
	bool probed;
	struct channel *channel[LUVM_CHANNELS_MAX];
	struct list_head parting;	/* released by the caller, still ours: see QUIET_MS */
	struct delayed_work reap;

	struct delayed_work watch;
	unsigned long period;		/* jiffies */
	u64 timeout_ns;

	wait_queue_head_t wait;
	raw_spinlock_t flock;		/* all below; taken by the probe handlers */
	u64 key[LUVM_FAULTS_MAX];	/* page, channel and kind of an open fault; 0: free */
	struct fault fault[LUVM_FAULTS_MAX];
	u16 fifo[LUVM_FAULTS_MAX];	/* the ones not read yet; each is in it once */
	u32 head, tail;
	struct {
		u64 key, until;		/* the GPU's clock at the repair */
	} repaired[1 << REPAIRED_BITS];	/* by the key's hash, the last one stays */
	struct luvm_stats stats;
};

static_assert(LUVM_CHANNELS_MAX * 2 + 1 < PAGE_SIZE);	/* in the low bits of key[] */
static_assert(LUVM_FAULTS_MAX == 256);			/* the low byte of a fault's id */
static_assert(LUVM_RESOURCES_MAX == UVM_GPU_CHANNEL_MAX_RESOURCES);
static_assert(LUVM_ENGINE_GR == UVM_GPU_CHANNEL_ENGINE_TYPE_GR);
static_assert(LUVM_ENGINE_CE == UVM_GPU_CHANNEL_ENGINE_TYPE_CE);
static_assert(LUVM_FAULT_PDE == UVM_FAULT_TYPE_INVALID_PDE);
static_assert(LUVM_FAULT_PTE == UVM_FAULT_TYPE_INVALID_PTE);
static_assert(LUVM_FAULT_ATOMIC == UVM_FAULT_TYPE_ATOMIC);
static_assert(LUVM_FAULT_WRITE == UVM_FAULT_TYPE_WRITE);
static_assert(LUVM_FAULT_READ == UVM_FAULT_TYPE_READ);
static_assert(LUVM_FAULT_FATAL == UVM_FAULT_TYPE_FATAL);
static_assert(LUVM_ACCESS_PREFETCH == UVM_FAULT_ACCESS_TYPE_PREFETCH);
static_assert(LUVM_ACCESS_READ == UVM_FAULT_ACCESS_TYPE_READ);
static_assert(LUVM_ACCESS_WRITE == UVM_FAULT_ACCESS_TYPE_WRITE);
static_assert(LUVM_ACCESS_ATOMIC_WEAK == UVM_FAULT_ACCESS_TYPE_ATOMIC_WEAK);
static_assert(LUVM_ACCESS_ATOMIC == UVM_FAULT_ACCESS_TYPE_ATOMIC_STRONG);

/* Every retained channel by its instance block. The handlers look packets up here. */
static DEFINE_HASHTABLE(instances, 8);
static DEFINE_MUTEX(instances_lock);

/* ---- faults: called from nvidia-uvm's bottom half, preemption off ------------------------- */

static void note_fault(struct channel *c, const uvm_fault_buffer_entry_t *e, bool replayable)
{
	struct session *s = c->session;
	u64 key = (e->fault_address & PAGE_MASK) | c->id << 1 | !replayable;
	int i, slot = -1;
	bool fresh = false;
	unsigned long flags;
	struct fault *f;

	raw_spin_lock_irqsave(&s->flock, flags);
	WRITE_ONCE(c->last, jiffies);
	if (c->stopped) {
		s->stats.late++;
		goto out;
	}
	i = hash_64(key, REPAIRED_BITS);
	if (s->repaired[i].key == key && e->timestamp < s->repaired[i].until) {
		s->stats.repeats++;
		goto out;
	}
	for (i = 0; i < LUVM_FAULTS_MAX; i++) {
		if (s->key[i] == key)
			break;
		if (!s->key[i] && slot < 0)
			slot = i;
	}
	if (i < LUVM_FAULTS_MAX) {
		f = &s->fault[i];
		f->f.repeats++;
		f->f.accesses |= 1U << e->fault_access_type;
		s->stats.repeats++;
		goto out;
	}
	if (slot < 0) {
		s->stats.dropped++;
		goto out;
	}
	f = &s->fault[slot];
	f->gen = (f->gen + 1) & 0xFFFFFF ?: 1;
	f->read = false;
	f->f = (struct luvm_fault) {
		.id = f->gen << 8 | slot,
		.channel = c->id,
		.va = e->fault_address & PAGE_MASK,
		.gpu_ns = e->timestamp,
		.host_ns = ktime_get_ns(),
		.type = e->fault_type,
		.access = e->fault_access_type,
		.flags = (replayable ? LUVM_F_REPLAYABLE : 0) |
			 (e->is_virtual ? 0 : LUVM_F_PHYSICAL) |
			 (e->fault_source.client_type == UVM_FAULT_CLIENT_TYPE_HUB ? LUVM_F_HUB : 0),
		.gpc = replayable ? e->fault_source.gpc_id : 0,
		.client = e->fault_source.client_id,
		.veid = e->fault_source.ve_id,
		.accesses = 1U << e->fault_access_type,
	};
	s->key[slot] = key;
	s->fifo[s->head++ % LUVM_FAULTS_MAX] = slot;
	s->stats.faults++;
	s->stats.open++;
	fresh = true;
out:
	raw_spin_unlock_irqrestore(&s->flock, flags);
	if (fresh) {
		wake_up_interruptible(&s->wait);
		if (s->event)
			eventfd_signal(s->event);
	}
}
NOKPROBE_SYMBOL(note_fault);

static void packet(const uvm_fault_buffer_entry_t *e, bool replayable)
{
	struct channel *c;

	rcu_read_lock();
	hash_for_each_possible_rcu(instances, c, node, e->instance_ptr.address) {
		if (c->instance == e->instance_ptr.address && c->aperture == e->instance_ptr.aperture) {
			note_fault(c, e, replayable);
			break;
		}
	}
	rcu_read_unlock();
}
NOKPROBE_SYMBOL(packet);

/* Both functions fill their third argument. */
static int parse_enter(struct kretprobe_instance *ri, struct pt_regs *regs)
{
	*(unsigned long *)ri->data = regs_get_kernel_argument(regs, 2);
	return 0;
}
NOKPROBE_SYMBOL(parse_enter);

static int replayable_parsed(struct kretprobe_instance *ri, struct pt_regs *regs)
{
	if ((NV_STATUS)regs_return_value(regs) == NV_OK)
		packet(*(const uvm_fault_buffer_entry_t **)ri->data, true);
	return 0;
}
NOKPROBE_SYMBOL(replayable_parsed);

static int non_replayable_parsed(struct kretprobe_instance *ri, struct pt_regs *regs)
{
	packet(*(const uvm_fault_buffer_entry_t **)ri->data, false);
	return 0;
}
NOKPROBE_SYMBOL(non_replayable_parsed);

/* ---- the probes, there while a session is ------------------------------------------------- */

static DEFINE_MUTEX(probes_lock);
static unsigned int probes_users;
static struct kretprobe replayable_probe, non_replayable_probe;
static struct kretprobe *probes[] = { &replayable_probe, &non_replayable_probe };

static void probe_init(struct kretprobe *p, const char *symbol, kretprobe_handler_t parsed)
{
	*p = (struct kretprobe) {
		.kp.symbol_name = symbol,
		.entry_handler = parse_enter,
		.handler = parsed,
		.data_size = sizeof(unsigned long),
	};
}

/* The caller holds a file of nvidia-uvm, so the probed code cannot go away. */
static int probes_get(void)
{
	int r = 0;

	mutex_lock(&probes_lock);
	if (!probes_users) {
		probe_init(&replayable_probe,
			   "nvidia_uvm:uvm_hal_turing_fault_buffer_parse_replayable_entry", replayable_parsed);
		probe_init(&non_replayable_probe,
			   "nvidia_uvm:uvm_hal_turing_fault_buffer_parse_non_replayable_entry",
			   non_replayable_parsed);
		r = register_kretprobes(probes, ARRAY_SIZE(probes));
	}
	if (!r)
		probes_users++;
	mutex_unlock(&probes_lock);
	return r;
}

static void probes_put(void)
{
	mutex_lock(&probes_lock);
	if (!--probes_users)
		unregister_kretprobes(probes, ARRAY_SIZE(probes));
	mutex_unlock(&probes_lock);
}

static u64 probes_missed(void)
{
	u64 n = 0;
	int i;

	for (i = 0; i < ARRAY_SIZE(probes); i++)
		n += READ_ONCE(probes[i]->nmissed) + READ_ONCE(probes[i]->kp.nmissed);
	return n;
}

/* ---- channels ----------------------------------------------------------------------------- */

static struct channel *channel_of(struct session *s, u32 id)
{
	return id && id <= LUVM_CHANNELS_MAX ? s->channel[id - 1] : NULL;
}

static void forget_faults(struct session *s, struct channel *c)
{
	u32 i, tail = s->tail, head = s->tail;

	for (i = 0; i < LUVM_FAULTS_MAX; i++) {
		if (s->key[i] && s->fault[i].f.channel == c->id) {
			s->key[i] = 0;
			s->stats.open--;
		}
	}
	/* Its id may be given to another channel. */
	memset(s->repaired, 0, sizeof(s->repaired));
	for (i = tail; i != s->head; i++) {
		u16 slot = s->fifo[i % LUVM_FAULTS_MAX];

		if (s->key[slot])
			s->fifo[head++ % LUVM_FAULTS_MAX] = slot;
	}
	s->head = head;
}

static void stop_channel(struct channel *c, bool immediate)
{
	struct session *s = c->session;
	unsigned long flags;
	bool stopped;

	raw_spin_lock_irqsave(&s->flock, flags);
	stopped = c->stopped;
	c->stopped = true;
	if (!stopped)
		forget_faults(s, c);
	raw_spin_unlock_irqrestore(&s->flock, flags);
	if (stopped)
		return;
	/* A graphics channel cannot have run unbound. */
	if (c->bound || c->info.channelEngineType != UVM_GPU_CHANNEL_ENGINE_TYPE_GR)
		nvUvmInterfaceStopChannel(c->rm, immediate);
	WRITE_ONCE(c->last, jiffies);
}

/* The caller lets go of the channel in `slot`. It need not wait: the RM keeps the instance block and
 * the channel's number until reap() gives them back, even when the channel itself is freed. */
static void part(struct session *s, u32 slot)
{
	struct channel *c = s->channel[slot];

	stop_channel(c, true);
	c->parted = jiffies;
	list_add_tail(&c->gone, &s->parting);
	s->channel[slot] = NULL;
}

/* Move the channels to `gone` whose packets have all been read, see QUIET_MS. */
static void collect(struct session *s, struct list_head *gone)
{
	struct channel *c, *next;

	list_for_each_entry_safe(c, next, &s->parting, gone) {
		if (time_before_eq(jiffies, READ_ONCE(c->last) + msecs_to_jiffies(QUIET_MS))) {
			if (time_before(jiffies, c->parted + msecs_to_jiffies(QUIET_MAX_MS)))
				continue;
			pr_warn("faults of stopped channel %u:%u still arrive after %u ms\n",
				c->info.runlistId, c->info.chId, QUIET_MAX_MS);
		}
		list_move_tail(&c->gone, gone);
	}
}

static void put_channels(struct list_head *gone)
{
	struct channel *c, *next;

	if (list_empty(gone))
		return;
	mutex_lock(&instances_lock);
	list_for_each_entry(c, gone, gone)
		hash_del_rcu(&c->node);
	mutex_unlock(&instances_lock);
	synchronize_rcu();
	list_for_each_entry_safe(c, next, gone, gone) {
		nvUvmInterfaceReleaseChannel(c->rm);
		kfree(c);
	}
}

static void reap(struct work_struct *work)
{
	struct session *s = container_of(work, struct session, reap.work);
	LIST_HEAD(gone);
	bool more;

	mutex_lock(&s->lock);
	collect(s, &gone);
	more = !list_empty(&s->parting);
	mutex_unlock(&s->lock);
	put_channels(&gone);
	if (more)
		schedule_delayed_work(&s->reap, msecs_to_jiffies(QUIET_MS / 4));
}

/* A caller that hangs must not keep nvidia-uvm replaying for ever. */
static void watchdog(struct work_struct *work)
{
	struct session *s = container_of(work, struct session, watch.work);
	u64 now = ktime_get_ns();
	unsigned long flags;
	int i;

	mutex_lock(&s->lock);
	for (i = 0; i < LUVM_FAULTS_MAX; i++) {
		struct channel *c = NULL;
		u64 va = 0;

		raw_spin_lock_irqsave(&s->flock, flags);
		if (s->key[i] && (s64)(now - s->fault[i].f.host_ns) > (s64)s->timeout_ns) {
			c = channel_of(s, s->fault[i].f.channel);
			va = s->fault[i].f.va;
			s->stats.timeouts++;
		}
		raw_spin_unlock_irqrestore(&s->flock, flags);
		if (!c)
			continue;
		pr_warn("fault at %#llx open for more than %llu ms, stopping channel %u:%u\n", va,
			div_u64(s->timeout_ns, NSEC_PER_MSEC), c->info.runlistId, c->info.chId);
		stop_channel(c, true);
	}
	mutex_unlock(&s->lock);
	schedule_delayed_work(&s->watch, s->period);
}

/* ---- the session -------------------------------------------------------------------------- */

/* Undo attach(), complete or not. */
static void detach(struct session *s)
{
	LIST_HEAD(gone);
	u32 i;

	for (i = 0; i < LUVM_CHANNELS_MAX; i++)
		if (s->channel[i])
			part(s, i);
	while (!list_empty(&s->parting)) {
		msleep(QUIET_MS / 4);
		collect(s, &gone);
	}
	put_channels(&gone);
	if (s->probed)
		probes_put();
	if (s->vas)
		nvUvmInterfaceAddressSpaceDestroy(s->vas);
	if (s->device)
		nvUvmInterfaceDeviceDestroy(s->device);
	if (s->rm)
		nvUvmInterfaceSessionDestroy(s->rm);
	if (s->registered)
		nvUvmInterfaceUnregisterGpu(&s->uuid);
	if (s->event)
		eventfd_ctx_put(s->event);
	if (s->uvm)
		fput(s->uvm);
	put_pid(s->owner);
	s->attached = false;
	s->probed = false;
	s->vas = NULL;
	s->device = NULL;
	s->rm = NULL;
	s->registered = false;
	s->event = NULL;
	s->uvm = NULL;
	s->owner = NULL;
}

/* Take the caller's /dev/nvidia-uvm, if it belongs to the nvidia-uvm this module was built for. */
static int take_uvm(struct session *s, int fd)
{
	struct module *owner;

	s->uvm = fget(fd);
	if (!s->uvm)
		return -EBADF;
	owner = s->uvm->f_op->owner;
	if (!owner || strcmp(module_name(owner), "nvidia_uvm"))
		return -EINVAL;
	if (!owner->version || strcmp(owner->version, NV_VERSION_STRING)) {
		pr_err("nvidia-uvm is %s, this module was built for " NV_VERSION_STRING "\n",
		       owner->version ?: "of an unknown version");
		return -ENOEXEC;
	}
	return 0;
}

static int rm_attach(struct session *s, struct luvm_attach *a)
{
	UvmGpuClientInfo client = { .hClient = a->h_client };
	UvmGpuAddressSpaceInfo vas_info = {};
	UvmGpuPlatformInfo gpu_platform = {};
	UvmPlatformInfo platform = {};
	UvmGpuInfo *gpu;
	NV_STATUS st;

	gpu = kzalloc(sizeof(*gpu), GFP_KERNEL);
	if (!gpu)
		return -ENOMEM;
	st = nvUvmInterfaceRegisterGpu(&s->uuid, &gpu_platform);
	if (st != NV_OK)
		goto out;
	s->registered = true;
	st = nvUvmInterfaceGetGpuInfo(&s->uuid, &client, gpu);
	if (st != NV_OK)
		goto out;
	st = nvUvmInterfaceSessionCreate(&s->rm, &platform);
	if (st != NV_OK) {
		s->rm = NULL;
		goto out;
	}
	st = nvUvmInterfaceDeviceCreate(s->rm, gpu, &s->uuid, &s->device, NV_FALSE);
	if (st != NV_OK) {
		s->device = NULL;
		goto out;
	}
	st = nvUvmInterfaceDupAddressSpace(s->device, a->h_client, a->h_vaspace, &s->vas, &vas_info);
	if (st != NV_OK)
		s->vas = NULL;
	a->big_page_size = vas_info.bigPageSize;
out:
	kfree(gpu);
	a->rm_status = st;
	return st == NV_OK ? 0 : -EIO;
}

static int attach(struct session *s, struct luvm_attach *a)
{
	u32 ms = a->timeout_ms ?: TIMEOUT_MS;
	int r;

	if (s->attached)
		return -EBUSY;
	if (!capable(CAP_SYS_ADMIN))
		return -EPERM;
	if (a->reserved || ms > TIMEOUT_MAX_MS)
		return -EINVAL;
	r = take_uvm(s, a->uvm_fd);
	if (r)
		goto fail;
	if (a->event_fd >= 0) {
		s->event = eventfd_ctx_fdget(a->event_fd);
		if (IS_ERR(s->event)) {
			r = PTR_ERR(s->event);
			s->event = NULL;
			goto fail;
		}
	}
	memcpy(s->uuid.uuid, a->gpu_uuid, sizeof(s->uuid.uuid));
	r = rm_attach(s, a);
	if (r)
		goto fail;
	r = probes_get();
	if (r) {
		pr_err("no probe on nvidia-uvm's fault parser: %d\n", r);
		goto fail;
	}
	s->probed = true;
	s->h_client = a->h_client;
	s->owner = get_pid(task_tgid(current));
	s->timeout_ns = (u64)ms * NSEC_PER_MSEC;
	s->period = msecs_to_jiffies(clamp(ms / 4, 10U, 1000U));
	smp_store_release(&s->attached, true);
	schedule_delayed_work(&s->watch, s->period);
	return 0;
fail:
	detach(s);
	return r;
}

static int retain(struct session *s, struct luvm_retain *a)
{
	const UvmGpuChannelInstanceInfo *in;
	struct channel *c, *other;
	NV_STATUS st;
	int i, slot;

	if (a->reserved)
		return -EINVAL;
	for (slot = 0; slot < LUVM_CHANNELS_MAX && s->channel[slot]; slot++)
		;
	if (slot == LUVM_CHANNELS_MAX)
		return -ENOSPC;
	c = kzalloc(sizeof(*c), GFP_KERNEL);
	if (!c)
		return -ENOMEM;
	st = nvUvmInterfaceRetainChannel(s->vas, s->h_client, a->h_channel, &c->rm, &c->info);
	a->rm_status = st;
	if (st != NV_OK) {
		kfree(c);
		return -EIO;
	}
	in = &c->info;
	c->session = s;
	c->id = slot + 1;
	c->instance = in->base;
	c->aperture = in->sysmem ? UVM_APERTURE_SYS : UVM_APERTURE_VID;
	c->last = jiffies;

	mutex_lock(&instances_lock);
	hash_for_each_possible(instances, other, node, c->instance) {
		if (other->instance == c->instance && other->aperture == c->aperture) {
			mutex_unlock(&instances_lock);
			nvUvmInterfaceReleaseChannel(c->rm);
			kfree(c);
			return -EEXIST;
		}
	}
	hash_add_rcu(instances, &c->node, c->instance);
	mutex_unlock(&instances_lock);
	s->channel[slot] = c;

	a->channel = c->id;
	a->engine = in->channelEngineType;
	a->runlist = in->runlistId;
	a->chid = in->chId;
	a->tsg = in->tsgId;
	a->subctx = in->bInSubctx ? in->subctxId : ~0U;
	a->sysmem = in->sysmem;
	a->instance = in->base;
	a->clear_faulted_token = in->clearFaultedToken;
	a->resources = min_t(u32, in->resourceCount, LUVM_RESOURCES_MAX);
	/* As nvidia-uvm rounds them (uvm_user_channel.c). */
	for (i = 0; i < a->resources; i++) {
		const UvmGpuChannelResourceInfo *r = &in->resourceInfo[i];
		u64 page = r->resourceInfo.pageSize;

		a->resource[i] = (struct luvm_resource) {
			.size = roundup(r->resourceInfo.size, page),
			.align = max(r->alignment, page),
			.page_size = page,
			.rm_id = r->resourceId,
			.sysmem = r->resourceInfo.sysmem,
		};
	}
	return 0;
}

static int get_ptes(struct session *s, struct luvm_ptes *a)
{
	struct channel *c = channel_of(s, a->channel);
	UvmGpuExternalMappingInfo map = {};
	u64 size, page;
	NV_STATUS st;
	int r = 0;

	if (!c || a->resource >= c->info.resourceCount)
		return -ENOENT;
	page = c->info.resourceInfo[a->resource].resourceInfo.pageSize;
	size = roundup(c->info.resourceInfo[a->resource].resourceInfo.size, page);
	if (!IS_ALIGNED(a->offset, page) || a->offset >= size || a->bytes < 16 || a->bytes > LUVM_PTES_MAX)
		return -EINVAL;
	/* Zeroed: only what the RM wrote may reach the caller. */
	map.pteBuffer = kvzalloc(a->bytes, GFP_KERNEL);
	if (!map.pteBuffer)
		return -ENOMEM;
	map.pteBufferSize = a->bytes;
	st = nvUvmInterfaceGetChannelResourcePtes(s->vas, c->info.resourceInfo[a->resource].resourceDescriptor,
						  a->offset, size - a->offset, &map);
	a->rm_status = st;
	if (st != NV_OK) {
		r = -EIO;
	} else if (map.numWrittenPtes * map.pteSize > a->bytes) {
		r = -EOVERFLOW;
	} else {
		a->count = map.numWrittenPtes;
		a->remaining = map.numRemainingPtes;
		a->pte_size = map.pteSize;
		if (copy_to_user(u64_to_user_ptr(a->ptes), map.pteBuffer, map.numWrittenPtes * map.pteSize))
			r = -EFAULT;
	}
	kvfree(map.pteBuffer);
	return r;
}

static int bind(struct session *s, struct luvm_bind *a)
{
	UvmGpuChannelResourceBindParams params[LUVM_RESOURCES_MAX] = {};
	struct channel *c = channel_of(s, a->channel);
	NV_STATUS st;
	u32 i;

	if (!c)
		return -ENOENT;
	if (c->bound || c->stopped)
		return -EBUSY;
	if (a->reserved || a->count != c->info.resourceCount || a->count > LUVM_RESOURCES_MAX)
		return -EINVAL;
	for (i = 0; i < a->count; i++) {
		const UvmGpuChannelResourceInfo *r = &c->info.resourceInfo[i];
		u64 page = r->resourceInfo.pageSize;
		u64 size = roundup(r->resourceInfo.size, page);

		if (!a->va[i] || !IS_ALIGNED(a->va[i], max(r->alignment, page)) ||
		    a->va[i] >= VA_LIMIT || size > VA_LIMIT - a->va[i])
			return -EINVAL;
		params[i].resourceId = r->resourceId;
		params[i].resourceVa = a->va[i];
	}
	st = nvUvmInterfaceBindChannelResources(c->rm, params);
	a->rm_status = st;
	if (st != NV_OK)
		return -EIO;
	c->bound = true;
	return 0;
}

static int stop(struct session *s, const struct luvm_stop *a)
{
	struct channel *c = channel_of(s, a->channel);

	if (!c)
		return -ENOENT;
	if (a->immediate > 1)
		return -EINVAL;
	stop_channel(c, a->immediate);
	return 0;
}

static int release(struct session *s, u32 id)
{
	if (!channel_of(s, id))
		return -ENOENT;
	part(s, id - 1);
	schedule_delayed_work(&s->reap, msecs_to_jiffies(QUIET_MS) + 1);
	return 0;
}

/* With `until`, fault `id` was repaired before that time of the GPU's clock. */
static int ack(struct session *s, u32 id, u64 until)
{
	u32 slot = id & 0xFF;
	unsigned long flags;
	int r = -ENOENT;

	raw_spin_lock_irqsave(&s->flock, flags);
	if (s->key[slot] && s->fault[slot].f.id == id && s->fault[slot].read) {
		if (until) {
			u32 i = hash_64(s->key[slot], REPAIRED_BITS);

			s->repaired[i].key = s->key[slot];
			s->repaired[i].until = until;
		}
		s->key[slot] = 0;
		s->stats.open--;
		r = 0;
	}
	raw_spin_unlock_irqrestore(&s->flock, flags);
	return r;
}

static void get_stats(struct session *s, struct luvm_stats *a)
{
	unsigned long flags;

	raw_spin_lock_irqsave(&s->flock, flags);
	*a = s->stats;
	raw_spin_unlock_irqrestore(&s->flock, flags);
	a->missed = probes_missed();
}

/* ---- the file ----------------------------------------------------------------------------- */

static int may_use(struct session *s)
{
	if (!smp_load_acquire(&s->attached))
		return -ENOTCONN;
	return s->owner == task_tgid(current) ? 0 : -EPERM;
}

static int session_ioctl(struct session *s, unsigned int cmd, void *arg)
{
	int r;

	if (cmd == LUVM_ATTACH)
		return attach(s, arg);
	r = may_use(s);
	if (r)
		return r;
	switch (cmd) {
	case LUVM_RETAIN:
		return retain(s, arg);
	case LUVM_PTES:
		return get_ptes(s, arg);
	case LUVM_BIND:
		return bind(s, arg);
	case LUVM_STOP:
		return stop(s, arg);
	case LUVM_RELEASE:
		return release(s, *(u32 *)arg);
	case LUVM_STATS:
		get_stats(s, arg);
		return 0;
	}
	return -ENOTTY;
}

static long luvm_ioctl(struct file *file, unsigned int cmd, unsigned long arg)
{
	struct session *s = file->private_data;
	void __user *user = (void __user *)arg;
	size_t size = _IOC_SIZE(cmd);
	struct luvm_repaired repaired;
	void *a;
	u32 id;
	long r;

	/* The way out of a fault: no allocation, and not behind a slow RM call. */
	if (cmd == LUVM_ACK) {
		r = may_use(s);
		if (r)
			return r;
		return get_user(id, (u32 __user *)user) ? -EFAULT : ack(s, id, 0);
	}
	if (cmd == LUVM_REPAIRED) {
		r = may_use(s);
		if (r)
			return r;
		return copy_from_user(&repaired, user, sizeof(repaired)) ? -EFAULT : ack(s, repaired.id, repaired.gpu_ns);
	}
	switch (cmd) {
	case LUVM_ATTACH:
	case LUVM_RETAIN:
	case LUVM_PTES:
	case LUVM_BIND:
	case LUVM_STOP:
	case LUVM_RELEASE:
	case LUVM_STATS:
		break;
	default:
		return -ENOTTY;
	}
	a = kzalloc(size, GFP_KERNEL);
	if (!a)
		return -ENOMEM;
	if ((_IOC_DIR(cmd) & _IOC_WRITE) && copy_from_user(a, user, size)) {
		kfree(a);
		return -EFAULT;
	}
	mutex_lock(&s->lock);
	r = session_ioctl(s, cmd, a);
	mutex_unlock(&s->lock);
	/* With an error too: rm_status says why. */
	if ((_IOC_DIR(cmd) & _IOC_READ) && copy_to_user(user, a, size) && !r)
		r = -EFAULT;
	kfree(a);
	return r;
}

static bool faults_waiting(struct session *s)
{
	return READ_ONCE(s->head) != READ_ONCE(s->tail);
}

static size_t take_faults(struct session *s, struct luvm_fault *out, size_t max)
{
	unsigned long flags;
	size_t n = 0;

	raw_spin_lock_irqsave(&s->flock, flags);
	while (n < max && s->tail != s->head) {
		struct fault *f = &s->fault[s->fifo[s->tail++ % LUVM_FAULTS_MAX]];

		f->read = true;
		out[n++] = f->f;
	}
	raw_spin_unlock_irqrestore(&s->flock, flags);
	return n;
}

static ssize_t luvm_read(struct file *file, char __user *buf, size_t count, loff_t *pos)
{
	struct session *s = file->private_data;
	struct luvm_fault out[8];
	size_t n, done = 0;
	int r = may_use(s);

	if (r)
		return r;
	if (count < sizeof(out[0]))
		return -EINVAL;
	while (count - done >= sizeof(out[0])) {
		n = take_faults(s, out, min(ARRAY_SIZE(out), (count - done) / sizeof(out[0])));
		if (!n) {
			if (done)
				break;
			if (file->f_flags & O_NONBLOCK)
				return -EAGAIN;
			if (wait_event_interruptible(s->wait, faults_waiting(s)))
				return -ERESTARTSYS;
			continue;
		}
		if (copy_to_user(buf + done, out, n * sizeof(out[0])))
			return -EFAULT;
		done += n * sizeof(out[0]);
	}
	return done;
}

static __poll_t luvm_poll(struct file *file, poll_table *wait)
{
	struct session *s = file->private_data;

	if (may_use(s))
		return EPOLLERR;
	poll_wait(file, &s->wait, wait);
	return faults_waiting(s) ? EPOLLIN | EPOLLRDNORM : 0;
}

static int luvm_open(struct inode *inode, struct file *file)
{
	struct session *s = kvzalloc(sizeof(*s), GFP_KERNEL);

	if (!s)
		return -ENOMEM;
	mutex_init(&s->lock);
	raw_spin_lock_init(&s->flock);
	init_waitqueue_head(&s->wait);
	INIT_LIST_HEAD(&s->parting);
	INIT_DELAYED_WORK(&s->reap, reap);
	INIT_DELAYED_WORK(&s->watch, watchdog);
	file->private_data = s;
	return nonseekable_open(inode, file);
}

static int luvm_release(struct inode *inode, struct file *file)
{
	struct session *s = file->private_data;

	cancel_delayed_work_sync(&s->watch);
	cancel_delayed_work_sync(&s->reap);
	detach(s);
	kvfree(s);
	return 0;
}

static const struct file_operations luvm_fops = {
	.owner = THIS_MODULE,
	.open = luvm_open,
	.release = luvm_release,
	.read = luvm_read,
	.poll = luvm_poll,
	.unlocked_ioctl = luvm_ioctl,
};

static struct miscdevice luvm_dev = {
	.minor = MISC_DYNAMIC_MINOR,
	.name = "leandro_uvm",
	.fops = &luvm_fops,
	.mode = 0666,
};

/* 0 when `name` is loaded in the version this module was built for. */
static int check_version(const char *name)
{
	char path[48], version[32] = {};
	struct file *f;
	loff_t pos = 0;
	ssize_t n;

	snprintf(path, sizeof(path), "/sys/module/%s/version", name);
	f = filp_open(path, O_RDONLY, 0);
	if (IS_ERR(f))
		return PTR_ERR(f);
	n = kernel_read(f, version, sizeof(version) - 1, &pos);
	filp_close(f, NULL);
	if (n < 0)
		return n;
	strim(version);
	if (strcmp(version, NV_VERSION_STRING)) {
		pr_err("%s is %s, this module was built for " NV_VERSION_STRING "\n", name, version);
		return -ENOEXEC;
	}
	return 0;
}

static int __init luvm_init(void)
{
	int r = check_version("nvidia");

	if (r)
		return r;
	/* It may be loaded later: LUVM_ATTACH looks again. */
	r = check_version("nvidia_uvm");
	if (r && r != -ENOENT)
		return r;
	return misc_register(&luvm_dev);
}

static void __exit luvm_exit(void)
{
	misc_deregister(&luvm_dev);
}

module_init(luvm_init);
module_exit(luvm_exit);
MODULE_LICENSE("Dual MIT/GPL");
MODULE_AUTHOR("Silas Müller <github@silasmueller.de>");
MODULE_DESCRIPTION("Channels with caller-owned page tables and their replayable faults");
