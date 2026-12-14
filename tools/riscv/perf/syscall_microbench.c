// SPDX-License-Identifier: MPL-2.0

// Run in an idle four-CPU guest. Counters are private during measurement so
// the measurement harness does not introduce shared-cache-line contention.
#define _GNU_SOURCE
#include <assert.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define WORKERS 4
#define REPEATS 3
#define BATCH 256
#define SAMPLE_NS 1000000000ULL

struct result {
	unsigned ready;
	uint64_t count, start, end, cpu_ns, checksum, histogram[WORKERS];
	int cpu_start, cpu_end, error;
};
struct shared {
	unsigned started;
	uint64_t start;
	struct result results[WORKERS];
};
static const char *names[] = { "getpid", "getuid", "umask", "dup_close", "mix" };
static uint64_t clock_ns(clockid_t id)
{
	struct timespec now;
	assert(clock_gettime(id, &now) == 0);
	return (uint64_t)now.tv_sec * 1000000000ULL + now.tv_nsec;
}
static long operation(int test, int fd)
{
	long value = 0;
	if (test == 3 || test == 4) {
		int copy = dup(fd);
		if (copy < 0 || close(copy))
			return -1;
	}
	if (test == 0 || test == 4)
		value += syscall(SYS_getpid);
	if (test == 1 || test == 4)
		value += syscall(SYS_getuid);
	if (test == 2 || test == 4)
		value += syscall(SYS_umask, 022);
	return value;
}
static void child(struct shared *s, int index, int copies, int pinned, int test)
{
	cpu_set_t affinity;
	CPU_ZERO(&affinity);
	for (int cpu = 0; cpu < WORKERS; ++cpu)
		if (pinned ? cpu == index : cpu < copies)
			CPU_SET(cpu, &affinity);
	assert(sched_setaffinity(0, sizeof(affinity), &affinity) == 0);
	int pipefd[2];
	assert(pipe(pipefd) == 0 && close(pipefd[1]) == 0);
	struct result r = {0};
	__atomic_store_n(&s->results[index].ready, 1, __ATOMIC_RELEASE);
	uint64_t startup_deadline = clock_ns(CLOCK_MONOTONIC) + 3000000000ULL;
	while (!__atomic_load_n(&s->started, __ATOMIC_ACQUIRE)) {
		if (clock_ns(CLOCK_MONOTONIC) > startup_deadline)
			_exit(121);
		usleep(100);
	}
	while (clock_ns(CLOCK_MONOTONIC) < s->start) {}
	r.start = clock_ns(CLOCK_MONOTONIC);
	r.cpu_start = sched_getcpu();
	uint64_t cpu_start = clock_ns(CLOCK_THREAD_CPUTIME_ID);
	do {
		int cpu = sched_getcpu();
		if (cpu < 0 || cpu >= WORKERS) {
			r.error = 1;
			break;
		}
		for (int i = 0; i < BATCH; ++i) {
			long value = operation(test, pipefd[0]);
			if (value < 0) { r.error = 2; break; }
			r.checksum += (uint64_t)value;
			++r.count;
			++r.histogram[cpu];
		}
		r.end = clock_ns(CLOCK_MONOTONIC);
	} while (!r.error && r.end < s->start + SAMPLE_NS);
	r.cpu_ns = clock_ns(CLOCK_THREAD_CPUTIME_ID) - cpu_start;
	r.cpu_end = sched_getcpu();
	assert(close(pipefd[0]) == 0);
	s->results[index] = r;
	_exit(r.error ? 122 : 0);
}
static int sample(int test, int copies, int pinned, int repeat)
{
	struct shared *s = mmap(NULL, sizeof(*s), PROT_READ | PROT_WRITE,
			       MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	assert(s != MAP_FAILED);
	pid_t pids[WORKERS];
	int created = 0, passed = 1;
	for (; created < copies; ++created) {
		pids[created] = fork();
		if (pids[created] < 0) { passed = 0; break; }
		if (!pids[created]) child(s, created, copies, pinned, test);
	}
	uint64_t deadline = clock_ns(CLOCK_MONOTONIC) + 3000000000ULL;
	while (passed) {
		int ready = 0;
		for (int i = 0; i < created; ++i)
			ready += __atomic_load_n(&s->results[i].ready, __ATOMIC_ACQUIRE) != 0;
		if (ready == copies) break;
		if (clock_ns(CLOCK_MONOTONIC) >= deadline) { passed = 0; break; }
		usleep(1000);
	}
	s->start = clock_ns(CLOCK_MONOTONIC) + 20000000ULL;
	__atomic_store_n(&s->started, 1, __ATOMIC_RELEASE);
	if (!passed)
		for (int i = 0; i < created; ++i) kill(pids[i], SIGKILL);
	for (int i = 0; i < created; ++i) {
		int status;
		if (waitpid(pids[i], &status, 0) != pids[i] ||
		    !WIFEXITED(status) || WEXITSTATUS(status)) passed = 0;
	}
	uint64_t count = 0, end = s->start;
	for (int i = 0; i < created; ++i) {
		struct result *r = &s->results[i];
		passed &= r->count > 0 && !r->error && r->start >= s->start &&
			r->start - s->start < 100000000ULL && r->end >= s->start + SAMPLE_NS &&
			r->end - s->start < 1300000000ULL;
		if (pinned) {
			int expected_cpu = copies == 1 ? 0 : i;
			passed &= r->cpu_start == expected_cpu && r->cpu_end == expected_cpu;
			for (int cpu = 0; cpu < WORKERS; ++cpu)
				if (cpu != expected_cpu) passed &= r->histogram[cpu] == 0;
		}
		printf("MICRO_WORKER test=%s copies=%d placement=%s repeat=%d worker=%d count=%llu start=%llu end=%llu cpu_ns=%llu cpu_start=%d cpu_end=%d hist=%llu,%llu,%llu,%llu\n",
		       names[test], copies, pinned ? "pinned" : "auto", repeat, i,
		       (unsigned long long)r->count, (unsigned long long)r->start,
		       (unsigned long long)r->end, (unsigned long long)r->cpu_ns,
		       r->cpu_start, r->cpu_end,
		       (unsigned long long)r->histogram[0], (unsigned long long)r->histogram[1],
		       (unsigned long long)r->histogram[2], (unsigned long long)r->histogram[3]);
		count += r->count;
		if (r->end > end) end = r->end;
	}
	printf("MICRO_RESULT test=%s copies=%d placement=%s repeat=%d count=%llu elapsed_ns=%llu throughput=%.6f passed=%d\n",
	       names[test], copies, pinned ? "pinned" : "auto", repeat,
	       (unsigned long long)count, (unsigned long long)(end-s->start),
	       end > s->start ? (double)count * 1e9 / (end-s->start) : 0.0, passed);
	assert(munmap(s, sizeof(*s)) == 0);
	return passed;
}
// Keep the original 36-sample campaign as the default. The short scaling
// run pins one child per CPU and rotates the order across measured rounds.
static int scaling(void)
{
	const int widths[] = { 1, 2, 4 };
	for (int repeat = 0; repeat <= REPEATS; ++repeat) {
		for (int i = 0; i < 3; ++i) {
			int copies = widths[(i + repeat) % 3];
			if (!sample(0, copies, 1, repeat))
				return 1;
		}
	}
	printf("SCALING_DONE warmup=3 samples=%d passed=1\n", REPEATS * 3);
	return 0;
}

int main(int argc, char **argv)
{
	if (argc > 2 || (argc == 2 && strcmp(argv[1], "--scaling")))
		return 2;
	assert(setvbuf(stdout, NULL, _IOLBF, 0) == 0);
	cpu_set_t allowed;
	assert(sched_getaffinity(0, sizeof(allowed), &allowed) == 0);
	for (int cpu = 0; cpu < WORKERS; ++cpu) assert(CPU_ISSET(cpu, &allowed));
	if (argc == 2)
		return scaling();
	for (int test = 0; test < 5; ++test)
		for (int mode = 0; mode < 3; ++mode) {
			if (mode == 2 && test != 0 && test != 4) continue;
			for (int repeat = 1; repeat <= REPEATS; ++repeat)
				if (!sample(test, mode ? WORKERS : 1, mode != 2, repeat)) return 1;
		}
	puts("MICRO_DONE samples=36 passed=1");
	return 0;
}
