// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <linux/futex.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static uint32_t *source;
static uint32_t destination[2];

struct wait_case {
	int op;
	int timeout_ms;
	int result;
};

static long move_waiter(int op, uint32_t *from, uint32_t *to, int count)
{
	return syscall(SYS_futex, from, op | FUTEX_PRIVATE_FLAG, 0, count, to, 0);
}

static void *wait_on_source(void *arg)
{
	struct wait_case *test = arg;
	struct timespec deadline;
	assert(clock_gettime(CLOCK_MONOTONIC, &deadline) == 0);
	deadline.tv_nsec += (long)(test->timeout_ms % 1000) * 1000000;
	deadline.tv_sec += test->timeout_ms / 1000 + deadline.tv_nsec / 1000000000;
	deadline.tv_nsec %= 1000000000;
	long ret = syscall(SYS_futex, source, FUTEX_WAIT_BITSET_PRIVATE, 0,
			   &deadline, NULL, 1);
	test->result = ret == -1 ? errno : 0;
	return NULL;
}

// The worker's first actual move is also our handshake that it has entered the wait.
static void exercise(struct wait_case test)
{
	pthread_t worker;
	assert(pthread_create(&worker, NULL, wait_on_source, &test) == 0);
	long moved = 0;
	for (int i = 0; i < 500 && moved == 0; ++i) {
		moved = move_waiter(test.op, source, source, 1);
		if (!moved)
			usleep(1000);
	}
	assert(moved == 1);
	assert(move_waiter(test.op, source, destination, 0) == 0);
	assert(move_waiter(test.op, source, destination, 1) == 1);
	assert(move_waiter(test.op, destination, destination + 1, 1) == 1);
	assert(syscall(SYS_futex, destination + 1, FUTEX_WAKE_BITSET_PRIVATE,
		       1, 0, NULL, 2) == 0);
	if (test.timeout_ms > 1000)
		assert(syscall(SYS_futex, destination + 1, FUTEX_WAKE_BITSET_PRIVATE,
			       1, 0, NULL, 1) == 1);
	assert(pthread_join(worker, NULL) == 0);
	assert(test.result == (test.timeout_ms > 1000 ? 0 : ETIMEDOUT));
	assert(syscall(SYS_futex, destination + 1, FUTEX_WAKE_PRIVATE, 1, 0, NULL, 0) == 0);
}

int main(void)
{
	long page_size = sysconf(_SC_PAGESIZE);
	assert(page_size > 0);
	source = mmap(NULL, page_size, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	assert(source != MAP_FAILED);
	assert(syscall(SYS_futex, source, FUTEX_CMP_REQUEUE_PRIVATE, 0, 1,
		       destination, 1) == -1 && errno == EAGAIN);
	for (int compare = 0; compare <= 1; ++compare) {
		int op = compare ? FUTEX_CMP_REQUEUE : FUTEX_REQUEUE;
		assert(move_waiter(op | FUTEX_CLOCK_REALTIME, source, destination, 1) == -1 &&
		       errno == ENOSYS);
		exercise((struct wait_case){ .op = op, .timeout_ms = 3000 });
		exercise((struct wait_case){ .op = op, .timeout_ms = 650 });
	}
	assert(munmap(source, page_size) == 0);
	puts("FUTEX_REQUEUE_PASS");
	return 0;
}
