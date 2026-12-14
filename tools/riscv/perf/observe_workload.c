// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <stdint.h>

__attribute__((noinline)) uint64_t observe_compute_hot(uint64_t count)
{
	uint64_t value = 1;
	for (uint64_t i = 0; i < count; i++)
		value = value * UINT64_C(6364136223846793005) + i;
	return value;
}

#ifndef SHARED_WORKLOAD
#include <dlfcn.h>
#include <inttypes.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

__attribute__((noinline)) uint64_t observe_syscall_hot(uint64_t count)
{
	uint64_t value = 0;
	for (uint64_t i = 0; i < count; i++)
		value += syscall(SYS_getppid) > 0;
	return value;
}

__attribute__((noinline)) uint64_t observe_getpid_hot(uint64_t count)
{
	uint64_t value = 0;
	for (uint64_t i = 0; i < count; i++)
		value += syscall(SYS_getpid) > 0;
	return value;
}

static uint64_t now_ns(clockid_t clock)
{
	struct timespec now;
	if (clock_gettime(clock, &now))
		exit(2);
	return (uint64_t)now.tv_sec * 1000000000 + now.tv_nsec;
}

static uint64_t usage_ns(struct timeval value)
{
	return (uint64_t)value.tv_sec * 1000000000 +
	       (uint64_t)value.tv_usec * 1000;
}

int main(int argc, char **argv)
{
	if (argc != 3 && argc != 4)
		return 2;
	alarm(20);
	char *end;
	uint64_t count = strtoull(argv[2], &end, 10);
	if (*end || !count)
		return 2;
	uint64_t (*work)(uint64_t) = observe_compute_hot;
	void *library = NULL;
	if (!strcmp(argv[1], "getpid")) {
		work = observe_getpid_hot;
	} else if (!strcmp(argv[1], "syscall") || !strcmp(argv[1], "getppid")) {
		work = observe_syscall_hot;
	} else if (!strcmp(argv[1], "dso")) {
		library = dlopen("libperf-observe.so", RTLD_NOW);
		if (!library ||
		    !(work = dlsym(library, "observe_compute_hot"))) {
			fprintf(stderr, "dlopen/dlsym: %s\n", dlerror());
			return 2;
		}
	} else if (strcmp(argv[1], "compute")) {
		return 2;
	}
	if (argc == 4) {
		if (strcmp(argv[3], "wait"))
			return 2;
		sigset_t signals;
		sigemptyset(&signals);
		sigaddset(&signals, SIGUSR1);
		if (sigprocmask(SIG_BLOCK, &signals, NULL))
			return 2;
		printf("READY %d\n", getpid());
		fflush(stdout);
		int signal;
		if (sigwait(&signals, &signal))
			return 2;
	}
	struct rusage before, after;
	if (getrusage(RUSAGE_SELF, &before))
		return 2;
	uint64_t cpu_start = now_ns(CLOCK_PROCESS_CPUTIME_ID);
	uint64_t start = now_ns(CLOCK_MONOTONIC);
	uint64_t value = work(count);
	uint64_t elapsed = now_ns(CLOCK_MONOTONIC) - start;
	uint64_t cpu_elapsed = now_ns(CLOCK_PROCESS_CPUTIME_ID) - cpu_start;
	if (getrusage(RUSAGE_SELF, &after))
		return 2;
	printf("{\"pid\":%d,\"cpu\":%d,\"elapsed_ns\":%" PRIu64
	       ",\"cpu_ns\":%" PRIu64 ",\"user_cpu_ns\":%" PRIu64
	       ",\"system_cpu_ns\":%" PRIu64 ",\"iterations\":%" PRIu64
	       ",\"checksum\":%" PRIu64 "}\n",
	       getpid(), sched_getcpu(), elapsed, cpu_elapsed,
	       usage_ns(after.ru_utime) - usage_ns(before.ru_utime),
	       usage_ns(after.ru_stime) - usage_ns(before.ru_stime), count,
	       value);
	if (library)
		dlclose(library);
	return 0;
}
#endif
