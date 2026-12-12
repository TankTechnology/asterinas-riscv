// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mount.h>
#include <sys/wait.h>
#include <unistd.h>

static unsigned long free_memory_kb(void)
{
	FILE *stream = fopen("/proc/meminfo", "r");
	assert(stream);
	char line[256];
	unsigned long value = 0;
	while (fgets(line, sizeof(line), stream)) {
		if (sscanf(line, "MemFree: %lu kB", &value) == 1)
			break;
	}
	assert(fclose(stream) == 0);
	assert(value > 0);
	return value;
}

static void fork_and_reap(void)
{
	pid_t child = fork();
	assert(child >= 0);
	if (child == 0)
		_exit(0);
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

int main(void)
{
	setvbuf(stdout, NULL, _IOLBF, 4096);
	int standalone_init = getpid() == 1;
	if (standalone_init)
		assert(mount("proc", "/proc", "proc", 0, NULL) == 0);

	cpu_set_t original, pinned;
	CPU_ZERO(&original);
	assert(sched_getaffinity(0, sizeof(original), &original) == 0);
	int cpu;
	for (cpu = 0; cpu < CPU_SETSIZE && !CPU_ISSET(cpu, &original); cpu++)
		;
	assert(cpu < CPU_SETSIZE);
	CPU_ZERO(&pinned);
	CPU_SET(cpu, &pinned);
	assert(sched_setaffinity(0, sizeof(pinned), &pinned) == 0);
	for (int i = 0; i < 16; i++)
		fork_and_reap();
	usleep(1000000);
	unsigned long before = free_memory_kb();
	unsigned long minimum = before;
	for (int i = 0; i < 600; i++) {
		// Fail before exhausting memory if reaped children retain resources.
		assert(free_memory_kb() > 64 * 1024);
		fork_and_reap();
		unsigned long current = free_memory_kb();
		if (current < minimum)
			minimum = current;
	}
	usleep(200000);
	unsigned long after = free_memory_kb();
	assert(sched_setaffinity(0, sizeof(original), &original) == 0);
	printf("FORK_REAP_MEMORY before_kb=%lu minimum_kb=%lu after_kb=%lu\n",
	       before, minimum, after);
	// Allow bounded allocator/cache growth, but no growth per reaped child.
	if (standalone_init) {
		int passed = after + 16 * 1024 >= before &&
			     minimum + 64 * 1024 >= before;
		printf("FORK_REAP_TEST_DONE passed=%d\n", passed);
		for (;;)
			pause();
	}
	assert(after + 16 * 1024 >= before);
	assert(minimum + 64 * 1024 >= before);
	return 0;
}
