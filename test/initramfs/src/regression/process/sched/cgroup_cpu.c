// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "../../common/test.h"

#define CGROUP_ROOT "/sys/fs/cgroup"
#define WORKERS 4
#define MILLISECOND 1000000ULL

struct worker {
	pid_t pid;
	int start;
	int result;
};

struct measurement {
	uint64_t runtime;
	int cpu;
};

static struct worker workers[WORKERS];
static char parent[] = CGROUP_ROOT "/aster-cpu-test.XXXXXX";
static char foreground[PATH_MAX], background[PATH_MAX];
static pid_t owner;
static int enabled_cpu;

static void path_for(char output[PATH_MAX], const char *group, const char *name)
{
	CHECK_WITH(snprintf(output, PATH_MAX, "%s/%s", group, name),
		   _ret > 0 && _ret < PATH_MAX);
}

static void write_attribute(const char *group, const char *name, const char *value)
{
	char path[PATH_MAX];
	size_t size = strlen(value);
	int fd;

	path_for(path, group, name);
	fd = CHECK(open(path, O_WRONLY | O_CLOEXEC));
	CHECK_WITH(write(fd, value, size), _ret == (ssize_t)size);
	CHECK(close(fd));
}

static void cleanup(void)
{
	if (getpid() != owner)
		return;
	for (int i = 0; i < WORKERS; i++) {
		if (workers[i].pid > 0) {
			kill(workers[i].pid, SIGKILL);
			waitpid(workers[i].pid, NULL, 0);
		}
	}
	rmdir(foreground);
	rmdir(background);
	rmdir(parent);
	if (enabled_cpu) {
		int fd = open(CGROUP_ROOT "/cgroup.subtree_control",
			      O_WRONLY | O_CLOEXEC);
		if (fd >= 0) {
			write(fd, "-cpu", 4);
			close(fd);
		}
	}
}

static uint64_t clock_ns(clockid_t clock)
{
	struct timespec value;

	CHECK(clock_gettime(clock, &value));
	return value.tv_sec * 1000000000ULL + value.tv_nsec;
}

static struct worker start_worker(const char *group, int cpu)
{
	int start[2], result[2];
	char pid_text[32];
	pid_t pid;

	CHECK(pipe2(start, O_CLOEXEC));
	CHECK(pipe2(result, O_CLOEXEC));
	pid = CHECK(fork());
	if (pid == 0) {
		uint64_t deadline, began;
		struct measurement measured = { 0 };

		close(start[1]);
		close(result[0]);
		if (cpu >= 0) {
			cpu_set_t mask;

			CPU_ZERO(&mask);
			CPU_SET(cpu, &mask);
			CHECK(sched_setaffinity(0, sizeof(mask), &mask));
		}
		CHECK_WITH(read(start[0], &deadline, sizeof(deadline)),
			   _ret == sizeof(deadline));
		measured.cpu = CHECK(sched_getcpu());
		CHECK_WITH(measured.cpu, cpu < 0 || _ret == cpu);
		began = clock_ns(CLOCK_PROCESS_CPUTIME_ID);
		while (clock_ns(CLOCK_MONOTONIC) < deadline)
			for (volatile unsigned int step = 0; step < 4096; step++)
				;
		measured.runtime = clock_ns(CLOCK_PROCESS_CPUTIME_ID) - began;
		CHECK_WITH(write(result[1], &measured, sizeof(measured)),
			   _ret == sizeof(measured));
		_exit(0);
	}
	CHECK(close(start[0]));
	CHECK(close(result[1]));
	snprintf(pid_text, sizeof(pid_text), "%d", pid);
	write_attribute(group, "cgroup.procs", pid_text);
	return (struct worker){ pid, start[1], result[0] };
}

static void measure(struct measurement results[WORKERS])
{
	uint64_t deadline = clock_ns(CLOCK_MONOTONIC) + 1500 * MILLISECOND;

	for (int i = 0; i < WORKERS; i++) {
		CHECK_WITH(write(workers[i].start, &deadline, sizeof(deadline)),
			   _ret == sizeof(deadline));
		CHECK(close(workers[i].start));
	}
	for (int i = 0; i < WORKERS; i++) {
		int status;
		CHECK_WITH(read(workers[i].result, &results[i], sizeof(results[i])),
			   _ret == sizeof(results[i]));
		CHECK(close(workers[i].result));
		CHECK(waitpid(workers[i].pid, &status, 0));
		workers[i].pid = 0;
		CHECK_WITH(status, WIFEXITED(status) && WEXITSTATUS(status) == 0);
	}
}

static unsigned long long throttle_count(const char *group)
{
	char path[PATH_MAX], name[64];
	unsigned long long value = 0;
	FILE *file;

	path_for(path, group, "cpu.stat");
	file = CHECK_WITH(fopen(path, "r"), _ret != NULL);
	while (fscanf(file, "%63s %llu", name, &value) == 2) {
		if (strcmp(name, "nr_throttled") == 0)
			break;
		value = 0;
	}
	CHECK(fclose(file));
	return value;
}

FN_TEST(cgroup_cpu_scheduling)
{
	char path[PATH_MAX];
	struct measurement results[WORKERS];
	cpu_set_t original;
	int cpu;
	uint64_t foreground_time, background_time;

	owner = getpid();
	CHECK(atexit(cleanup));
	CHECK_WITH(mkdtemp(parent), _ret != NULL);
	path_for(path, parent, "cpu.weight");
	if (access(path, F_OK) < 0) {
		write_attribute(CGROUP_ROOT, "cgroup.subtree_control", "+cpu");
		enabled_cpu = 1;
	}
	write_attribute(parent, "cgroup.subtree_control", "+cpu");
	path_for(foreground, parent, "foreground");
	path_for(background, parent, "background");
	CHECK(mkdir(foreground, 0755));
	CHECK(mkdir(background, 0755));

	CHECK(sched_getaffinity(0, sizeof(original), &original));
	cpu = CHECK(sched_getcpu());
	write_attribute(foreground, "cpu.weight", "400");
	for (int i = 0; i < WORKERS; i++)
		workers[i] = start_worker(i == 0 ? foreground : background, cpu);
	measure(results);
	foreground_time = results[0].runtime;
	background_time = results[1].runtime + results[2].runtime + results[3].runtime;
	printf("CPU_WEIGHT foreground=%llu ms background=%llu ms\n",
	       (unsigned long long)(foreground_time / MILLISECOND),
	       (unsigned long long)(background_time / MILLISECOND));
	CHECK_WITH(background_time, _ret > 100 * MILLISECOND);
	CHECK_WITH(foreground_time, _ret > 2 * background_time);
	puts("CGROUP_CPU_WEIGHT_PASS");

	write_attribute(parent, "cpu.max", "30000 100000");
	for (int i = 0; i < WORKERS; i++)
		workers[i] = start_worker(i % 2 ? foreground : background, -1);
	measure(results);
	uint64_t total = 0;
	cpu_set_t used;
	CPU_ZERO(&used);
	for (int i = 0; i < WORKERS; i++) {
		total += results[i].runtime;
		CPU_SET(results[i].cpu, &used);
	}
	printf("CPU_BANDWIDTH runtime=%llu ms cpus=%d periods_throttled=%llu\n",
	       (unsigned long long)(total / MILLISECOND), CPU_COUNT(&used),
	       throttle_count(parent));
	CHECK_WITH(total, _ret > 200 * MILLISECOND && _ret < 650 * MILLISECOND);
	CHECK_WITH(throttle_count(parent), _ret > 0);
	if (CPU_COUNT(&original) > 1)
		CHECK_WITH(CPU_COUNT(&used), _ret > 1);
	puts("CGROUP_CPU_MAX_PASS");
}
END_TEST()
