/* SPDX-License-Identifier: GPL-2.0-only OR MIT */
/* SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> */
/*
 * What the driver's own headers need, in place of nvidia-uvm's uvm_linux.h, uvm_common.h and
 * uvm_processors.h, which depend on its generated conftest headers. The declarations this module
 * uses come from the driver's files unchanged; `make check` compares the layouts.
 */
#ifndef LEANDRO_UVM_LINUX_H
#define LEANDRO_UVM_LINUX_H

#define __UVM_COMMON_H__
#define __UVM_PROCESSORS_H__

#include <linux/bug.h>
#include <linux/list.h>
#include <linux/log2.h>
#include <linux/minmax.h>
#include <linux/pci.h>
#include <linux/sort.h>
#include <linux/types.h>

#define UVM_ASSERT(x)		do { } while (0)
#define UVM_CMP_DEFAULT(a, b)	cmp_int(a, b)

#endif
