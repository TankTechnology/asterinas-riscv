// SPDX-License-Identifier: MPL-2.0

#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <mqueue.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static char name[64];
static int owns_name;

static void cleanup(void)
{
	if (owns_name)
		mq_unlink(name);
}

static void expect_message(mqd_t reader, const char *expected, unsigned priority)
{
	char data[16];
	unsigned actual;

	assert(mq_receive(reader, data, sizeof(data), &actual) ==
	       (ssize_t)strlen(expected));
	assert(memcmp(expected, data, strlen(expected)) == 0);
	assert(actual == priority);
}

int main(void)
{
	struct mq_attr size = { .mq_maxmsg = 3, .mq_msgsize = 16 };
	struct mq_attr change = { .mq_flags = O_NONBLOCK }, before;
	char data[16];

	snprintf(name, sizeof(name), "/aster-mq-%ld", (long)getpid());
	assert(atexit(cleanup) == 0);
	mqd_t reader = mq_open(name, O_CREAT | O_EXCL | O_RDWR, 0600, &size);
	assert(reader >= 0);
	owns_name = 1;
	assert(fcntl(reader, F_GETFD) == FD_CLOEXEC);
	mqd_t peer = mq_open(name, O_RDWR);
	assert(peer >= 0);
	int copy = dup(reader);
	assert(copy >= 0);
	assert(mq_setattr(copy, &change, &before) == 0 && before.mq_flags == 0);
	assert(mq_getattr(reader, &before) == 0 && before.mq_flags == O_NONBLOCK);
	assert(mq_getattr(peer, &before) == 0 && before.mq_flags == 0);

	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		_exit(mq_send(peer, "first", 5, 3) || mq_send(peer, "", 0, 7) ||
		      mq_send(peer, "second", 6, 3));
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
	struct pollfd pfd = { .fd = reader, .events = POLLIN | POLLOUT | POLLRDNORM | POLLWRNORM };
	assert(poll(&pfd, 1, 0) == 1 && pfd.revents == (POLLIN | POLLRDNORM));
	assert(mq_getattr(reader, &before) == 0 && before.mq_curmsgs == 3);
	expect_message(reader, "", 7);
	expect_message(reader, "first", 3);
	expect_message(reader, "second", 3);
	assert(poll(&pfd, 1, 0) == 1 && pfd.revents == (POLLOUT | POLLWRNORM));

	assert(mq_unlink(name) == 0);
	owns_name = 0;
	assert(mq_open(name, O_RDONLY) == -1 && errno == ENOENT);
	mqd_t fresh = mq_open(name, O_CREAT | O_EXCL | O_RDWR | O_NONBLOCK, 0600,
			      &size);
	assert(fresh >= 0);
	owns_name = 1;
	assert(mq_send(peer, "old", 3, 2) == 0);
	assert(mq_receive(fresh, data, sizeof(data), NULL) == -1 && errno == EAGAIN);
	expect_message(reader, "old", 2);
	assert(mq_unlink(name) == 0);
	owns_name = 0;
	assert(mq_close(fresh) == 0 && close(copy) == 0 && mq_close(peer) == 0 &&
	       mq_close(reader) == 0);
	puts("PASS named queue lifetime, priority, shared flags and readiness");
}
