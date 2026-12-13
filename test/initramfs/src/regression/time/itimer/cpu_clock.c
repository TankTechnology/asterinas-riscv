// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/signalfd.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static clockid_t cpu_clock(pid_t id, unsigned int type)
{
	return (clockid_t)((~(unsigned int)id << 3) | type);
}

static int64_t read_ns(clockid_t clock)
{
	struct timespec ts;
	assert(syscall(SYS_clock_gettime, clock, &ts) == 0);
	return ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

static void test_clock_ids(void)
{
	struct sigevent event = { .sigev_notify = SIGEV_NONE };
	int timer;
	for (unsigned int type = 0; type < 7; ++type) {
		if (type == 3) // Device clock
			continue;
		struct timespec res;
		clockid_t clock = cpu_clock(0, type);
		assert(syscall(SYS_clock_getres, clock, &res) == 0);
		assert(res.tv_sec == 0);
		assert((type & 3) == 2 ? res.tv_nsec == 1 : res.tv_nsec > 1);
		assert(read_ns(cpu_clock(getpid(), type)) >= 0);
		assert(syscall(SYS_timer_create, clock, &event, &timer) == 0);
		assert(syscall(SYS_timer_delete, timer) == 0);
	}

	// A child has a visible process clock but belongs to another thread group.
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		sleep(3);
		_exit(0);
	}
	assert(read_ns(cpu_clock(child, 2)) >= 0);
	clockid_t foreign = cpu_clock(child, 6);
	assert(syscall(SYS_clock_getres, foreign, NULL) == -1 && errno == EINVAL);
	assert(syscall(SYS_timer_create, foreign, &event, &timer) == -1 &&
	       errno == EINVAL);
	assert(kill(child, SIGKILL) == 0);
	assert(waitpid(child, NULL, 0) == child);
	assert(syscall(SYS_clock_getres, cpu_clock(child, 2), NULL) == -1 &&
	       errno == EINVAL);
}

static void test_scheduled_time(void)
{
	int64_t start = read_ns(CLOCK_THREAD_CPUTIME_ID);
	int64_t wall = read_ns(CLOCK_MONOTONIC);
	assert(usleep(100000) == 0);
	int64_t elapsed = read_ns(CLOCK_MONOTONIC) - wall;
	int64_t delta = read_ns(cpu_clock(0, 6)) - start;
	assert(elapsed >= 90000000 && delta >= 0 && delta < elapsed / 2);
	for (int i = 0; i < 64; ++i) {
		if (read_ns(cpu_clock(0, 6)) % 1000000)
			return;
	}
	assert(0 && "expected sub-millisecond CPU accounting");
}

static void test_overrun(void)
{
	sigset_t mask;
	sigemptyset(&mask);
	sigaddset(&mask, SIGUSR1);
	assert(sigprocmask(SIG_BLOCK, &mask, NULL) == 0);
	int fd = signalfd(-1, &mask, SFD_NONBLOCK);
	assert(fd >= 0);
	const uintptr_t cookie = 0x123456789abcULL;
	struct sigevent event = {
		.sigev_notify = SIGEV_SIGNAL,
		.sigev_signo = SIGUSR1,
		.sigev_value.sival_ptr = (void *)cookie,
	};
	struct itimerspec spec = {
		.it_value.tv_nsec = 1000000,
		.it_interval.tv_nsec = 1000000,
	};
	int timer;
	assert(syscall(SYS_timer_create, CLOCK_MONOTONIC, &event, &timer) == 0);
	assert(syscall(SYS_timer_settime, timer, 0, &spec, NULL) == 0);
	for (int i = 0; i < 2; ++i) {
		// Consume the notification before disarming the periodic timer.
		assert(usleep(50000) == 0);
		struct pollfd pollfd = { .fd = fd, .events = POLLIN };
		assert(poll(&pollfd, 1, 1000) == 1);
		struct signalfd_siginfo si;
		assert(read(fd, &si, sizeof(si)) == sizeof(si));
		assert(si.ssi_signo == SIGUSR1 && si.ssi_code == SI_TIMER);
		assert(si.ssi_tid == (uint32_t)timer && si.ssi_ptr == cookie);
		assert(si.ssi_overrun > 0);
		assert(syscall(SYS_timer_getoverrun, timer) == si.ssi_overrun);
	}
	assert(syscall(SYS_timer_delete, timer) == 0);
	assert(syscall(SYS_timer_getoverrun, timer) == -1 && errno == EINVAL);
	assert(close(fd) == 0);
}

int main(void)
{
	alarm(10);
	test_clock_ids();
	test_scheduled_time();
	test_overrun();
	puts("CPU_CLOCK_PASS ids sleep precision signalfd overrun");
	return 0;
}
