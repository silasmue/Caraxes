// SPDX-License-Identifier: GPL-2.0-only
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
/* ktimes: times of named kernel functions in the calls of one program, as lines in the trace buffer. Diagnosis in a guest. */
#include <linux/module.h>
#include <linux/kprobes.h>
#include <linux/sched.h>
#include <linux/slab.h>

static char *list[64];
static int n;
module_param_array_named(fns, list, charp, &n, 0444);
static char *comm = "memlat";
module_param(comm, charp, 0444);
static struct kretprobe *rp;
struct d { u64 t; };

static int in(struct kretprobe_instance *i, struct pt_regs *r)
{
	if (strcmp(current->comm, comm))
		return 1;
	((struct d *)i->data)->t = ktime_get_ns();
	trace_printk("> %s\n", get_kretprobe(i)->kp.symbol_name);
	return 0;
}

static int out(struct kretprobe_instance *i, struct pt_regs *r)
{
	trace_printk("< %s %llu\n", get_kretprobe(i)->kp.symbol_name, (ktime_get_ns() - ((struct d *)i->data)->t) / 100);
	return 0;
}

static int __init ktimes_init(void)
{
	int i, e;

	rp = kcalloc(n, sizeof(*rp), GFP_KERNEL);
	if (!rp)
		return -ENOMEM;
	for (i = 0; i < n; i++) {
		rp[i].kp.symbol_name = list[i];
		rp[i].entry_handler = in;
		rp[i].handler = out;
		rp[i].data_size = sizeof(struct d);
		rp[i].maxactive = 64;
		e = register_kretprobe(&rp[i]);
		if (e)
			pr_info("ktimes: %s: %d\n", list[i], e);
	}
	return 0;
}
module_init(ktimes_init);
MODULE_LICENSE("GPL");
MODULE_DESCRIPTION("times of named kernel functions");
