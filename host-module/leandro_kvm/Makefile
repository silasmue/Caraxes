# SPDX-License-Identifier: GPL-2.0-only
# SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
# leandro_kvm host module, optional: see README.md.
obj-m := leandro_kvm.o

KDIR ?= /lib/modules/$(shell uname -r)/build

all: modules lkvm-test

modules:
	$(MAKE) -C $(KDIR) M=$(CURDIR) modules

lkvm-test: lkvm-test.c leandro_kvm.h
	$(CC) -O2 -Wall -static -pthread -o $@ $<

clean:
	$(MAKE) -C $(KDIR) M=$(CURDIR) clean
	rm -f lkvm-test

.PHONY: all modules clean
