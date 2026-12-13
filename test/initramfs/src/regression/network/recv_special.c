// SPDX-License-Identifier: MPL-2.0

// Special receive queues must not consume ordinary data (LTP recv01/recvmsg01).
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdio.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

static void make_pair(int type, int pair[2])
{
	int listener = socket(AF_INET, type, 0);
	assert(listener >= 0);
	struct sockaddr_in addr = { .sin_family = AF_INET,
				    .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
	assert(!bind(listener, (struct sockaddr *)&addr, sizeof(addr)));
	socklen_t size = sizeof(addr);
	assert(!getsockname(listener, (struct sockaddr *)&addr, &size));
	if (type == SOCK_STREAM)
		assert(!listen(listener, 1));
	pair[0] = socket(AF_INET, type, 0);
	assert(pair[0] >= 0);
	assert(!connect(pair[0], (struct sockaddr *)&addr, sizeof(addr)));
	if (type == SOCK_STREAM) {
		pair[1] = accept(listener, NULL, NULL);
		assert(pair[1] >= 0);
		assert(!close(listener));
	} else {
		pair[1] = listener;
		assert(!getsockname(pair[0], (struct sockaddr *)&addr, &size));
		assert(!connect(pair[1], (struct sockaddr *)&addr, size));
	}
}

static ssize_t receive(int api, int fd, char *byte, size_t size, int flags)
{
	if (api == 0)
		return recv(fd, byte, size, flags);
	if (api == 1)
		return recvfrom(fd, byte, size, flags, NULL, NULL);
	struct iovec iov = { .iov_base = byte, .iov_len = size };
	struct msghdr msg = { .msg_iov = &iov, .msg_iovlen = 1 };
	return recvmsg(fd, &msg, flags);
}

static void check(int type, int api, int special, int state, int zero)
{
	int pair[2];
	make_pair(type, pair);
	char byte = 'x';
	if (state == 1) {
		assert(send(pair[1], "v", 1, 0) == 1);
		struct pollfd pfd = { .fd = pair[0], .events = POLLIN };
		assert(poll(&pfd, 1, 1000) == 1 && (pfd.revents & POLLIN));
	} else if (state == 2) {
		assert(!shutdown(pair[1], SHUT_WR));
		assert(recv(pair[0], &byte, 1, 0) == 0);
	}
	int expected = special & MSG_ERRQUEUE ? EAGAIN :
		       type == SOCK_STREAM    ? EINVAL :
						EOPNOTSUPP;
	// These calls must return immediately even on a blocking socket.
	alarm(2);
	errno = 0;
	assert(receive(api, pair[0], &byte, zero ? 0 : 1, special) == -1);
	assert(errno == expected && byte == 'x');
	alarm(0);
	if (state == 1) {
		assert(recv(pair[0], &byte, 1, MSG_DONTWAIT) == 1 &&
		       byte == 'v');
		assert(recv(pair[0], &byte, 1, MSG_DONTWAIT) == -1 &&
		       errno == EAGAIN);
	}
	assert(!close(pair[0]) && !close(pair[1]));
}

int main(void)
{
	unsigned cases = 0;
	for (int type = SOCK_STREAM; type <= SOCK_DGRAM; type++)
		for (int api = 0; api < 3; api++)
			for (int flag = type == SOCK_STREAM ? 0 : 1; flag < 3;
			     flag++)
				for (int state = 0;
				     state < (type == SOCK_STREAM ? 3 : 2);
				     state++)
					for (int zero = 0; zero < 2; zero++) {
						int flags[] = {
							MSG_OOB, MSG_ERRQUEUE,
							MSG_OOB | MSG_ERRQUEUE
						};
						pid_t child = fork();
						assert(child >= 0);
						if (!child) {
							check(type, api,
							      flags[flag],
							      state, zero);
							_exit(0);
						}
						int status;
						assert(waitpid(child, &status,
							       0) == child);
						printf("RECV_SPECIAL_CASE index=%u type=%d api=%d flag=%d state=%d zero=%d status=%d\n",
						       cases++, type, api,
						       flags[flag], state, zero,
						       status);
						fflush(stdout);
						assert(WIFEXITED(status) &&
						       WEXITSTATUS(status) ==
							       0);
					}
	printf("RECV_SPECIAL_PASS cases=%u\n", cases);
	return 0;
}
