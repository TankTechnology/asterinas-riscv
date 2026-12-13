// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <pthread.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static struct rusage usage(int who)
{
	struct rusage value;
	assert(getrusage(who, &value) == 0);
	return value;
}

static void sleep_eight_times(void)
{
	for (int i = 0; i < 8; ++i) {
		struct timespec delay = { .tv_nsec = 5000000 };
		while (nanosleep(&delay, &delay) < 0)
			assert(errno == EINTR);
	}
}

static void *worker(void *unused)
{
	(void)unused;
	long before = usage(RUSAGE_THREAD).ru_nvcsw;
	sleep_eight_times();
	long delta = usage(RUSAGE_THREAD).ru_nvcsw - before;
	printf("thread voluntary delta %ld\n", delta);
	assert(delta >= 8);
	return NULL;
}

int main(void)
{
	setbuf(stdout, NULL);
	pthread_t thread;
	long before = usage(RUSAGE_SELF).ru_nvcsw;
	assert(pthread_create(&thread, NULL, worker, NULL) == 0);
	assert(pthread_join(thread, NULL) == 0);
	assert(usage(RUSAGE_SELF).ru_nvcsw - before >= 8);
	struct rusage reaped = usage(RUSAGE_CHILDREN);
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		pid_t grandchild = fork();
		assert(grandchild >= 0);
		if (!grandchild) {
			sleep_eight_times();
			_exit(0);
		}
		int status;
		assert(waitpid(grandchild, &status, 0) == grandchild && status == 0);
		assert(usage(RUSAGE_CHILDREN).ru_nvcsw >= 8);
		_exit(0);
	}
	int status;
	struct rusage waited;
	assert(wait4(child, &status, 0, &waited) == child && status == 0);
	long delta = usage(RUSAGE_CHILDREN).ru_nvcsw - reaped.ru_nvcsw;
	printf("wait4 voluntary %ld reaped delta %ld\n", waited.ru_nvcsw, delta);
	assert(waited.ru_nvcsw >= 8 && waited.ru_nvcsw == delta);
	assert(syscall(SYS_getrusage, RUSAGE_SELF, NULL) == -1 && errno == EFAULT);
	puts("RUSAGE_SWITCH_PASS");
}
