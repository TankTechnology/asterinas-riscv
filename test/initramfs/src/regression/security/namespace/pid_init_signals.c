// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <unistd.h>

enum kind { PIPE_DEFAULT, PIPE_HANDLED, IO_DEFAULT, IO_HANDLED, CPU_TRAP };
static volatile sig_atomic_t handled;
static void handler(int sig)
{
	handled = sig;
}

static int child(void *arg)
{
	enum kind kind = (enum kind)(uintptr_t)arg;
	struct rlimit core = { 0, 0 };
	if (setrlimit(RLIMIT_CORE, &core))
		return 77;
	if (kind == CPU_TRAP) {
		signal(SIGTRAP, SIG_DFL);
		signal(SIGILL, SIG_DFL);
		__builtin_trap();
	}

	int io = kind == IO_DEFAULT || kind == IO_HANDLED;
	int sig = io ? SIGUSR1 : SIGPIPE;
	int catch = kind == IO_HANDLED || kind == PIPE_HANDLED;
	if (signal(sig, catch ? handler : SIG_DFL) == SIG_ERR)
		return 78;
	sigset_t mask;
	sigemptyset(&mask);
	sigaddset(&mask, sig);
	if (sigprocmask(SIG_UNBLOCK, &mask, NULL))
		return 79;
	int fds[2];
	if (pipe(fds))
		return 80;
	if (io) {
		int flags = fcntl(fds[0], F_GETFL);
		if (fcntl(fds[0], F_SETOWN, getpid()) ||
		    fcntl(fds[0], F_SETSIG, sig) ||
		    fcntl(fds[0], F_SETFL, flags | O_ASYNC) ||
		    write(fds[1], "x", 1) != 1)
			return 81;
	} else {
		close(fds[0]);
		if (write(fds[1], "x", 1) != -1 || errno != EPIPE)
			return 82;
	}
	if (io) {
		for (int i = 0; i < 50 && !handled; i++)
			usleep(2000);
	}
	return (catch ? handled == sig : !handled) ? 27 : 83;
}

static int trial(const char *tag, int flags, enum kind kind, int expected)
{
	char *stack = malloc(1 << 18);
	if (!stack)
		return 1;
	pid_t p = clone(child, stack + (1 << 18), SIGCHLD | flags,
			(void *)(uintptr_t)kind);
	if (p < 0) {
		printf("SIGNAL %s error=%d pass=0\n", tag, errno);
		free(stack);
		return 1;
	}
	int status = 0, timed = 1;
	for (int i = 0; i < 200; i++) {
		if (waitpid(p, &status, WNOHANG) == p) {
			timed = 0;
			break;
		}
		usleep(5000);
	}
	if (timed) {
		kill(p, SIGKILL);
		waitpid(p, &status, 0);
	}
	int value = WIFSIGNALED(status) ? -WTERMSIG(status) :
					  WEXITSTATUS(status);
	int pass = !timed &&
		   (expected ? value == expected :
			       (value == -SIGILL || value == -SIGTRAP));
	printf("SIGNAL %s status=%d timed=%d pass=%d\n", tag, value, timed,
	       pass);
	fflush(stdout);
	free(stack);
	return !pass;
}

int main(void)
{
	int failures = 0;
	failures += trial("ordinary-closed-pipe", 0, PIPE_DEFAULT, -SIGPIPE);
	failures += trial("init-closed-pipe", CLONE_NEWPID, PIPE_DEFAULT, 27);
	failures += trial("init-closed-pipe-handler", CLONE_NEWPID,
			  PIPE_HANDLED, 27);
	failures += trial("ordinary-async-io", 0, IO_DEFAULT, -SIGUSR1);
	failures += trial("init-async-io", CLONE_NEWPID, IO_DEFAULT, 27);
	failures +=
		trial("init-async-io-handler", CLONE_NEWPID, IO_HANDLED, 27);
	failures +=
		trial("init-synchronous-cpu-trap", CLONE_NEWPID, CPU_TRAP, 0);
	printf("SIGNAL_FINISH failures=%d\n", failures);
	return !!failures;
}
