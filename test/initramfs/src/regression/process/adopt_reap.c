// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <sys/prctl.h>
#include <sys/wait.h>
#include <unistd.h>

static char stack[64 * 1024] __attribute__((aligned(16)));
static pid_t reaper;

static int grandchild(void *arg)
{
	int fd = *(int *)arg;
	pid_t pid = getpid();

	// Report our PID only after adoption, so waitpid cannot race reparenting.
	for (int i = 0; i < 2000; ++i) {
		if (getppid() == reaper) {
			assert(write(fd, &pid, sizeof(pid)) == sizeof(pid));
			return 42;
		}
		usleep(1000);
	}
	return 1;
}

int main(void)
{
	int p[2];
	reaper = getpid();
	assert(prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) == 0);
	assert(signal(SIGCHLD, SIG_IGN) != SIG_ERR);
	assert(pipe(p) == 0);
	pid_t parent = fork();
	assert(parent >= 0);
	if (parent == 0) {
		close(p[0]);
		// A clone without an exit signal becomes a SIGCHLD child on adoption.
		assert(clone(grandchild, stack + sizeof(stack), 0, &p[1]) > 0);
		_exit(0);
	}

	close(p[1]);
	pid_t pid;
	assert(read(p[0], &pid, sizeof(pid)) == sizeof(pid));
	close(p[0]);
	// Include clone children so a stale exit signal cannot hide a zombie.
	assert(waitpid(pid, NULL, __WALL) == -1 && errno == ECHILD);
	assert(kill(pid, 0) == -1 && errno == ESRCH);
	puts("ADOPT_REAP_PASS");
}
