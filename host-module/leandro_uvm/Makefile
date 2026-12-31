# SPDX-License-Identifier: GPL-2.0-only OR MIT
# SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
# leandro_uvm host module, optional: see README.md.
ifneq ($(KERNELRELEASE),)

obj-m := leandro_uvm.o
# uvm_linux.h here stands in for the one in nvidia-uvm/, so this directory comes first.
ccflags-y := -I$(src) -I$(NVSRC)/kernel-open/common/inc -I$(NVSRC)/kernel-open/nvidia-uvm \
	-DNVIDIA_UVM_ENABLED -DNV_VERSION_STRING=\"$(NVVER)\" -Wno-unused-function

else

KVER ?= $(shell uname -r)
KDIR ?= /lib/modules/$(KVER)/build
# The driver to build for: the loaded one, whose sources DKMS keeps.
NVSRC ?= /usr/src/nvidia-$(shell cat /sys/module/nvidia/version)
NVVER := $(shell sed -n 's/^NVIDIA_VERSION = //p' $(NVSRC)/version.mk)
NVSYMS ?= $(wildcard /var/lib/dkms/nvidia/$(NVVER)/$(KVER)/$(shell uname -m)/module/Module.symvers)

# Structures shared with the driver.
LAYOUTS := uvm_fault_buffer_entry_struct UvmGpuInfo_tag UvmPlatformInfo_tag UvmGpuAddressSpaceInfo_tag \
	UvmGpuChannelInstanceInfo_tag UvmGpuChannelResourceBindParams_tag UvmGpuExternalMappingInfo_tag

all: modules

modules:
	@test -n "$(NVVER)" || { echo "no driver sources in $(NVSRC); set NVSRC="; exit 1; }
	@test -n "$(NVSYMS)" || { echo "no Module.symvers of nvidia $(NVVER); set NVSYMS="; exit 1; }
	$(MAKE) -C $(KDIR) M=$(CURDIR) NVSRC=$(NVSRC) NVVER=$(NVVER) KBUILD_EXTRA_SYMBOLS=$(NVSYMS) modules

# Compare the layouts with those of the loaded nvidia-uvm.
check: modules
	@for t in $(LAYOUTS); do \
		pahole -C $$t leandro_uvm.ko > .ours; \
		pahole --btf_base /sys/kernel/btf/vmlinux -C $$t /sys/kernel/btf/nvidia_uvm > .theirs; \
		if [ -s .ours ] && cmp -s .ours .theirs; then echo "$$t: same"; \
		else echo "$$t: DIFFERENT"; diff .ours .theirs; rm -f .ours .theirs; exit 1; fi; \
	done; rm -f .ours .theirs

clean:
	$(MAKE) -C $(KDIR) M=$(CURDIR) clean

.PHONY: all modules check clean

endif
