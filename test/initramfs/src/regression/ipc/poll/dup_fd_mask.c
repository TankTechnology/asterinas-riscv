// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE

#include "../../common/test.h"
#include <poll.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

// `poll(2)` accepts the same descriptor more than once, with different masks.
// OpenSSH does exactly that on its connection: POLLIN first, then an empty
// mask that only asks for ERR/HUP. The kernel used to keep one filter per
// observer, so the second registration replaced the first: data that arrived
// while the caller was already blocked no longer woke it, and the call timed
// out with the descriptor readable (the SSH exec request sat in the receive
// queue and was never read).
//
// Two details make this a real test of the lost wakeup:
//
//   * The data must arrive *after* the waiter has blocked. A readiness check
//     during registration sees it regardless of the masks, and the poll would
//     then pass without ever exercising the wakeup. So the write comes from a
//     child, half a second later: a huge margin over the microseconds the
//     parent needs to reach `poll`.
//   * The writer must stay alive. If it exits right after the write, SIGCHLD
//     wakes the sleeping parent through the signal path, the poll call
//     re-checks readiness and succeeds even with the broken filter. The child
//     therefore waits for a byte on a control pipe before it exits.
//
// This is the userspace half of the guard; the unit test
// `duplicate_registration_keeps_the_earlier_mask` covers the same contract
// inside the kernel.
FN_TEST(duplicate_fd_keeps_the_earlier_mask)
{
	int fildes[2];
	int ctl[2];
	struct pollfd fds[2];
	char byte = 'x';

	TEST_SUCC(socketpair(AF_UNIX, SOCK_STREAM, 0, fildes));
	TEST_SUCC(pipe(ctl));

	fds[0].fd = fildes[0];
	fds[0].events = POLLIN;
	fds[1].fd = fildes[0];
	fds[1].events = 0;

	pid_t child = fork();
	if (child == 0) {
		// Let the parent block in poll before the descriptor turns readable.
		usleep(500 * 1000);
		(void)!write(fildes[1], &byte, sizeof(byte));
		// Stay alive (keep both ends open, deliver no SIGCHLD) until the
		// parent is done polling.
		(void)!read(ctl[0], &byte, sizeof(byte));
		_exit(0);
	}
	TEST_RES(child, _ret >= 0);

	// A timeout is a failure, not a wait: the child writes well before it.
	TEST_RES(poll(fds, 2, 3000), _ret == 1);
	TEST_RES(fds[0].revents & POLLIN, _ret != 0);

	// Release the child and reap it.
	TEST_RES(write(ctl[1], &byte, sizeof(byte)), _ret == 1);
	TEST_RES(waitpid(child, NULL, 0), _ret == child);

	TEST_SUCC(close(fildes[0]));
	TEST_SUCC(close(fildes[1]));
	TEST_SUCC(close(ctl[0]));
	TEST_SUCC(close(ctl[1]));
}
END_TEST()
