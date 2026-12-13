// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <unistd.h>

static long peak(int who)
{
	struct rusage usage;
	assert(getrusage(who, &usage) == 0);
	return usage.ru_maxrss;
}

static void touch_and_release(size_t bytes)
{
	volatile char *mapping = mmap(NULL, bytes, PROT_READ | PROT_WRITE,
				      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	assert(mapping != MAP_FAILED);
	long page_size = sysconf(_SC_PAGESIZE);
	assert(page_size > 0);
	for (size_t i = 0; i < bytes; i += page_size)
		mapping[i] = 1;
	assert(munmap((void *)mapping, bytes) == 0);
}

int main(int argc, char **argv)
{
	const long kib = 1024;
	if (argc == 2) {
		assert(peak(RUSAGE_SELF) >= strtol(argv[1], NULL, 10));
		return 0;
	}
	long initial = peak(RUSAGE_SELF);
	touch_and_release(8 * kib * kib);
	long high = peak(RUSAGE_SELF);
	printf("peak before %ld after unmap %ld KiB\n", initial, high);
	assert(high >= 8 * kib && peak(RUSAGE_THREAD) >= high);
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		assert(peak(RUSAGE_SELF) < high && peak(RUSAGE_CHILDREN) == 0);
		touch_and_release(16 * kib * kib);
		char expected[32];
		snprintf(expected, sizeof(expected), "%ld", peak(RUSAGE_SELF));
		execl("/proc/self/exe", argv[0], expected, (char *)NULL);
		_exit(127);
	}
	int status;
	struct rusage waited;
	assert(wait4(child, &status, 0, &waited) == child && status == 0);
	printf("wait4 %ld reaped %ld KiB\n", waited.ru_maxrss, peak(RUSAGE_CHILDREN));
	assert(waited.ru_maxrss >= 16 * kib);
	assert(peak(RUSAGE_CHILDREN) == waited.ru_maxrss);
	puts("RUSAGE_RSS_PASS");
}
