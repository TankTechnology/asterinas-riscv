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

ifeq ($(HOST_PLATFORM), x86_64-linux)
SUBDIRS += \
	arch_prctl \
	fork
endif

include ../common/Makefile

$(OBJ_OUTPUT_DIR)/robust_list $(OBJ_OUTPUT_DIR)/kcmp $(OBJ_OUTPUT_DIR)/io_context $(OBJ_OUTPUT_DIR)/rusage_switches: EXTRA_C_FLAGS += -pthread
