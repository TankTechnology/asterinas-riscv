# SPDX-License-Identifier: MPL-2.0

SUBDIRS := \
	clone3 \
	cpu_affinity \
	execve \
	exit \
	fork_c \
	getcpu \
	getpid \
	personality \
	prctl \
	pthread \
	ptrace \
	sched \
	signal \
	syslog \

ifeq ($(HOST_PLATFORM), x86_64-linux)
SUBDIRS += \
	arch_prctl \
	fork
endif

ifeq ($(HOST_PLATFORM), riscv64-linux)
SUBDIRS += riscv_flush_icache
endif

include ../common/Makefile

$(OBJ_OUTPUT_DIR)/rseq $(OBJ_OUTPUT_DIR)/io_context: EXTRA_C_FLAGS += -pthread
