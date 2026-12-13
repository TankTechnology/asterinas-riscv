// SPDX-License-Identifier: MPL-2.0

#include <assert.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <sys/stat.h>
#include <unistd.h>

static pthread_barrier_t barrier;

static void rendezvous(void)
{
	int rc = pthread_barrier_wait(&barrier);
	assert(rc == 0 || rc == PTHREAD_BARRIER_SERIAL_THREAD);
}

static void *worker(void *arg)
{
	rendezvous();
	rendezvous();
	return arg;
}

static nlink_t count(int fd)
{
	struct stat st;
	assert(fstat(fd, &st) == 0);
	return st.st_nlink;
}

int main(void)
{
	int fd = open("/proc/self/task", O_DIRECTORY | O_RDONLY);
	assert(fd >= 0 && count(fd) == 3);
	assert(!pthread_barrier_init(&barrier, NULL, 2));
	pthread_t task;
	assert(!pthread_create(&task, NULL, worker, NULL));
	rendezvous();
	assert(count(fd) == 4);
	rendezvous();
	assert(!pthread_join(task, NULL));
	/* A joining thread can return before its /proc entry is retired. */
	for (int i = 0; i < 100 && count(fd) > 3; i++)
		usleep(1000);
	assert(count(fd) == 3);
	assert(!pthread_barrier_destroy(&barrier));
	assert(!close(fd));
	puts("task_nlink PASS 3/4/3");
	return 0;
}
