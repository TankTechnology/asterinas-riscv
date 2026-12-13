# SPDX-License-Identifier: MPL-2.0

EXTRA_C_FLAGS := -fPIE -pie

# 'MAP_32BIT' is only supported on x86_64 Linux. Filter out this test on
# other platforms.
ifneq ($(HOST_PLATFORM), x86_64-linux)
C_OBJS_FILTER += mmap_32bit
endif

# Run only in a disposable VM with a private ext2 volume at /var/tmp.
ifneq ($(TEST_ISOLATED_SYSTEM),1)
C_OBJS_FILTER += mlock_cache mlock_direct mlock_invalidation_race
endif

include ../../common/Makefile
