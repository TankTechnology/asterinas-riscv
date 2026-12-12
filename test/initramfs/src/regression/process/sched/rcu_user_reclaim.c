// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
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

static void reclamation_snapshot(const char *phase, int iteration)
{
	FILE *stream = fopen("/proc/sys/kernel/asterinas_tlb_flush_stats", "r");
	if (!stream)
		return;
	printf("RCU_STATE_BEGIN phase=%s iteration=%d\n", phase, iteration);
	char line[512];
	while (fgets(line, sizeof(line), stream))
		if (!strncmp(line, "rcu", 3))
			fputs(line, stdout);
	assert(fclose(stream) == 0);
	puts("RCU_STATE_END");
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
	if (CPU_COUNT(&original) < 2) {
		puts("RCU_BUSY_SKIP requires_two_cpus");
		return 0;
	}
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

	int ready[2];
	assert(pipe(ready) == 0);
	pid_t busy = fork();
	assert(busy >= 0);
	if (busy == 0) {
		cpu_set_t other;
		CPU_ZERO(&other);
		int last = cpu;
		for (int i = 0; i < CPU_SETSIZE; i++)
			if (CPU_ISSET(i, &original))
				last = i;
		assert(last != cpu);
		CPU_SET(last, &other);
		assert(sched_setaffinity(0, sizeof(other), &other) == 0);
		close(ready[0]);
		assert(write(ready[1], "R", 1) == 1);
		close(ready[1]);
		// No syscalls or voluntary task switches: timer IRQs still occur.
		for (;;)
			__asm__ volatile("" ::: "memory");
	}
	close(ready[1]);
	char token;
	assert(read(ready[0], &token, 1) == 1);
	close(ready[0]);
	usleep(200000);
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
	reclamation_snapshot("busy", 600);

	assert(kill(busy, SIGTERM) == 0);
	int busy_status;
	assert(waitpid(busy, &busy_status, 0) == busy);
	assert(WIFSIGNALED(busy_status));
	usleep(1000000);
	reclamation_snapshot("stopped", 600);
	printf("RCU_BUSY_RECOVERY after_busy_kb=%lu after_stop_kb=%lu\n", after,
	       free_memory_kb());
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
