// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <assert.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static double now(void)
{
	struct timespec t;
	assert(clock_gettime(CLOCK_MONOTONIC, &t) == 0);
	return t.tv_sec + t.tv_nsec / 1e9;
}

static void pin(int cpu)
{
	cpu_set_t mask;
	CPU_ZERO(&mask);
	CPU_SET(cpu, &mask);
	assert(sched_setaffinity(0, sizeof(mask), &mask) == 0);
	assert(sched_getcpu() == cpu);
}

static void burn(double seconds)
{
	double end = now() + seconds;
	while (now() < end)
		__asm__ volatile("" ::: "memory");
}

static void actual_nice(int nice)
{
	struct {
		uint32_t size, policy;
		uint64_t flags;
		int32_t nice;
		uint32_t priority;
		uint64_t runtime, deadline, period;
	} attr = { .size = 48, .policy = SCHED_OTHER, .nice = nice },
	  actual = { 0 };
	assert(syscall(SYS_sched_setattr, 0, &attr, 0) == 0);
	assert(syscall(SYS_sched_getattr, 0, &actual, sizeof(actual), 0) == 0);
	assert(actual.policy == SCHED_OTHER && actual.nice == nice);
}

// Two runnable peers keep a task with an obsolete source-queue clock behind
// both peers. One peer alone would let it run at the next time-slice switch.
int main(void)
{
	setvbuf(stdout, NULL, _IOLBF, 4096);
	cpu_set_t original;
	assert(sched_getaffinity(0, sizeof(original), &original) == 0);
	int cpus[2], n = 0;
	for (int cpu = 0; cpu < CPU_SETSIZE && n < 2; cpu++)
		if (CPU_ISSET(cpu, &original))
			cpus[n++] = cpu;
	if (n < 2) {
		puts("MIGRATE_SKIP needs two CPUs");
		return 0;
	}
	pin(cpus[0]);
	int ready[2], go[2];
	assert(pipe(ready) == 0 && pipe(go) == 0);
	pid_t competitors[2];
	for (int i = 0; i < 2; i++) {
		competitors[i] = fork();
		assert(competitors[i] >= 0);
		if (!competitors[i]) {
			close(ready[0]);
			close(go[1]);
			pin(cpus[1]);
			actual_nice(0);
			assert(write(ready[1], "R", 1) == 1);
			close(ready[1]);
			char token;
			assert(read(go[0], &token, 1) == 1);
			close(go[0]);
			burn(8);
			_exit(0);
		}
	}
	close(ready[1]);
	close(go[0]);
	for (int i = 0; i < 2; i++) {
		char token;
		assert(read(ready[0], &token, 1) == 1);
	}
	close(ready[0]);
	actual_nice(18);
	burn(1);
	assert(write(go[1], "GG", 2) == 2);
	close(go[1]);
	usleep(50000);
	double start = now();
	pin(cpus[1]);
	double elapsed = now() - start;
	for (int i = 0; i < 2; i++) {
		int status;
		kill(competitors[i], SIGTERM);
		assert(waitpid(competitors[i], &status, 0) == competitors[i]);
	}
	actual_nice(0);
	assert(sched_setaffinity(0, sizeof(original), &original) == 0);
	printf("MIGRATE_LATENCY seconds=%.6f competitors=2\n", elapsed);
	printf("MIGRATE_DONE passed=%d\n", elapsed < 1.0);
	return elapsed >= 1.0;
}
