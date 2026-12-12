// SPDX-License-Identifier: MPL-2.0

// The RISC-V times syscall was absent despite available process CPU accounting.
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/times.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static volatile unsigned long work;

static uint64_t nanoseconds(clockid_t id)
{
	struct timespec value;
	assert(!clock_gettime(id, &value));
	return (uint64_t)value.tv_sec * 1000000000 + value.tv_nsec;
}

static clock_t snapshot(struct tms *value)
{
	memset(value, 0xff, sizeof(*value));
	long elapsed = syscall(SYS_times, value);
	assert(elapsed >= 0);
	assert(value->tms_utime >= 0 && value->tms_stime >= 0 &&
	       value->tms_cutime >= 0 && value->tms_cstime >= 0);
	return elapsed;
}

static void burn_user(unsigned int ms)
{
	uint64_t deadline =
		nanoseconds(CLOCK_THREAD_CPUTIME_ID) + (uint64_t)ms * 1000000;
	do {
		for (unsigned int i = 0; i < 20000; i++)
			work = work * 1664525 + i + 1013904223;
	} while (nanoseconds(CLOCK_THREAD_CPUTIME_ID) < deadline);
}

static uint64_t system_microseconds(void)
{
	struct rusage usage;
	assert(!getrusage(RUSAGE_SELF, &usage));
	return (uint64_t)usage.ru_stime.tv_sec * 1000000 +
	       usage.ru_stime.tv_usec;
}

static void burn_system(unsigned int ms)
{
	uint64_t deadline = system_microseconds() + (uint64_t)ms * 1000;
	uint64_t wall_deadline = nanoseconds(CLOCK_MONOTONIC) + 3000000000;
	for (;;) {
		for (unsigned int i = 0; i < 1000; i++)
			assert(syscall(SYS_getpid) > 0);
		if (system_microseconds() >= deadline)
			return;
		assert(nanoseconds(CLOCK_MONOTONIC) < wall_deadline);
	}
}

static clock_t timeval_ticks(struct timeval value)
{
	return value.tv_sec * 100 + value.tv_usec / 10000;
}

static void compare_usage(struct tms value, int who)
{
	struct rusage usage;
	assert(!getrusage(who, &usage));
	clock_t user = who == RUSAGE_CHILDREN ? value.tms_cutime :
						value.tms_utime;
	clock_t system = who == RUSAGE_CHILDREN ? value.tms_cstime :
						  value.tms_stime;
	clock_t expected_user = timeval_ticks(usage.ru_utime);
	clock_t expected_system = timeval_ticks(usage.ru_stime);
	assert(user <= expected_user && expected_user - user <= 3);
	assert(system <= expected_system && expected_system - system <= 3);
}

static void *thread_work(void *unused)
{
	(void)unused;
	burn_user(120);
	return NULL;
}

static void verify(int variant)
{
	assert(sysconf(_SC_CLK_TCK) == 100);
	struct tms before, after;
	if (variant == 0) {
		snapshot(&before);
		compare_usage(before, RUSAGE_SELF);
		struct tms libc_value;
		assert(times(&libc_value) >= 0);
		assert(libc_value.tms_utime >= before.tms_utime &&
		       libc_value.tms_stime >= before.tms_stime);
	} else if (variant == 1) {
		assert(syscall(SYS_times, NULL) >= 0);
	} else if (variant == 2) {
		assert(syscall(SYS_times, (void *)-1) == -1 && errno == EFAULT);
	} else if (variant == 3) {
		long size = sysconf(_SC_PAGESIZE);
		char *map = mmap(NULL, size * 2, PROT_READ | PROT_WRITE,
				 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
		assert(map != MAP_FAILED);
		assert(!mprotect(map + size, size, PROT_NONE));
		assert(syscall(SYS_times, map + size - sizeof(clock_t)) == -1 &&
		       errno == EFAULT);
		assert(!munmap(map, size * 2));
	} else if (variant == 4 || variant == 5) {
		snapshot(&before);
		if (variant == 4)
			burn_user(150);
		else
			burn_system(150);
		snapshot(&after);
		assert(variant == 4 ? after.tms_utime >= before.tms_utime + 5 :
				      after.tms_stime >= before.tms_stime + 5);
		compare_usage(after, RUSAGE_SELF);
	} else if (variant == 6) {
		snapshot(&before);
		int ready[2];
		assert(!pipe(ready));
		pid_t child = fork();
		assert(child >= 0);
		if (!child) {
			assert(!close(ready[0]));
			burn_user(80);
			burn_system(80);
			assert(write(ready[1], "r", 1) == 1);
			assert(!close(ready[1]));
			_exit(0);
		}
		assert(!close(ready[1]));
		char byte;
		assert(read(ready[0], &byte, 1) == 1 && !close(ready[0]));
		snapshot(&after);
		assert(after.tms_cutime == before.tms_cutime &&
		       after.tms_cstime == before.tms_cstime);
		int status;
		assert(waitpid(child, &status, 0) == child &&
		       WIFEXITED(status) && !WEXITSTATUS(status));
		snapshot(&after);
		assert(after.tms_cutime > before.tms_cutime &&
		       after.tms_cstime > before.tms_cstime);
		compare_usage(after, RUSAGE_CHILDREN);
	} else if (variant == 7) {
		snapshot(&before);
		pthread_t thread;
		assert(!pthread_create(&thread, NULL, thread_work, NULL));
		assert(!pthread_join(thread, NULL));
		snapshot(&after);
		assert(after.tms_utime >= before.tms_utime + 5);
		compare_usage(after, RUSAGE_SELF);
	} else if (variant == 8) {
		clock_t start = snapshot(&before);
		assert(!usleep(200000));
		clock_t end = snapshot(&after);
		assert(end >= start + 15);
		assert(after.tms_utime + after.tms_stime - before.tms_utime -
			       before.tms_stime <
		       5);
	} else if (variant == 9) {
		uint64_t begin = nanoseconds(CLOCK_MONOTONIC);
		clock_t first = snapshot(&before);
		assert(!usleep(120000));
		clock_t last = snapshot(&after);
		uint64_t end = nanoseconds(CLOCK_MONOTONIC);
		int64_t actual = (last - first) * 10000000;
		int64_t expected = end - begin;
		// At the supported 25 Hz setting, times() is quantized to 40 ms.
		assert(actual > 0 && actual - expected < 50000000 &&
		       expected - actual < 50000000);
	} else
		assert(0);
}

int main(void)
{
	int passed = 0;
	for (int variant = 0; variant < 10; variant++) {
		fflush(NULL);
		pid_t child = fork();
		assert(child >= 0);
		if (!child) {
			alarm(5);
			verify(variant);
			_exit(0);
		}
		int status;
		assert(waitpid(child, &status, 0) == child);
		int valid = WIFEXITED(status) && !WEXITSTATUS(status);
		passed += valid;
		printf("TIMES_ACCOUNTING_CASE variant=%d status=%d passed=%d\n",
		       variant, status, valid);
	}
	printf("TIMES_ACCOUNTING_%s cases=%d/10\n",
	       passed == 10 ? "PASS" : "FAIL", passed);
	return passed != 10;
}
