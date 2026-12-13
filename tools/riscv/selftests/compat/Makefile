# SPDX-License-Identifier: MPL-2.0
# Cross-build only. No target executes a guest binary.
ROOT := ../../../..
TESTS := $(ROOT)/test/initramfs/src/regression
OUT ?= $(ROOT)/target/rv64-compat
CROSS_COMPILE ?= riscv64-linux-gnu-
CC := $(CROSS_COMPILE)gcc
CFLAGS := -static -O2 -Wall -Werror -pthread -D__asterinas__ -I$(TESTS)
MAIN := $(addprefix $(TESTS)/,fs/procfs/ip_local_reserved_ports.c fs/symlink/openat2_links.c \
        ipc/futex/requeue.c network/tcp_user_buffer_prefault.c network/udp_user_buffer_prefault.c)
FAULT := fs/ext2/durability_cut.c fs/ext2/flush_eio.c fs/ext2/msync_eio.c fs/sync/exfat_flush_eio.c
GUEST := ../../ltp/guest
DIAGNOSTICS := $(wildcard $(GUEST)/*_compat.c)
PERF := $(wildcard ../../perf/probes/*.c) ../../perf/syscall_microbench.c
ALL := $(wildcard */*.c */*/*.c) $(MAIN) $(DIAGNOSTICS) $(PERF) $(GUEST)/pressure_io.c
BASE := $(filter-out $(FAULT) $(PERF) $(GUEST)/pressure_io.c,$(ALL))
bins = $(addprefix $(OUT)/,$(basename $(notdir $(1))))
ifneq ($(words $(ALL)),$(words $(sort $(notdir $(ALL)))))
$(error Duplicate compatibility probe basename)
endif

.PHONY: all faults perf pressure
all: $(call bins,$(BASE))
faults: $(call bins,$(FAULT))
perf: $(call bins,$(PERF))
pressure: $(call bins,$(GUEST)/pressure_io.c)
$(OUT):
	mkdir -p "$@"

define build_probe
$(call bins,$(1)): $(1) | $(OUT)
	$$(CC) $$(CFLAGS) -MMD -MP -MF $$@.d $$< -o $$@ $$(LDLIBS) -lrt
endef
$(foreach source,$(ALL),$(eval $(call build_probe,$(source))))
-include $(addsuffix .d,$(call bins,$(ALL)))
