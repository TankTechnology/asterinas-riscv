// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <sys/syscall.h>
#include <sys/times.h>
#include <unistd.h>

#include "../common/test.h"

FN_TEST(times_elapsed)
{
	struct tms before = { 0 }, after = { -1, -1, -1, -1 };
	long start = TEST_SUCC(syscall(SYS_times, &before));

	TEST_SUCC(usleep(50000));
	TEST_RES(syscall(SYS_times, NULL), _ret > start);
	TEST_RES(syscall(SYS_times, &after),
		 _ret > start && after.tms_utime >= before.tms_utime &&
			 after.tms_stime >= before.tms_stime &&
			 after.tms_cutime == before.tms_cutime &&
			 after.tms_cstime == before.tms_cstime);
	TEST_ERRNO(syscall(SYS_times, (void *)1), EFAULT);
}
END_TEST()

FN_TEST(times_user_cpu)
{
	struct tms before = { 0 }, after = { 0 };
	long start = TEST_SUCC(syscall(SYS_times, &before));
	long ticks = TEST_SUCC(sysconf(_SC_CLK_TCK));

	/* Busy userspace must accrue user ticks without arming a CPU timer. */
	alarm(5);
	long now;
	do {
		for (volatile int i = 0; i < 1000000; ++i)
			;
		now = syscall(SYS_times, &after);
	} while (now >= start && now - start < ticks &&
		 after.tms_utime == before.tms_utime);
	alarm(0);
	TEST_RES(now, _ret >= start && after.tms_utime > before.tms_utime);
}
END_TEST()
