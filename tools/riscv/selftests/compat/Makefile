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
BASE := $(filter-out network/ifflags.c network/tcp_bound_retry.c $(FAULT) $(PERF) $(GUEST)/pressure_io.c,$(ALL))
bins = $(addprefix $(OUT)/,$(basename $(notdir $(1))))
ifneq ($(words $(ALL)),$(words $(sort $(notdir $(ALL)))))
$(error Duplicate compatibility probe basename)
endif

.PHONY: all faults perf pressure tcp-retry
all: $(call bins,$(BASE))
faults: $(call bins,$(FAULT))
tcp-retry: $(OUT)/tcp_bound_retry $(OUT)/ifflags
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

.PHONY: fault-initrd
fault-initrd: $(OUT)/faults.cpio.gz

$(OUT)/fault-init: fault_init.c | $(OUT)
	$(CC) -Wall -Werror -O2 -static $< -o $@

$(OUT)/faults.cpio.gz: $(OUT)/fault-init $(call bins,$(FAULT))
	@set -eu; dir=$$(mktemp -d); trap 'rm -rf "$$dir"' EXIT; \
	mkdir "$$dir/root" "$$dir/root/proc" "$$dir/root/ext2" "$$dir/root/exfat"; \
	cp "$<" "$$dir/root/init"; \
	cp $(call bins,$(FAULT)) "$$dir/root/"; \
	(cd "$$dir/root" && find . -print0 > ../files && LC_ALL=C sort -z ../files > ../sorted && \
	    cpio --null -o -H newc --owner=0:0 --quiet < ../sorted > ../initrd); \
	gzip -n -5 -c "$$dir/initrd" > "$$dir/archive"; mv "$$dir/archive" "$@"

# Keep the modified LTP sources away from the frozen syscall suites.
LTP_SRC ?= $(ROOT)/target/ltp/src
LTP_TAG := 20260529
OPENFILE := testcases/kernel/fs/openfile/openfile.c
SHM_TEST := testcases/kernel/mem/mtest07/shm_test.c
MUSL_CC ?= riscv64-linux-musl-gcc
MUSL_FLAGS := -O2 -static -s -pthread -I$(LTP_SRC)/include -I$(LTP_SRC)/include/old \
              -idirafter /usr/riscv64-linux-gnu/include \
              -L/usr/riscv64-linux-musl/lib/musl/lib -L/usr/riscv64-linux-gnu/lib

.PHONY: ltp-extras
ltp-extras: | $(OUT)
	@set -eu; dir=$$(mktemp -d); trap 'rm -rf "$$dir"' EXIT; \
	git -C "$(LTP_SRC)" archive $(LTP_TAG) $(OPENFILE) $(SHM_TEST) > "$$dir/src.tar"; \
	tar -xf "$$dir/src.tar" -C "$$dir"; \
	for name in openfile-musl-stack openfile-exit-flush shm-test-tcg-size; do \
	    (cd "$$dir" && git apply --unidiff-zero "$(abspath $(GUEST))/$$name.patch"); \
	done; \
	$(MUSL_CC) $(MUSL_FLAGS) -fmacro-prefix-map="$$dir/=" "$$dir/$(OPENFILE)" "$(LTP_SRC)/lib/libltp.a" -lm -o "$$dir/openfile"; \
	$(MUSL_CC) $(MUSL_FLAGS) -fmacro-prefix-map="$$dir/=" "$$dir/$(SHM_TEST)" -o "$$dir/shm_test_tcg16"; \
	install -m755 "$$dir/openfile" "$$dir/shm_test_tcg16" "$(OUT)/"
