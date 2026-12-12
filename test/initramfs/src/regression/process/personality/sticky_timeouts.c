// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/personality.h>
#include <sys/select.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define CHECK(expr)                                                            \
	do {                                                                   \
		if (!(expr)) {                                                 \
			fprintf(stderr, "line %d: %s (errno %d)\n", __LINE__,   \
				#expr, errno);                                 \
			exit(1);                                               \
		}                                                              \
	} while (0)

static int inherited_value;
static void *check_child(void *unused)
{
	(void)unused;
	CHECK(personality(0xffffffffUL) == inherited_value);
	CHECK(personality(inherited_value & ~STICKY_TIMEOUTS) == inherited_value);
	return NULL;
}

static void check_wait(long number, int sticky, int readonly)
{
	long page = sysconf(_SC_PAGESIZE);
	CHECK(page > 0);
	void *p = mmap(NULL, page, PROT_READ | PROT_WRITE,
		       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	CHECK(p != MAP_FAILED);
	long second_word = 2000000; /* nanoseconds in the pselect6/ppoll ABI */
#ifdef SYS_select
	if (number == SYS_select) {
		second_word = 2000; /* microseconds in the select ABI */
		*(struct timeval *)p = (struct timeval){ .tv_usec = second_word };
	} else
#endif
		*(struct timespec *)p = (struct timespec){ .tv_nsec = second_word };
	if (readonly)
		CHECK(mprotect(p, page, PROT_READ) == 0);
	if (number == SYS_ppoll)
		CHECK(syscall(number, NULL, 0, p, NULL, 0) == 0);
	else
		CHECK(syscall(number, 0, NULL, NULL, NULL, p, NULL) == 0);
	long expected = sticky || readonly ? second_word : 0;
#ifdef SYS_select
	if (number == SYS_select) {
		const struct timeval *tv = p;
		CHECK(tv->tv_sec == 0 && tv->tv_usec == expected);
	} else
#endif
	{
		const struct timespec *ts = p;
		CHECK(ts->tv_sec == 0 && ts->tv_nsec == expected);
	}
	CHECK(munmap(p, page) == 0);
}

int main(void)
{
	int saved = personality(0xffffffffUL);
	CHECK(saved >= 0);
	for (int sticky = 0; sticky <= 1; ++sticky) {
		int value = (saved & ~STICKY_TIMEOUTS) |
			    (sticky ? STICKY_TIMEOUTS : 0);
		CHECK(personality(value) >= 0);
		for (int ro = 0; ro <= 1; ++ro) {
			check_wait(SYS_pselect6, sticky, ro);
			check_wait(SYS_ppoll, sticky, ro);
#ifdef SYS_select
			check_wait(SYS_select, sticky, ro);
#endif
		}
		printf("PASS raw timeout, writable and read-only, sticky=%d\n", sticky);
	}
	inherited_value = personality(0xffffffffUL);
	CHECK(inherited_value == (saved | STICKY_TIMEOUTS));
	pid_t child = fork();
	CHECK(child >= 0);
	if (!child) {
		check_child(NULL);
		_exit(0);
	}
	int status;
	CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status));
	pthread_t thread;
	CHECK(!pthread_create(&thread, NULL, check_child, NULL));
	CHECK(!pthread_join(thread, NULL));
	CHECK(personality(0xffffffffUL) == inherited_value);
	CHECK(personality(saved) == inherited_value);
	puts("PASS fork and pthread inherit a private copy of personality");
	return 0;
}
