// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#define HANDOFF "/proc/asterinas_sched_handoff"

struct counters {
	unsigned long long waits;
	unsigned long long total;
	unsigned long long longest;
};

static int snapshot(struct counters *last)
{
	FILE *file = fopen(HANDOFF, "r");
	assert(file);
	char line[128];
	unsigned long long hz;
	assert(fgets(line, sizeof(line), file));
	assert(sscanf(line, "tsc_hz %llu", &hz) == 1 && hz);
	assert(fgets(line, sizeof(line), file));
	assert(!strcmp(line, "cpu waiting waits total_ticks max_ticks\n"));

	int count = 0;
	while (fgets(line, sizeof(line), file)) {
		struct counters now;
		int cpu, waiting;
		assert(sscanf(line, "%d %d %llu %llu %llu", &cpu, &waiting,
			      &now.waits, &now.total, &now.longest) == 5);
		assert(cpu == count && count < CPU_SETSIZE);
		assert(waiting == 0 || waiting == 1);
		// Counter fields are sampled independently on a running CPU.
		assert(now.waits >= last[cpu].waits);
		assert(now.total >= last[cpu].total);
		assert(now.longest >= last[cpu].longest);
		last[cpu] = now;
		count++;
	}
	assert(feof(file) && count > 0);
	assert(fclose(file) == 0);
	return count;
}

int main(void)
{
	struct stat st;
	assert(stat(HANDOFF, &st) == 0 && (st.st_mode & 0777) == 0400);
	pid_t child = fork();
	assert(child >= 0);
	if (child == 0) {
		assert(setuid(65534) == 0);
		assert(open(HANDOFF, O_RDONLY) == -1 && errno == EACCES);
		_exit(0);
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);

	static struct counters last[CPU_SETSIZE];
	int count = snapshot(last);
	cpu_set_t original;
	assert(sched_getaffinity(0, sizeof(original), &original) == 0);
	int pins = 0;
	for (int round = 0; round < 64; round++) {
		for (int cpu = 0; cpu < count; cpu++) {
			if (!CPU_ISSET(cpu, &original))
				continue;
			cpu_set_t set;
			CPU_ZERO(&set);
			CPU_SET(cpu, &set);
			assert(sched_setaffinity(0, sizeof(set), &set) == 0);
			assert(sched_getcpu() == cpu);
			pins++;
		}
	}
	assert(sched_setaffinity(0, sizeof(original), &original) == 0);
	assert(pins > 0 && pins == 64 * CPU_COUNT(&original));
	assert(snapshot(last) == count);
	printf("HANDOFF_PASS cpus=%d pins=%d\n", count, pins);
	return 0;
}
