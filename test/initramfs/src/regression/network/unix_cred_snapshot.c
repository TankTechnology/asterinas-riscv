// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <grp.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

static void check_peer_pid(int fd, pid_t pid)
{
	struct ucred peer;
	socklen_t len = sizeof(peer);
	assert(getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &peer, &len) == 0);
	assert(len == sizeof(peer) && peer.pid == pid);
}

static void test_relisten(void)
{
	struct sockaddr_un addr = { .sun_family = AF_UNIX };
	int n = snprintf(addr.sun_path + 1, sizeof(addr.sun_path) - 1,
			 "cred-snapshot-%d", getpid());
	assert(n > 0 && (size_t)n < sizeof(addr.sun_path) - 1);
	socklen_t len = offsetof(struct sockaddr_un, sun_path) + 1 + n;
	int listener = socket(AF_UNIX, SOCK_STREAM, 0);
	int first = socket(AF_UNIX, SOCK_STREAM, 0);
	int second = socket(AF_UNIX, SOCK_STREAM, 0);
	assert(listener >= 0 && first >= 0 && second >= 0);
	assert(bind(listener, (struct sockaddr *)&addr, len) == 0);
	assert(listen(listener, 4) == 0);
	assert(connect(first, (struct sockaddr *)&addr, len) == 0);
	pid_t child = fork();
	assert(child >= 0);
	if (child == 0)
		_exit(listen(listener, 8) != 0);
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
	assert(connect(second, (struct sockaddr *)&addr, len) == 0);
	check_peer_pid(first, getpid());
	check_peer_pid(second, child);
	assert(close(first) == 0 && close(second) == 0 && close(listener) == 0);
}

/* Electron's zygote receiver reads queued credentials after the sender runs. */
int main(void)
{
	test_relisten();
	int pair[2], on = 1;
	struct ucred peer;
	socklen_t len = sizeof(peer);
	gid_t group = 37;
	assert(setgroups(1, &group) == 0);
	assert(socketpair(AF_UNIX, SOCK_STREAM, 0, pair) == 0);
	assert(setsockopt(pair[1], SOL_SOCKET, SO_PASSCRED, &on, sizeof(on)) ==
	       0);

	struct ucred before = { getpid(), getuid(), getgid() };
	assert(send(pair[0], "a", 1, 0) == 1);
	assert(setgroups(0, NULL) == 0);
	assert(setgid(65534) == 0 && setuid(65534) == 0);
	assert(send(pair[0], "b", 1, 0) == 1);
	assert(getsockopt(pair[1], SOL_SOCKET, SO_PEERCRED, &peer, &len) == 0);
	assert(len == sizeof(peer) && peer.pid == before.pid &&
	       peer.uid == before.uid && peer.gid == before.gid);
	gid_t seen;
	len = sizeof(seen);
	assert(getsockopt(pair[1], SOL_SOCKET, SO_PEERGROUPS, &seen, &len) ==
	       0);
	assert(len == sizeof(seen) && seen == group);

	for (int i = 0; i < 2; ++i) {
		union {
			struct cmsghdr align;
			char data[CMSG_SPACE(sizeof(peer))];
		} control;
		char buf[2];
		struct iovec io = { buf, sizeof(buf) };
		struct msghdr msg = { .msg_iov = &io,
				      .msg_iovlen = 1,
				      .msg_control = control.data,
				      .msg_controllen = sizeof(control.data) };
		assert(recvmsg(pair[1], &msg, 0) == 1 && buf[0] == 'a' + i);
		struct cmsghdr *header = CMSG_FIRSTHDR(&msg);
		assert(header && header->cmsg_level == SOL_SOCKET &&
		       header->cmsg_type == SCM_CREDENTIALS &&
		       header->cmsg_len == CMSG_LEN(sizeof(peer)));
		memcpy(&peer, CMSG_DATA(header), sizeof(peer));
		assert(peer.pid == before.pid &&
		       peer.uid == (i ? getuid() : before.uid) &&
		       peer.gid == (i ? getgid() : before.gid));
	}
	assert(close(pair[0]) == 0 && close(pair[1]) == 0);
	puts("unix_cred_snapshot PASS");
	return 0;
}
