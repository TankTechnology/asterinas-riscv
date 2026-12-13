# SPDX-License-Identifier: MPL-2.0

# Run only in a disposable SMP VM with a private cgroup v2 hierarchy.
ifneq ($(TEST_ISOLATED_SYSTEM),1)
C_OBJS_FILTER += migration_latency cgroup_cpu cgroup_memory
endif

include ../../common/Makefile
