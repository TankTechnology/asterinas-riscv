// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

int main(void)
{
	const int notifications[] = { SIGEV_THREAD, SIGEV_SIGNAL,
				      SIGEV_THREAD_ID };
	for (unsigned int i = 0;
	     i < sizeof(notifications) / sizeof(notifications[0]); i++) {
		struct sigevent event = { .sigev_notify = notifications[i],
					  .sigev_signo = SIGRTMIN };
		event._sigev_un._tid = syscall(SYS_gettid);
		int timerid = -1;
		// A raw SIGEV_THREAD request used to panic in timer_create().
		assert(syscall(SYS_timer_create, CLOCK_MONOTONIC, &event,
			       &timerid) == 0);
		assert(syscall(SYS_timer_delete, timerid) == 0);
		const int invalid[] = { -1, 0, SIGRTMAX + 1, 256 + SIGRTMIN };
		for (unsigned int j = 0;
		     j < sizeof(invalid) / sizeof(invalid[0]); j++) {
			event.sigev_signo = invalid[j];
			errno = 0;
			assert(syscall(SYS_timer_create, CLOCK_MONOTONIC,
				       &event, &timerid) == -1);
			assert(errno == EINVAL);
		}
	}
	puts("TIMER_SIGEV_THREAD_PASS");
	return 0;
}
