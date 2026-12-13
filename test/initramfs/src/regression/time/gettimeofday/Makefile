# SPDX-License-Identifier: MPL-2.0

# Run only in a disposable VM with control of the system clock.
ifneq ($(TEST_ISOLATED_SYSTEM),1)
C_OBJS_FILTER += clock_adjustment
endif

include ../../common/Makefile
