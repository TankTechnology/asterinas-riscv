// SPDX-License-Identifier: MPL-2.0

#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <sys/select.h>

static volatile sig_atomic_t signals_handled;

static void handle_usr1(int signal)
{
	(void)signal;
	++signals_handled;
}

int main(void)
{
	struct sigaction action = { .sa_handler = handle_usr1,
				    .sa_flags = SA_RESTART };
	sigset_t blocked, temporary, restored;
	if (sigemptyset(&action.sa_mask) || sigemptyset(&blocked) ||
	    sigemptyset(&temporary) || sigaddset(&blocked, SIGUSR1) ||
	    sigaction(SIGUSR1, &action, NULL) ||
	    sigprocmask(SIG_BLOCK, &blocked, NULL) || raise(SIGUSR1))
		return 1;

	struct timespec timeout = { .tv_sec = 1 };
	int ret = pselect(0, NULL, NULL, NULL, &timeout, &temporary);
	int saved_errno = errno;
	if (sigprocmask(SIG_SETMASK, NULL, &restored))
		return 1;
	int blocked_again = sigismember(&restored, SIGUSR1);
	printf("PSELECT_CAUGHT ret=%d errno=%d handled=%d restored=%d\n", ret,
	       saved_errno, signals_handled, blocked_again);
	return !(ret == -1 && saved_errno == EINTR && signals_handled == 1 &&
		 blocked_again == 1);
}
