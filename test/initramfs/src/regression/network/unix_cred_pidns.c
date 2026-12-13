// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <sched.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

static pid_t recv_pid(int fd)
{
	char data;
	struct iovec iov = { &data, sizeof(data) };
	union {
		struct cmsghdr align;
		char bytes[CMSG_SPACE(sizeof(struct ucred))];
	} control;
	struct msghdr msg = {
		.msg_iov = &iov,
		.msg_iovlen = 1,
		.msg_control = control.bytes,
		.msg_controllen = sizeof(control.bytes),
	};
	assert(recvmsg(fd, &msg, 0) == 1);
	struct cmsghdr *h = CMSG_FIRSTHDR(&msg);
	assert(h && h->cmsg_level == SOL_SOCKET &&
	       h->cmsg_type == SCM_CREDENTIALS);
	struct ucred who;
	assert(h->cmsg_len == CMSG_LEN(sizeof(who)));
	memcpy(&who, CMSG_DATA(h), sizeof(who));
	return who.pid;
}

int main(void)
{
	int pair[2], on = 1;
	assert(socketpair(AF_UNIX, SOCK_DGRAM | SOCK_NONBLOCK, 0, pair) == 0);
	for (int i = 0; i < 2; i++)
		assert(setsockopt(pair[i], SOL_SOCKET, SO_PASSCRED, &on,
				  sizeof(on)) == 0);
	assert(send(pair[0], "p", 1, 0) == 1);
#ifndef __asterinas__
	if (unshare(CLONE_NEWPID) < 0) {
		assert(errno == EPERM);
		return 0;
	}
#else
	assert(unshare(CLONE_NEWPID) == 0);
#endif
	pid_t child = fork();
	assert(child >= 0);
	if (child == 0) {
		assert(getpid() == 1);
		struct ucred peer;
		socklen_t len = sizeof(peer);
		assert(getsockopt(pair[1], SOL_SOCKET, SO_PEERCRED, &peer,
				  &len) == 0);
		assert(len == sizeof(peer) && peer.pid == 0);
		assert(recv_pid(pair[1]) == 0);
		assert(send(pair[1], "c", 1, 0) == 1);
		_exit(0);
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
	// The sender has been reaped. Its queued credentials retain the ancestor PID.
	assert(recv_pid(pair[0]) == child);
	puts("UNIX_CRED_PIDNS_PASS");
	return 0;
}
