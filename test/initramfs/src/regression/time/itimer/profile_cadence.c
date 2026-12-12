// SPDX-License-Identifier: MPL-2.0

#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/time.h>
#include <time.h>

static volatile sig_atomic_t samples;

static void sample(int signo)
{
	(void)signo;
	samples++;
}

static uint64_t cpu_time_ns(void)
{
	struct timespec now;
	if (clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &now) < 0) {
		perror("clock_gettime");
		exit(EXIT_FAILURE);
	}
	return (uint64_t)now.tv_sec * 1000000000 + now.tv_nsec;
}

int main(void)
{
	struct sigaction action = { .sa_handler = sample };
	sigemptyset(&action.sa_mask);
	struct itimerval timer = { .it_interval.tv_usec = 8000,
				   .it_value.tv_usec = 8000 };
	if (sigaction(SIGPROF, &action, NULL) < 0 ||
	    setitimer(ITIMER_PROF, &timer, NULL) < 0) {
		perror("arm profiling timer");
		return EXIT_FAILURE;
	}

	volatile unsigned long state = 1;
	uint64_t start = cpu_time_ns();
	while (cpu_time_ns() - start < 400000000) {
		for (int i = 0; i < 8192; ++i)
			state = state * 1664525UL + 1013904223UL;
	}
	if (setitimer(ITIMER_PROF, &(struct itimerval){ 0 }, NULL) < 0) {
		perror("disarm profiling timer");
		return EXIT_FAILURE;
	}

	/* Allow substantial signal coalescing across the 50 requested periods. */
	printf("SIGPROF deliveries in 400 ms of CPU time: %d\n", (int)samples);
	return samples >= 10 ? EXIT_SUCCESS : EXIT_FAILURE;
}
