// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t notified;

static void handler(int sig)
{
	notified = (sig == SIGCHLD);
}

static void run(void (*fn)(int), int flags, int auto_reap)
{
	struct sigaction action = { .sa_handler = fn, .sa_flags = flags };
	assert(sigemptyset(&action.sa_mask) == 0);
	assert(sigaction(SIGCHLD, &action, NULL) == 0);
	struct rusage before, after;
	assert(getrusage(RUSAGE_CHILDREN, &before) == 0);
	notified = 0;
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		struct timespec pause = { .tv_nsec = 10000000 };
		nanosleep(&pause, NULL);
		_exit(7);
	}
	int status;
	pid_t waited;
	do {
		waited = waitpid(child, &status, 0);
	} while (waited == -1 && errno == EINTR);
	if (!auto_reap) {
		assert(waited == child && WIFEXITED(status) && WEXITSTATUS(status) == 7);
	} else {
		assert(waited == -1 && errno == ECHILD);
		assert(kill(child, 0) == -1 && errno == ESRCH);
		assert(getrusage(RUSAGE_CHILDREN, &after) == 0);
		assert(before.ru_nvcsw == after.ru_nvcsw && before.ru_maxrss == after.ru_maxrss);
	}
	if (fn == handler)
		assert(notified);
}

int main(void)
{
	run(SIG_DFL, 0, 0);
	run(SIG_IGN, 0, 1);
	run(SIG_DFL, SA_NOCLDWAIT, 1);
	run(handler, SA_NOCLDWAIT, 1);
	run(handler, 0, 0);
	puts("SIGCHLD_REAP_PASS");
}
