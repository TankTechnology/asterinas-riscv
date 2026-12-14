// SPDX-License-Identifier: MPL-2.0
// IPv4 ping sockets, restricted to the local interface.
#include <arpa/inet.h>
#include <assert.h>
#include <errno.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <unistd.h>

static int ping_socket(void)
{
	return socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
}

static unsigned short identifier(int fd)
{
	struct sockaddr_in local;
	socklen_t len = sizeof(local);
	assert(!getsockname(fd, (void *)&local, &len));
	assert(local.sin_family == AF_INET && local.sin_port);
	return local.sin_port;
}

static void reply(int fd, int value)
{
	unsigned char msg[12], copy[12];
	struct pollfd p = { .fd = fd, .events = POLLIN };
	assert(poll(&p, 1, 500) == 1 && (p.revents & POLLIN));
	assert(recv(fd, copy, 12, MSG_PEEK) == 12);
	struct sockaddr_in from;
	socklen_t len = sizeof(from);
	assert(recvfrom(fd, msg, 12, 0, (void *)&from, &len) == 12);
	assert(!memcmp(copy, msg, 12) && from.sin_addr.s_addr == htonl(INADDR_LOOPBACK));
	assert(!msg[0] && !msg[1] && msg[8] == value);
	unsigned short id;
	memcpy(&id, msg + 4, 2);
	assert(id == identifier(fd));
	unsigned sum = 0;
	for (int i = 0; i < 12; i += 2)
		sum += msg[i] * 256 + msg[i + 1];
	while (sum >> 16)
		sum = (sum & 65535) + (sum >> 16);
	assert(sum == 65535);
}

int main(void)
{
	int status;
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		assert(!setuid(65534));
		assert(ping_socket() < 0 && (errno == EPERM || errno == EACCES));
		_exit(0);
	}
	assert(waitpid(child, &status, 0) == child && !status);
	puts("ICMP_PERMISSION_PASS");
	struct sockaddr_in lo = { .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
	int a = ping_socket(), b = ping_socket();
	assert(a >= 0 && b >= 0 && identifier(a) != identifier(b));
	assert(!connect(a, (void *)&lo, sizeof(lo)));
	unsigned char req[12] = { 0 };
	assert(send(a, req, 12, 0) < 0 && errno == EINVAL);
	req[0] = 8;
	for (int i = 1; i <= 3; i++) {
		req[8] = i;
		assert(send(a, req, 12, 0) == 12);
		req[8] = i + 16;
		assert(sendto(b, req, 12, 0, (void *)&lo, sizeof(lo)) == 12);
		reply(b, i + 16);
		reply(a, i);
		printf("ICMP_ECHO_PASS round=%d\n", i);
	}
	struct timeval t = { .tv_usec = 40000 };
	assert(!setsockopt(a, SOL_SOCKET, SO_RCVTIMEO, &t, sizeof(t)));
	assert(recv(a, req, 12, 0) < 0 && errno == EAGAIN);
	assert(!close(a) && !close(b));
	puts("ICMP_TIMEOUT_PASS");
}
