# SPDX-License-Identifier: MPL-2.0

EXTRA_C_FLAGS := -static -lpthread

# These probes require PID namespace support. Build them explicitly for bring-up.
ifneq ($(TEST_PID_NAMESPACE),1)
C_OBJS_FILTER += pid_init_signals proc_pid_view sysv_pid_view proc_mount_scope
endif

include ../../common/Makefile
