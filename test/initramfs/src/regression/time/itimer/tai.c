// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <sys/timex.h>
#include <time.h>
#include <unistd.h>

static void set_offset(int seconds)
{
	struct timex value = { .modes = ADJ_TAI, .constant = seconds };
	assert(adjtimex(&value) >= 0);
	assert(value.tai == seconds);
}

static long long nanoseconds(struct timespec t)
{
	return (long long)t.tv_sec * 1000000000LL + t.tv_nsec;
}

static void check_clock(int offset)
{
	struct timespec before, raw, libc, after;
	assert(syscall(SYS_clock_gettime, CLOCK_REALTIME, &before) == 0);
	assert(syscall(SYS_clock_gettime, CLOCK_TAI, &raw) == 0);
	assert(clock_gettime(CLOCK_TAI, &libc) == 0);
	assert(syscall(SYS_clock_gettime, CLOCK_REALTIME, &after) == 0);
	before.tv_sec += offset;
	after.tv_sec += offset;
	assert(nanoseconds(raw) >= nanoseconds(before));
	assert(nanoseconds(raw) <= nanoseconds(after));
	assert(nanoseconds(libc) >= nanoseconds(before));
	assert(nanoseconds(libc) <= nanoseconds(after));
}

// Run in a disposable guest. This changes the system-wide TAI offset.
int main(void)
{
	struct timex original = {};
	assert(adjtimex(&original) >= 0);
	set_offset(37);
	check_clock(37);

	struct sigevent notify = { .sigev_notify = SIGEV_SIGNAL,
				   .sigev_signo = SIGUSR1 };
	sigset_t signals;
	sigemptyset(&signals);
	sigaddset(&signals, SIGUSR1);
	assert(sigprocmask(SIG_BLOCK, &signals, NULL) == 0);
	timer_t timer;
	assert(timer_create(CLOCK_TAI, &notify, &timer) == 0);
	struct itimerspec when = {}, previous = {}, remaining = {};
	assert(clock_gettime(CLOCK_TAI, &when.it_value) == 0);
	when.it_value.tv_sec += 20;
	assert(timer_settime(timer, TIMER_ABSTIME, &when, NULL) == 0);
	set_offset(36);
	assert(timer_gettime(timer, &remaining) == 0);
	assert(remaining.it_value.tv_sec >= 19 && remaining.it_value.tv_sec <= 21);
	struct itimerspec zero = {};
	assert(timer_settime(timer, 0, &zero, &previous) == 0);
	assert(previous.it_value.tv_sec >= 19);
	assert(timer_gettime(timer, &remaining) == 0);
	assert(nanoseconds(remaining.it_value) == 0);

	when.it_value = (struct timespec){ .tv_sec = 10 };
	assert(timer_settime(timer, 0, &when, NULL) == 0);
	set_offset(48);
	struct timespec limit = { .tv_sec = 1 };
	assert(sigtimedwait(&signals, NULL, &limit) == SIGUSR1);
	assert(timer_delete(timer) == 0);
	check_clock(48);
	set_offset(original.tai);
	puts("CLOCK_TAI_TIMERS_PASS");
	return 0;
}
