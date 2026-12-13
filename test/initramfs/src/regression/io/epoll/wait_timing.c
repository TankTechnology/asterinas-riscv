// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/epoll.h>
#include <sys/select.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#define SAMPLES 60
#define REQUEST_NS 3000000ULL
#define OVERSLEEP_NS 450000ULL

static uint64_t now(void)
{
	struct timespec value;
	assert(!clock_gettime(CLOCK_MONOTONIC, &value));
	return (uint64_t)value.tv_sec * 1000000000 + value.tv_nsec;
}

static int compare(const void *a, const void *b)
{
	uint64_t left = *(const uint64_t *)a, right = *(const uint64_t *)b;
	return (left > right) - (left < right);
}

static int wait_once(int variant, int epoll)
{
	struct timespec delay = { .tv_nsec = REQUEST_NS };
	struct timeval microseconds = { .tv_usec = REQUEST_NS / 1000 };
	struct epoll_event event;
	switch (variant) {
	case 0: return poll(NULL, 0, REQUEST_NS / 1000000);
	case 1: return ppoll(NULL, 0, &delay, NULL);
	case 2: return select(0, NULL, NULL, NULL, &microseconds);
	case 3: return pselect(0, NULL, NULL, NULL, &delay, NULL);
	case 4: return epoll_wait(epoll, &event, 1, REQUEST_NS / 1000000);
	case 5: return syscall(SYS_epoll_pwait2, epoll, &event, 1, &delay, NULL, 8);
	default: abort();
	}
}

int main(void)
{
	static const char *names[] = {"poll", "ppoll", "select", "pselect", "epoll_wait", "epoll_pwait2"};
	int epoll = epoll_create1(EPOLL_CLOEXEC);
	assert(epoll >= 0);
	int passed = 0;
	alarm(8);
	for (int variant = 0; variant < 6; variant++) {
		uint64_t durations[SAMPLES], sum = 0;
		int early = 0, errors = 0;
		for (int sample = 0; sample < SAMPLES; sample++) {
			uint64_t begin = now();
			int result = wait_once(variant, epoll);
			durations[sample] = now() - begin;
			errors += result != 0;
			early += durations[sample] < REQUEST_NS;
		}
		qsort(durations, SAMPLES, sizeof(durations[0]), compare);
		for (int i = SAMPLES / 10; i < SAMPLES - SAMPLES / 10; i++) sum += durations[i];
		uint64_t mean = sum / (SAMPLES - SAMPLES / 5);
		int valid = !early && !errors && mean <= REQUEST_NS + OVERSLEEP_NS;
		passed += valid;
		printf("WAIT_TIMING_CASE name=%s request_ns=%llu samples=%d early=%d errors=%d min_ns=%lu max_ns=%lu trimmed_mean_ns=%lu passed=%d\n",
		       names[variant], REQUEST_NS, SAMPLES, early, errors,
		       (unsigned long)durations[0], (unsigned long)durations[SAMPLES - 1],
		       (unsigned long)mean, valid);
	}
	assert(!close(epoll));
	printf("WAIT_TIMING_%s cases=%d/6\n", passed == 6 ? "PASS" : "FAIL", passed);
	return passed != 6;
}
