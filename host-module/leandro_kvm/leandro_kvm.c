// SPDX-License-Identifier: GPL-2.0-only
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
/*
 * leandro_kvm: answer the registers of an emulated device inside KVM.
 *
 * An experiment, optional for Leandro VFIO. A register access normally leaves KVM, wakes the VMM's
 * thread, crosses a socket to the device process and comes back. Here a device on KVM's MMIO bus
 * reads the register from memory shared with the device process, and puts a store into a ring
 * there. It touches no GPU and knows nothing about one.
 *
 * KVM exports kvm_io_bus_register_dev() to no module. It is looked up by name, which is fine for an
 * experiment and nothing to send upstream.
 */
#define pr_fmt(fmt) KBUILD_MODNAME ": " fmt

#include <linux/delay.h>
#include <linux/eventfd.h>
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/kprobes.h>
#include <linux/kvm_host.h>
#include <linux/miscdevice.h>
#include <linux/module.h>
#include <linux/sched/signal.h>
#include <linux/uaccess.h>
#include <linux/vmalloc.h>
#include <kvm/iodev.h>

#include "leandro_kvm.h"

struct bus_calls {
	int (*add)(struct kvm *kvm, enum kvm_bus bus, gpa_t addr, int len, struct kvm_io_device *dev);
	int (*del)(struct kvm *kvm, enum kvm_bus bus, struct kvm_io_device *dev);
};

struct window {
	struct kvm_io_device dev;
	struct lkvm_shared *sh;
	struct mutex lock;		/* set up, bind and unbind */

	/* Set once. */
	struct eventfd_ctx *wake;
	u32 size;
	u32 wait_us;

	/* Fixed while the device is on the bus. */
	struct file *vm;		/* pins the VM and kvm.ko */
	struct bus_calls bus;
	gpa_t gpa;
	bool posted;

	spinlock_t ring;		/* head, against other vCPUs */
	u32 head;
};

static unsigned long (*lookup)(const char *name);

static struct kvm *vm_of(struct window *w)
{
	return w->vm->private_data;
}

/* The offset of an access that may be ours, or -1. */
static s64 offset_of(struct window *w, gpa_t addr, int len, u8 *policy)
{
	u64 off = addr - w->gpa;

	if (off >= w->size || len > w->size - off)
		return -1;
	if (w->size > LKVM_REGS_MAX) {
		*policy = READ_ONCE(w->sh->policy[0]) & ~(LKVM_READ | LKVM_STORE);
		return len == 1 || len == 2 || len == 4 || len == 8 ? off : -1;
	}
	*policy = READ_ONCE(w->sh->policy[off / 4]);
	return len == 4 && off % 4 == 0 ? off : -1;
}

/* Against the device: it sets sleeping, then looks at head and reads once more. */
static void wake_sleeper(struct window *w)
{
	smp_mb();
	if (READ_ONCE(w->sh->sleeping)) {
		WRITE_ONCE(w->sh->wakes, w->sh->wakes + 1);
		eventfd_signal(w->wake);
	}
}

static int window_read(struct kvm_vcpu *vcpu, struct kvm_io_device *dev, gpa_t addr, int len, void *val)
{
	struct window *w = container_of(dev, struct window, dev);
	u8 policy;
	s64 off = offset_of(w, addr, len, &policy);
	u32 v;

	if (off < 0 || !(policy & LKVM_READ))
		return -EOPNOTSUPP;
	v = smp_load_acquire(&w->sh->regs[off / 4]);
	memcpy(val, &v, 4);
	/* What the guest stored before this load is visible to whoever sees the new count. */
	atomic64_inc_return((atomic64_t *)&w->sh->reads);
	if (policy & LKVM_NOTE)
		wake_sleeper(w);
	return 0;
}

/*
 * Wait until the device is done with entry `seq`. A device that never is costs wait_us per store.
 * After a while the vCPU sleeps between two looks: the device's thread may need this very CPU.
 */
static void wait_done(struct window *w, u32 seq)
{
	u64 start = ktime_get_ns(), waited;

	while ((s32)(smp_load_acquire(&w->sh->tail) - seq) <= 0) {
		waited = ktime_get_ns() - start;
		if (signal_pending(current) || waited > (u64)w->wait_us * NSEC_PER_USEC) {
			WRITE_ONCE(w->sh->timeouts, w->sh->timeouts + 1);
			return;
		}
		if (waited > 50 * NSEC_PER_USEC)
			usleep_range(10, 30);
		else
			cpu_relax();
	}
}

static int window_write(struct kvm_vcpu *vcpu, struct kvm_io_device *dev, gpa_t addr, int len, const void *val)
{
	struct window *w = container_of(dev, struct window, dev);
	struct lkvm_shared *sh = w->sh;
	struct lkvm_entry *e;
	u8 policy;
	s64 off = offset_of(w, addr, len, &policy);
	u64 v = 0;
	u32 seq;

	if (off < 0 || !(policy & (LKVM_STORE | LKVM_POST)))
		return -EOPNOTSUPP;
	memcpy(&v, val, len);
	if (!(policy & LKVM_POST)) {
		smp_store_release(&sh->regs[off / 4], (u32)v);
		return 0;
	}

	spin_lock(&w->ring);
	seq = w->head;
	if (seq - READ_ONCE(sh->tail) >= LKVM_RING) {
		/* Full, or a tail that makes no sense: the VMM's way. The device takes the ring first. */
		sh->full++;
		spin_unlock(&w->ring);
		return -EOPNOTSUPP;
	}
	e = &sh->ring[seq % LKVM_RING];
	WRITE_ONCE(e->offset, (u32)off);
	WRITE_ONCE(e->len, len);
	WRITE_ONCE(e->value, v);
	if (policy & LKVM_STORE)
		smp_store_release(&sh->regs[off / 4], (u32)v);
	w->head = seq + 1;
	smp_store_release(&sh->head, seq + 1);
	sh->writes++;
	spin_unlock(&w->ring);

	wake_sleeper(w);
	if (policy & LKVM_WAIT || !w->posted) {
		WRITE_ONCE(sh->waits, sh->waits + 1);
		wait_done(w, seq);
	}
	return 0;
}

static const struct kvm_io_device_ops window_ops = {
	.read = window_read,
	.write = window_write,
};

static void unbind(struct window *w)
{
	struct kvm *kvm;

	lockdep_assert_held(&w->lock);
	if (!w->vm)
		return;
	kvm = vm_of(w);
	mutex_lock(&kvm->slots_lock);
	/* Returns after every vCPU has left the handlers. */
	w->bus.del(kvm, KVM_MMIO_BUS, &w->dev);
	mutex_unlock(&kvm->slots_lock);
	fput(w->vm);
	w->vm = NULL;
}

static int setup(struct window *w, const struct lkvm_setup *s)
{
	struct eventfd_ctx *wake;

	lockdep_assert_held(&w->lock);
	if (w->wake)
		return -EBUSY;
	if (!s->size || s->size > LKVM_WINDOW_MAX || !PAGE_ALIGNED(s->size) || s->wait_us > LKVM_WAIT_MAX_US ||
	    s->reserved)
		return -EINVAL;
	wake = eventfd_ctx_fdget(s->wake_fd);
	if (IS_ERR(wake))
		return PTR_ERR(wake);
	w->size = s->size;
	w->wait_us = s->wait_us;
	w->wake = wake;
	return 0;
}

static int bind(struct window *w, const struct lkvm_bind *b)
{
	const struct file_operations *vm_fops;
	struct bus_calls bus;
	struct file *vm;
	struct kvm *kvm;
	int r;

	lockdep_assert_held(&w->lock);
	if (!w->wake)
		return -ENXIO;
	if (b->size != w->size || !PAGE_ALIGNED(b->gpa) || b->gpa + b->size < b->gpa ||
	    b->flags & ~LKVM_POSTED_WRITES)
		return -EINVAL;

	vm = fget(b->kvm_fd);
	if (!vm)
		return -EBADF;
	/* With a VM's file in hand kvm.ko stays, so the names cannot go stale. */
	vm_fops = (void *)lookup("kvm:kvm_vm_fops");
	if (!vm_fops)
		vm_fops = (void *)lookup("kvm_vm_fops");
	r = -EINVAL;
	if (!vm_fops || vm->f_op != vm_fops)
		goto put_vm;
	bus.add = (void *)lookup("kvm_io_bus_register_dev");
	bus.del = (void *)lookup("kvm_io_bus_unregister_dev");
	r = -ENOENT;
	if (!bus.add || !bus.del)
		goto put_vm;

	/* From here on the window is where the caller says, or nowhere. */
	unbind(w);
	w->bus = bus;
	w->gpa = b->gpa;
	w->posted = b->flags & LKVM_POSTED_WRITES;
	kvm = vm->private_data;
	mutex_lock(&kvm->slots_lock);
	r = bus.add(kvm, KVM_MMIO_BUS, b->gpa, w->size, &w->dev);
	mutex_unlock(&kvm->slots_lock);
	if (r)
		goto put_vm;
	w->vm = vm;
	return 0;

put_vm:
	fput(vm);
	return r;
}

static long lkvm_ioctl(struct file *f, unsigned int cmd, unsigned long arg)
{
	struct window *w = f->private_data;
	struct lkvm_setup s;
	struct lkvm_bind b;
	long r = 0;

	if (cmd == LKVM_SETUP && copy_from_user(&s, (void __user *)arg, sizeof(s)))
		return -EFAULT;
	if (cmd == LKVM_BIND && copy_from_user(&b, (void __user *)arg, sizeof(b)))
		return -EFAULT;
	mutex_lock(&w->lock);
	switch (cmd) {
	case LKVM_SETUP:
		r = setup(w, &s);
		break;
	case LKVM_BIND:
		r = bind(w, &b);
		break;
	case LKVM_UNBIND:
		unbind(w);
		break;
	default:
		r = -ENOTTY;
	}
	mutex_unlock(&w->lock);
	return r;
}

static int lkvm_mmap(struct file *f, struct vm_area_struct *vma)
{
	struct window *w = f->private_data;

	return remap_vmalloc_range(vma, w->sh, vma->vm_pgoff);
}

static int lkvm_open(struct inode *inode, struct file *f)
{
	struct window *w = kzalloc(sizeof(*w), GFP_KERNEL_ACCOUNT);

	if (!w)
		return -ENOMEM;
	w->sh = vmalloc_user(sizeof(*w->sh));
	if (!w->sh) {
		kfree(w);
		return -ENOMEM;
	}
	w->sh->version = LKVM_VERSION;
	w->sh->ring_entries = LKVM_RING;
	mutex_init(&w->lock);
	spin_lock_init(&w->ring);
	kvm_iodevice_init(&w->dev, &window_ops);
	f->private_data = w;
	return nonseekable_open(inode, f);
}

static int lkvm_release(struct inode *inode, struct file *f)
{
	struct window *w = f->private_data;

	mutex_lock(&w->lock);
	unbind(w);
	mutex_unlock(&w->lock);
	if (w->wake)
		eventfd_ctx_put(w->wake);
	vfree(w->sh);
	kfree(w);
	return 0;
}

static const struct file_operations lkvm_fops = {
	.owner = THIS_MODULE,	/* rmmod is refused while a window is open */
	.open = lkvm_open,
	.release = lkvm_release,
	.unlocked_ioctl = lkvm_ioctl,
	.mmap = lkvm_mmap,
};

static struct miscdevice lkvm_dev = {
	.minor = MISC_DYNAMIC_MINOR,
	.name = "leandro_kvm",
	.fops = &lkvm_fops,
	.mode = 0666,		/* as /dev/kvm: it only reaches a VM whose file the caller has */
};

static int __init lkvm_init(void)
{
	struct kprobe kp = { .symbol_name = "kallsyms_lookup_name" };
	int r;

	BUILD_BUG_ON(offsetof(struct lkvm_shared, policy) != PAGE_SIZE);
	BUILD_BUG_ON(offsetof(struct lkvm_shared, ring) != PAGE_SIZE + LKVM_REGS_MAX / 4 + LKVM_REGS_MAX);
	BUILD_BUG_ON(sizeof(struct lkvm_entry) != 16);
	/* The probe's address can lie behind the function's ENDBR. */
	if (cpu_feature_enabled(X86_FEATURE_IBT))
		return -EOPNOTSUPP;
	r = register_kprobe(&kp);
	if (r)
		return r;
	lookup = (void *)kp.addr;
	unregister_kprobe(&kp);
	r = misc_register(&lkvm_dev);
	if (!r)
		pr_info("version %d, /dev/%s\n", LKVM_VERSION, lkvm_dev.name);
	return r;
}

static void __exit lkvm_exit(void)
{
	misc_deregister(&lkvm_dev);
}

module_init(lkvm_init);
module_exit(lkvm_exit);
MODULE_LICENSE("GPL");
MODULE_AUTHOR("Silas Müller");
MODULE_DESCRIPTION("Registers of an emulated device answered inside KVM (experiment)");
