// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <pthread.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

#define MAX_HARTS 4
#define NUM_PAGES 96

static int cpus[MAX_HARTS];
static size_t num_harts;
static size_t page_size;
static volatile uint8_t *mapping;
static pthread_barrier_t barrier;

static void wait_for_harts(void)
{
	int result = pthread_barrier_wait(&barrier);

	assert(result == 0 || result == PTHREAD_BARRIER_SERIAL_THREAD);
}

static void *touch_pages(void *arg)
{
	size_t hart = *(size_t *)arg;
	cpu_set_t mask;

	CPU_ZERO(&mask);
	CPU_SET(cpus[hart], &mask);
	assert(sched_setaffinity(0, sizeof(mask), &mask) == 0);
	assert(sched_getcpu() == cpus[hart]);

	for (size_t i = 0; i < NUM_PAGES; i++) {
		volatile uint8_t *page = mapping + i * page_size;

		wait_for_harts();
		assert(page[hart * 64] == 0);
		wait_for_harts();
		page[hart * 64] = hart + 1;
		wait_for_harts();
		for (size_t other = 0; other < num_harts; other++)
			assert(page[other * 64] == other + 1);
	}
	return NULL;
}

int main(void)
{
	cpu_set_t mask;
	pthread_t workers[MAX_HARTS];
	size_t lanes[MAX_HARTS];
	long size = sysconf(_SC_PAGESIZE);

	assert(size >= 4096);
	page_size = size;
	assert(sched_getaffinity(0, sizeof(mask), &mask) == 0);
	for (int cpu = 0; cpu < CPU_SETSIZE && num_harts < MAX_HARTS; cpu++)
		if (CPU_ISSET(cpu, &mask))
			cpus[num_harts++] = cpu;
	if (num_harts < 2) {
		puts("SKIP: cross-hart page access requires at least two harts");
		return 0;
	}

	alarm(30);
	mapping = mmap(NULL, NUM_PAGES * page_size, PROT_READ | PROT_WRITE,
		       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	assert(mapping != MAP_FAILED);
	assert(pthread_barrier_init(&barrier, NULL, num_harts) == 0);
	for (size_t i = 0; i < num_harts; i++) {
		lanes[i] = i;
		assert(pthread_create(&workers[i], NULL, touch_pages, &lanes[i]) == 0);
	}
	for (size_t i = 0; i < num_harts; i++)
		assert(pthread_join(workers[i], NULL) == 0);
	assert(pthread_barrier_destroy(&barrier) == 0);

	pid_t child = fork();
	assert(child >= 0);
	if (child == 0) {
		for (size_t i = 0; i < NUM_PAGES; i++)
			mapping[i * page_size] = 0x7f;
		for (size_t i = 0; i < NUM_PAGES; i++)
			assert(mapping[i * page_size] == 0x7f);
		_exit(0);
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
	for (size_t i = 0; i < NUM_PAGES; i++)
		assert(mapping[i * page_size] == 1);
	assert(munmap((void *)mapping, NUM_PAGES * page_size) == 0);
	printf("RISCV_PAGE_ACCESS_PASS %zu harts, %d pages\n", num_harts,
	       NUM_PAGES);
}
