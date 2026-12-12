// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <linux/futex.h>
#include <signal.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t caught;

static void handler(int signo)
{
	caught = signo;
}

static void interrupted_wait(int futex, int stop)
{
	struct timespec timeout = { .tv_nsec = 300000000 };
	int ready[2];
	assert(pipe(ready) == 0);
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		int word = 0;
		struct sigaction action = { .sa_handler = handler,
					    .sa_flags = SA_RESTART };
		assert(sigaction(SIGUSR1, &action, NULL) == 0);
		assert(write(ready[1], "x", 1) == 1);
		long ret = futex ? syscall(SYS_futex, &word, FUTEX_WAIT_PRIVATE,
					    0, &timeout, NULL, 0) :
				   syscall(SYS_nanosleep, &timeout, NULL);
		if (stop) {
			assert(futex ? ret == -1 && errno == ETIMEDOUT :
				       ret == 0);
		} else {
			assert(ret == -1 && errno == EINTR && caught == SIGUSR1);
		}
		assert(syscall(SYS_restart_syscall) == -1 && errno == EINTR);
		_exit(0);
	}
	char c;
	int status;
	close(ready[1]);
	assert(read(ready[0], &c, 1) == 1);
	close(ready[0]);
	usleep(50000);
	assert(kill(child, stop ? SIGSTOP : SIGUSR1) == 0);
	if (stop) {
		assert(waitpid(child, &status, WUNTRACED) == child);
		assert(WIFSTOPPED(status));
		usleep(350000);
		assert(kill(child, SIGCONT) == 0);
	}
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

int main(void)
{
	assert(syscall(SYS_restart_syscall) == -1 && errno == EINTR);
	for (int futex = 0; futex < 2; futex++) {
		interrupted_wait(futex, 0);
		interrupted_wait(futex, 1);
	}
	puts("RESTART_DEADLINE_PASS");
	return 0;
}
