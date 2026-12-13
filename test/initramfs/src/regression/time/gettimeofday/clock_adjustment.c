// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/timerfd.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

// Run only in a disposable guest: this test deliberately changes the wall clock.
static volatile sig_atomic_t alarm_received;

static double seconds(clockid_t clock)
{
	struct timespec value;
	assert(syscall(SYS_clock_gettime, clock, &value) == 0);
	return value.tv_sec + value.tv_nsec / 1e9;
}

static void set_seconds(double seconds)
{
	struct timespec value = { (time_t)seconds,
				  (long)((seconds - (time_t)seconds) * 1e9) };
	assert(syscall(SYS_clock_settime, CLOCK_REALTIME, &value) == 0);
}

static void check_readers(void)
{
	double before = seconds(CLOCK_REALTIME);
	struct timespec accelerated;
	struct timeval raw, accelerated_tv;
	assert(clock_gettime(CLOCK_REALTIME, &accelerated) == 0);
	assert(syscall(SYS_gettimeofday, &raw, NULL) == 0);
	assert(gettimeofday(&accelerated_tv, NULL) == 0);
	double coarse = seconds(CLOCK_REALTIME_COARSE);
	double after = seconds(CLOCK_REALTIME);
	double values[] = { accelerated.tv_sec + accelerated.tv_nsec / 1e9,
			    raw.tv_sec + raw.tv_usec / 1e6,
			    accelerated_tv.tv_sec +
				    accelerated_tv.tv_usec / 1e6 };
	for (unsigned int i = 0; i < sizeof(values) / sizeof(values[0]); i++)
		assert(values[i] >= before - .001 && values[i] <= after + .001);
	assert(coarse >= before - .2 && coarse <= after + .001);
#ifdef SYS_time
	long epoch = syscall(SYS_time, NULL);
	assert(epoch >= (long)before && epoch <= (long)after);
#endif
}

static void reap(pid_t child)
{
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static void step_clock(double offset)
{
	set_seconds(seconds(CLOCK_REALTIME) + offset);
}

static pid_t delayed_step(double offset)
{
	pid_t child = fork();
	assert(child >= 0);
	if (child == 0) {
		usleep(100000);
		step_clock(offset);
		_exit(0);
	}
	return child;
}

static void check_timerfds(double offset)
{
	int relative = timerfd_create(CLOCK_REALTIME, TFD_NONBLOCK);
	int absolute = timerfd_create(CLOCK_REALTIME, TFD_NONBLOCK);
	assert(relative >= 0 && absolute >= 0);
	double wall = seconds(CLOCK_REALTIME), start = seconds(CLOCK_MONOTONIC);
	struct itimerspec rel = { .it_value = { 1, 0 } };
	struct itimerspec abs = { .it_value = { (time_t)wall + 2, 0 } };
	assert(timerfd_settime(relative, 0, &rel, NULL) == 0);
	assert(timerfd_settime(absolute, TFD_TIMER_ABSTIME, &abs, NULL) == 0);
	pid_t setter = delayed_step(offset);
	int relative_done = 0, absolute_done = 0;
	double relative_elapsed = 0, absolute_elapsed = 0;
	while (seconds(CLOCK_MONOTONIC) - start < 3) {
		uint64_t count;
		if (!relative_done &&
		    read(relative, &count, sizeof(count)) == sizeof(count)) {
			relative_done = 1;
			relative_elapsed = seconds(CLOCK_MONOTONIC) - start;
		}
		if (!absolute_done &&
		    read(absolute, &count, sizeof(count)) == sizeof(count)) {
			absolute_done = 1;
			absolute_elapsed = seconds(CLOCK_MONOTONIC) - start;
		}
		if (relative_done && (offset < 0 || absolute_done))
			break;
		usleep(5000);
	}
	reap(setter);
	assert(relative_done && relative_elapsed >= .8 &&
	       relative_elapsed < 2.5);
	if (offset > 0)
		assert(absolute_done && absolute_elapsed < .8);
	else
		assert(!absolute_done);
	assert(close(relative) == 0 && close(absolute) == 0);
	printf("CLOCK_ADJUST_TIMERFD offset=%.0f relative=%.6f absolute=%.6f\n",
	       offset, relative_elapsed, absolute_elapsed);
}

static void on_alarm(int signal)
{
	(void)signal;
	alarm_received = 1;
}

static void check_alarm(void)
{
	struct sigaction action = { .sa_handler = on_alarm };
	assert(sigaction(SIGALRM, &action, NULL) == 0);
	double start = seconds(CLOCK_MONOTONIC);
	alarm(1);
	pid_t setter = delayed_step(3600);
	while (!alarm_received && seconds(CLOCK_MONOTONIC) - start < 3)
		usleep(5000);
	double elapsed = seconds(CLOCK_MONOTONIC) - start;
	alarm(0);
	reap(setter);
	assert(alarm_received && elapsed >= .8 && elapsed < 2.5);
	printf("CLOCK_ADJUST_ALARM elapsed=%.6f\n", elapsed);
}

static void check_sleep(int flags, double offset)
{
	double start = seconds(CLOCK_MONOTONIC), wall = seconds(CLOCK_REALTIME);
	struct timespec timeout = { 1, 0 };
	if (flags == TIMER_ABSTIME) {
		timeout.tv_sec = (time_t)wall + 2;
		timeout.tv_nsec = 0;
	}
	pid_t setter = delayed_step(offset);
	assert(clock_nanosleep(CLOCK_REALTIME, flags, &timeout, NULL) == 0);
	double elapsed = seconds(CLOCK_MONOTONIC) - start;
	reap(setter);
	if (flags == TIMER_ABSTIME)
		assert(elapsed < .8);
	else
		assert(elapsed >= .8 && elapsed < 2.5);
	printf("CLOCK_ADJUST_SLEEP flags=%d offset=%.0f elapsed=%.6f\n", flags,
	       offset, elapsed);
}

static void check_interrupted_sleep(double offset)
{
	struct sigaction action = { .sa_handler = on_alarm };
	assert(sigaction(SIGUSR1, &action, NULL) == 0);
	pid_t parent = getpid(), setter = fork();
	assert(setter >= 0);
	if (setter == 0) {
		usleep(100000);
		step_clock(offset);
		assert(kill(parent, SIGUSR1) == 0);
		_exit(0);
	}
	struct timespec timeout = { 1, 0 }, remaining = { 0, 0 };
	assert(clock_nanosleep(CLOCK_REALTIME, 0, &timeout, &remaining) ==
	       EINTR);
	double left = remaining.tv_sec + remaining.tv_nsec / 1e9;
	assert(left > .5 && left < 1);
	reap(setter);
	printf("CLOCK_ADJUST_EINTR offset=%.0f remaining=%.6f\n", offset, left);
}

int main(void)
{
	setvbuf(stdout, NULL, _IOLBF, 4096);
	struct timespec saved;
	assert(syscall(SYS_clock_gettime, CLOCK_REALTIME, &saved) == 0);
	double monotonic_start = seconds(CLOCK_MONOTONIC);
	set_seconds(1795900000.25);
	check_readers();
	puts("CLOCK_ADJUST_READERS_PASS");
	for (int direction = -1; direction <= 1; direction += 2) {
		double before = seconds(CLOCK_MONOTONIC);
		double coarse = seconds(CLOCK_MONOTONIC_COARSE);
		step_clock(direction * 3600);
		check_readers();
		double after = seconds(CLOCK_MONOTONIC);
		assert(after >= before && after - before < 1);
		assert(seconds(CLOCK_MONOTONIC_COARSE) >= coarse);
		assert(seconds(CLOCK_MONOTONIC_COARSE) < after + .1);
	}
	puts("CLOCK_ADJUST_MONOTONIC_PASS");
	check_timerfds(3600);
	check_timerfds(-3600);
	check_alarm();
	check_sleep(0, 3600);
	check_sleep(0, -3600);
	check_sleep(TIMER_ABSTIME, 3600);
	check_interrupted_sleep(3600);
	check_interrupted_sleep(-3600);
	check_readers();
	struct timespec invalid = { 0, 0 };
	errno = 0;
	assert(syscall(SYS_clock_settime, CLOCK_REALTIME, &invalid) == -1);
	assert(errno == EINVAL);
	invalid.tv_sec = 20000000000LL;
	errno = 0;
	assert(syscall(SYS_clock_settime, CLOCK_REALTIME, &invalid) == -1);
	assert(errno == EINVAL);
	check_readers();
	puts("CLOCK_ADJUST_INVALID_PASS");
	// Leave a one-second margin for Linux's wall >= monotonic constraint.
	set_seconds(saved.tv_sec + saved.tv_nsec / 1e9 +
		    seconds(CLOCK_MONOTONIC) - monotonic_start + 1);
	puts("CLOCK_ADJUST_DONE passed=1");
	return 0;
}
