// SPDX-License-Identifier: MPL-2.0

// Regressions for MSG_DONTWAIT being ignored and UDP MSG_OOB sending ordinary
// data, found by the fixed LTP network cohort (shutdown01 and send01).
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/netlink.h>
#include <netinet/in.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

enum kind { UNIX_STREAM, UNIX_SEQPACKET, UNIX_DGRAM, TCP, UDP, NETLINK };
enum operation {
	EMPTY_RECV,
	LATER_BLOCKING,
	PEEK_DATA,
	FULL_SEND,
	UDP_OOB,
	OVERSIZED_OOB,
	SHUTDOWN
};

static const char *names[] = { "unix-stream", "unix-seqpacket",
			       "unix-dgram",  "tcp",
			       "udp",	      "netlink" };

static void make_pair(enum kind kind, int pair[2])
{
	if (kind <= UNIX_DGRAM) {
		int types[] = { SOCK_STREAM, SOCK_SEQPACKET, SOCK_DGRAM };
		assert(!socketpair(AF_UNIX, types[kind], 0, pair));
		return;
	}
	assert(kind == TCP || kind == UDP);
	int type = kind == TCP ? SOCK_STREAM : SOCK_DGRAM;
	int listener = socket(AF_INET, type, 0);
	assert(listener >= 0);
	struct sockaddr_in addr = { .sin_family = AF_INET,
				    .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
	assert(!bind(listener, (struct sockaddr *)&addr, sizeof(addr)));
	socklen_t size = sizeof(addr);
	assert(!getsockname(listener, (struct sockaddr *)&addr, &size));
	if (kind == TCP)
		assert(!listen(listener, 1));
	pair[0] = socket(AF_INET, type, 0);
	assert(pair[0] >= 0);
	assert(!connect(pair[0], (struct sockaddr *)&addr, sizeof(addr)));
	if (kind == TCP) {
		pair[1] = accept(listener, NULL, NULL);
		assert(pair[1] >= 0);
		assert(!close(listener));
	} else {
		pair[1] = listener;
		size = sizeof(addr);
		assert(!getsockname(pair[0], (struct sockaddr *)&addr, &size));
		assert(!connect(pair[1], (struct sockaddr *)&addr,
				sizeof(addr)));
	}
}

static void empty_recv(enum kind kind)
{
	int pair[2];
	if (kind == NETLINK) {
		pair[0] = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
		assert(pair[0] >= 0);
		struct sockaddr_nl addr = { .nl_family = AF_NETLINK };
		assert(!bind(pair[0], (struct sockaddr *)&addr, sizeof(addr)));
		pair[1] = -1;
	} else
		make_pair(kind, pair);
	char byte;
	assert(recv(pair[0], &byte, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);
	assert(!close(pair[0]));
	if (pair[1] >= 0)
		assert(!close(pair[1]));
}

static void later_blocking(enum kind kind)
{
	int pair[2];
	make_pair(kind, pair);
	int alias = dup(pair[0]);
	assert(alias >= 0);
	int flags = fcntl(alias, F_GETFL);
	assert(flags >= 0 && !(flags & O_NONBLOCK));
	char byte;
	assert(recv(pair[0], &byte, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);
	assert(fcntl(alias, F_GETFL) == flags);
	int ready[2];
	assert(!pipe(ready));
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		assert(!close(ready[1]));
		assert(!close(pair[0]) && !close(alias));
		assert(read(ready[0], &byte, 1) == 1);
		assert(!usleep(20000));
		assert(send(pair[1], "b", 1, MSG_NOSIGNAL) == 1);
		assert(!close(ready[0]) && !close(pair[1]));
		_exit(0);
	}
	assert(!close(ready[0]) && !close(pair[1]));
	assert(write(ready[1], "r", 1) == 1);
	assert(recv(alias, &byte, 1, 0) == 1 && byte == 'b');
	int status;
	assert(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	       !WEXITSTATUS(status));
	assert(!close(ready[1]) && !close(pair[0]) && !close(alias));
}

static void peek_data(enum kind kind)
{
	int pair[2];
	make_pair(kind, pair);
	char byte;
	assert(send(pair[1], "p", 1, MSG_NOSIGNAL) == 1);
	assert(recv(pair[0], &byte, 1, MSG_DONTWAIT | MSG_PEEK) == 1 &&
	       byte == 'p');
	assert(recv(pair[0], &byte, 1, MSG_DONTWAIT) == 1 && byte == 'p');
	assert(recv(pair[0], &byte, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);
	assert(!close(pair[0]) && !close(pair[1]));
}

static void full_send(enum kind kind)
{
	int pair[2];
	make_pair(kind, pair);
	char buffer[4096] = { 0 };
	size_t total = 0;
	for (;;) {
		ssize_t sent = send(pair[0], buffer, sizeof(buffer),
				    MSG_DONTWAIT | MSG_NOSIGNAL);
		if (sent < 0) {
			assert(errno == EAGAIN);
			break;
		}
		assert(sent > 0);
		total += sent;
		assert(total < 8 * 1024 * 1024);
	}
	assert(total > 0 && !(fcntl(pair[0], F_GETFL) & O_NONBLOCK));
	assert(recv(pair[1], buffer, sizeof(buffer), MSG_DONTWAIT) > 0);
	assert(!close(pair[0]) && !close(pair[1]));
}

static void udp_oob(int api)
{
	int pair[2];
	make_pair(UDP, pair);
	struct sockaddr_in addr;
	socklen_t size = sizeof(addr);
	assert(!getpeername(pair[0], (struct sockaddr *)&addr, &size));
	struct iovec iov = { .iov_base = "x", .iov_len = 1 };
	struct msghdr msg = { .msg_name = &addr,
			      .msg_namelen = size,
			      .msg_iov = &iov,
			      .msg_iovlen = 1 };
	ssize_t ret;
	if (api == 0)
		ret = send(pair[0], "x", 1, MSG_OOB);
	else if (api == 1)
		ret = sendto(pair[0], "x", 1, MSG_OOB, (struct sockaddr *)&addr,
			     size);
	else
		ret = sendmsg(pair[0], &msg, MSG_OOB);
	assert(ret == -1 && errno == EOPNOTSUPP);
	// The failed call must not enqueue an ordinary datagram.
	assert(send(pair[0], "v", 1, 0) == 1);
	char byte;
	assert(recv(pair[1], &byte, 1, 0) == 1 && byte == 'v');
	assert(recv(pair[1], &byte, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);
	assert(!close(pair[0]) && !close(pair[1]));
}

static void oversized_oob(void)
{
	int pair[2];
	make_pair(UDP, pair);
	static char buffer[65536];
	assert(send(pair[0], buffer, sizeof(buffer), MSG_OOB) == -1 &&
	       errno == EMSGSIZE);
	assert(!close(pair[0]) && !close(pair[1]));
}

static void check_shutdown(int how)
{
	int pair[2];
	make_pair(UNIX_STREAM, pair);
	assert(!shutdown(pair[0], how));
	char byte;
	ssize_t received = recv(pair[0], &byte, 1, MSG_DONTWAIT);
	if (how == SHUT_WR)
		assert(received == -1 && errno == EAGAIN);
	else
		assert(received == 0);
	ssize_t sent = send(pair[0], "s", 1, MSG_NOSIGNAL | MSG_DONTWAIT);
	if (how == SHUT_RD)
		assert(sent == 1);
	else
		assert(sent == -1 && errno == EPIPE);
	assert(!close(pair[0]) && !close(pair[1]));
}

static int run(enum operation op, enum kind kind, int arg)
{
	fflush(NULL);
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		alarm(op == FULL_SEND ? 5 : 2);
		switch (op) {
		case EMPTY_RECV:
			empty_recv(kind);
			break;
		case LATER_BLOCKING:
			later_blocking(kind);
			break;
		case PEEK_DATA:
			peek_data(kind);
			break;
		case FULL_SEND:
			full_send(kind);
			break;
		case UDP_OOB:
			udp_oob(arg);
			break;
		case OVERSIZED_OOB:
			oversized_oob();
			break;
		case SHUTDOWN:
			check_shutdown(arg);
			break;
		}
		_exit(0);
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	int passed = WIFEXITED(status) && !WEXITSTATUS(status);
	printf("SOCKET_MESSAGE_IO_CASE op=%d kind=%s arg=%d status=%d passed=%d\n",
	       op, names[kind], arg, status, passed);
	return passed;
}

int main(void)
{
	int passed = 0, total = 0;
	for (int kind = UNIX_STREAM; kind <= NETLINK; kind++) {
		passed += run(EMPTY_RECV, kind, 0);
		total++;
	}
	for (int kind = UNIX_STREAM; kind <= UDP; kind++) {
		passed += run(LATER_BLOCKING, kind, 0);
		passed += run(PEEK_DATA, kind, 0);
		total += 2;
		if (kind != UDP) {
			passed += run(FULL_SEND, kind, 0);
			total++;
		}
	}
	for (int api = 0; api < 3; api++) {
		passed += run(UDP_OOB, UDP, api);
		total++;
	}
	passed += run(OVERSIZED_OOB, UDP, 0);
	total++;
	for (int how = SHUT_RD; how <= SHUT_RDWR; how++) {
		passed += run(SHUTDOWN, UNIX_STREAM, how);
		total++;
	}
	printf("SOCKET_MESSAGE_IO_%s cases=%d/%d\n",
	       passed == total ? "PASS" : "FAIL", passed, total);
	return passed != total;
}
