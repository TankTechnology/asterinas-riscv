// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <pthread.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static int selected_cpu;

static int check_affinity(const char *stage, int expected_cpu)
{
	cpu_set_t mask;

	CPU_ZERO(&mask);
	if (sched_getaffinity(0, sizeof(mask), &mask) != 0) {
		perror("sched_getaffinity");
		return 1;
	}
	int valid = CPU_COUNT(&mask) == 1 && CPU_ISSET(expected_cpu, &mask);
	int actual_cpu = sched_getcpu();
	valid = valid && actual_cpu == expected_cpu;
	printf("AFFINITY_INHERIT stage=%s expected_cpu=%d allowed_cpus=%d actual_cpu=%d passed=%d\n",
	       stage, expected_cpu, CPU_COUNT(&mask), actual_cpu, valid);
	return !valid;
}

static int wait_child(pid_t child)
{
	int status;

	if (child < 0 || waitpid(child, &status, 0) != child)
		return 1;
	return !WIFEXITED(status) || WEXITSTATUS(status) != 0;
}

static void *check_thread(void *unused)
{
	(void)unused;
	return (void *)(uintptr_t)check_affinity("pthread", selected_cpu);
}

int main(int argc, char **argv)
{
	alarm(10);
	setvbuf(stdout, NULL, _IONBF, 0);
	if (argc == 3 && strcmp(argv[1], "--exec-child") == 0)
		return check_affinity("exec", atoi(argv[2]));

	cpu_set_t original, pinned;
	CPU_ZERO(&original);
	if (sched_getaffinity(0, sizeof(original), &original) != 0) {
		perror("sched_getaffinity");
		return 1;
	}
	for (selected_cpu = 0; selected_cpu < CPU_SETSIZE; selected_cpu++) {
		if (CPU_ISSET(selected_cpu, &original))
			break;
	}
	if (selected_cpu == CPU_SETSIZE)
		return 1;
	CPU_ZERO(&pinned);
	CPU_SET(selected_cpu, &pinned);
	if (sched_setaffinity(0, sizeof(pinned), &pinned) != 0) {
		perror("sched_setaffinity");
		return 1;
	}

	int failed = check_affinity("parent", selected_cpu);
	pid_t child = fork();
	if (child == 0)
		_exit(check_affinity("fork", selected_cpu));
	failed += wait_child(child);

	char cpu[16];
	snprintf(cpu, sizeof(cpu), "%d", selected_cpu);
	child = fork();
	if (child == 0) {
		execl("/proc/self/exe", argv[0], "--exec-child", cpu, NULL);
		perror("exec");
		_exit(127);
	}
	failed += wait_child(child);

	pthread_t thread;
	void *result;
	if (pthread_create(&thread, NULL, check_thread, NULL) != 0) {
		failed++;
	} else if (pthread_join(thread, &result) != 0) {
		failed++;
	} else {
		failed += (uintptr_t)result;
	}
	if (sched_setaffinity(0, sizeof(original), &original) != 0)
		failed++;
	printf("AFFINITY_INHERIT_DONE failed=%d\n", failed);
	return failed != 0;
}
