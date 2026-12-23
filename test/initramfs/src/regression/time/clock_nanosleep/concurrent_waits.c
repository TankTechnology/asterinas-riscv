// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <pthread.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/select.h>
#include <time.h>
#include <unistd.h>

#define MAX_CPUS 4

static pthread_barrier_t start;

struct worker {
	int cpu;
	long delay_ns;
};

static int64_t now_ns(void)
{
	struct timespec ts;
	assert(clock_gettime(CLOCK_MONOTONIC, &ts) == 0);
	return (int64_t)ts.tv_sec * 1000000000 + ts.tv_nsec;
}

static void *run_waits(void *arg)
{
	const struct worker *worker = arg;
	cpu_set_t mask;
	CPU_ZERO(&mask);
	CPU_SET(worker->cpu, &mask);
	assert(sched_setaffinity(0, sizeof(mask), &mask) == 0);

	int ret = pthread_barrier_wait(&start);
	assert(ret == 0 || ret == PTHREAD_BARRIER_SERIAL_THREAD);
	for (int i = 0; i < 8; i++) {
		struct timespec delay = { .tv_nsec = worker->delay_ns };
		int64_t deadline = now_ns() + worker->delay_ns;
		if (i % 2)
			assert(nanosleep(&delay, NULL) == 0);
		else
			assert(pselect(0, NULL, NULL, NULL, &delay, NULL) == 0);
		assert(now_ns() >= deadline);
	}
	return NULL;
}

int main(void)
{
	cpu_set_t allowed;
	CPU_ZERO(&allowed);
	assert(sched_getaffinity(0, sizeof(allowed), &allowed) == 0);

	// Overlap short and long deadlines on each available CPU.
	struct worker workers[2 * MAX_CPUS];
	pthread_t threads[2 * MAX_CPUS];
	int count = 0;
	for (int cpu = 0; cpu < CPU_SETSIZE && count < 2 * MAX_CPUS; cpu++) {
		if (!CPU_ISSET(cpu, &allowed))
			continue;
		workers[count++] = (struct worker){ cpu, 25000000 };
		workers[count++] = (struct worker){ cpu, 1000000 };
	}
	assert(count > 0);
	// Bound lost wakeups without asserting a scheduler latency budget.
	alarm(15);
	assert(pthread_barrier_init(&start, NULL, count) == 0);
	for (int i = 0; i < count; i++)
		assert(pthread_create(&threads[i], NULL, run_waits,
				      &workers[i]) == 0);
	for (int i = 0; i < count; i++)
		assert(pthread_join(threads[i], NULL) == 0);
	assert(pthread_barrier_destroy(&start) == 0);
	alarm(0);
	printf("CONCURRENT_WAITS_PASS cpus=%d\n", count / 2);
	return 0;
}
