// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <arpa/inet.h>
#include <assert.h>
#include <errno.h>
#include <net/if.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

static int socket_new(int reuse)
{
	int fd = socket(AF_INET, SOCK_STREAM, 0);
	assert(fd >= 0);
	struct timeval timeout = { .tv_sec = 1 };
	assert(!setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout,
			   sizeof(timeout)));
	assert(!setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout,
			   sizeof(timeout)));
	if (reuse)
		assert(!setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &reuse,
				   sizeof(reuse)));
	return fd;
}

static struct sockaddr_in address(const char *ip, unsigned short port)
{
	struct sockaddr_in addr = { .sin_family = AF_INET,
				    .sin_port = htons(port) };
	assert(inet_pton(AF_INET, ip, &addr.sin_addr) == 1);
	return addr;
}

static unsigned short port_of(int fd)
{
	struct sockaddr_in addr;
	socklen_t length = sizeof(addr);
	assert(!getsockname(fd, (struct sockaddr *)&addr, &length));
	return ntohs(addr.sin_port);
}

static int bind_new(const char *ip, unsigned short port, int reuse)
{
	int fd = socket_new(reuse);
	struct sockaddr_in addr = address(ip, port);
	if (bind(fd, (struct sockaddr *)&addr, sizeof(addr))) {
		int error = errno;
		close(fd);
		errno = error;
		return -1;
	}
	return fd;
}

static int transfer(int listener, const char *ip)
{
	int client = socket_new(0);
	struct sockaddr_in target = address(ip, port_of(listener));
	if (connect(client, (struct sockaddr *)&target, sizeof(target))) {
		close(client);
		return 0;
	}
	int accepted = accept(listener, NULL, NULL);
	assert(accepted >= 0);
	char data[8] = { 0 };
	assert(send(client, "request", 7, 0) == 7);
	assert(recv(accepted, data, 7, MSG_WAITALL) == 7);
	assert(!memcmp(data, "request", 7));
	assert(send(accepted, "reply", 5, 0) == 5);
	assert(recv(client, data, 5, MSG_WAITALL) == 5);
	assert(!memcmp(data, "reply", 5));
	struct sockaddr_in local;
	socklen_t length = sizeof(local);
	assert(!getsockname(accepted, (struct sockaddr *)&local, &length));
	if (target.sin_addr.s_addr == INADDR_ANY)
		target.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
	int valid = local.sin_addr.s_addr == target.sin_addr.s_addr;
	struct linger reset = { .l_onoff = 1 };
	assert(!setsockopt(client, SOL_SOCKET, SO_LINGER, &reset,
			   sizeof(reset)));
	assert(!setsockopt(accepted, SOL_SOCKET, SO_LINGER, &reset,
			   sizeof(reset)));
	close(accepted);
	close(client);
	return valid;
}

static int race_bind(void)
{
	int probe = bind_new("0.0.0.0", 0, 0);
	assert(probe >= 0);
	unsigned short port = port_of(probe);
	close(probe);
	int start[2], results[2], finish[2];
	assert(!pipe(start) && !pipe(results) && !pipe(finish));
	pid_t children[4];
	for (int i = 0; i < 4; i++) {
		children[i] = fork();
		assert(children[i] >= 0);
		if (!children[i]) {
			char token;
			close(start[1]);
			close(results[0]);
			close(finish[1]);
			assert(read(start[0], &token, 1) == 1);
			int fd = bind_new("0.0.0.0", port, 0);
			token = fd >= 0 ? '1' :
					  (errno == EADDRINUSE ? '0' : 'E');
			assert(write(results[1], &token, 1) == 1);
			assert(read(finish[0], &token, 1) == 1);
			if (fd >= 0)
				close(fd);
			_exit(0);
		}
	}
	close(start[0]);
	close(results[1]);
	close(finish[0]);
	assert(write(start[1], "go!!", 4) == 4);
	int winners = 0, failures = 0;
	for (int i = 0; i < 4; i++) {
		char token;
		assert(read(results[0], &token, 1) == 1);
		winners += token == '1';
		failures += token == '0';
	}
	assert(write(finish[1], "done", 4) == 4);
	for (int i = 0; i < 4; i++) {
		int status;
		assert(waitpid(children[i], &status, 0) == children[i]);
		assert(WIFEXITED(status) && !WEXITSTATUS(status));
	}
	close(start[1]);
	close(results[0]);
	close(finish[1]);
	return winners == 1 && failures == 3;
}

int main(void)
{
	alarm(30);
	char physical[INET_ADDRSTRLEN] = { 0 };
	int control = socket_new(0);
	struct if_nameindex *interfaces = if_nameindex();
	assert(interfaces);
	for (struct if_nameindex *i = interfaces; i->if_index; i++) {
		if (!strcmp(i->if_name, "lo"))
			continue;
		struct ifreq req = { 0 };
		strncpy(req.ifr_name, i->if_name, IFNAMSIZ - 1);
		if (!ioctl(control, SIOCGIFADDR, &req)) {
			struct sockaddr_in *addr =
				(struct sockaddr_in *)&req.ifr_addr;
			assert(inet_ntop(AF_INET, &addr->sin_addr, physical,
					 sizeof(physical)));
			break;
		}
	}
	if_freenameindex(interfaces);
	close(control);
	assert(physical[0]);
	int passed = 0;
	int listener = bind_new("0.0.0.0", 0, 1);
	assert(listener >= 0 && !listen(listener, 8));
	const char *targets[] = { "127.0.0.1", "0.0.0.0", physical };
	for (int i = 0; i < 3; i++) {
		int valid = transfer(listener, targets[i]);
		passed += valid;
		printf("TCP_WILDCARD_TRANSFER target=%s passed=%d\n",
		       targets[i], valid);
	}
	close(listener);
	listener = bind_new("0.0.0.0", 0, 1);
	assert(listener >= 0 && !listen(listener, 8));
	unsigned short port = port_of(listener);
	int conflicting = bind_new("127.0.0.1", port, 1);
	int valid = conflicting < 0 && errno == EADDRINUSE;
	if (conflicting >= 0)
		close(conflicting);
	passed += valid;
	printf("TCP_WILDCARD_CONFLICT passed=%d\n", valid);
	close(listener);
	int rebound = bind_new("0.0.0.0", port, 1);
	valid = rebound >= 0;
	passed += valid;
	if (rebound >= 0)
		close(rebound);
	printf("TCP_WILDCARD_RELEASE passed=%d\n", valid);
	int local = bind_new("127.0.0.1", 0, 0);
	assert(local >= 0);
	port = port_of(local);
	int wildcard = bind_new("0.0.0.0", port, 0);
	valid = wildcard < 0 && errno == EADDRINUSE;
	if (wildcard >= 0)
		close(wildcard);
	int external = bind_new(physical, port, 0);
	valid &= external >= 0;
	passed += valid;
	if (external >= 0)
		close(external);
	close(local);
	printf("TCP_WILDCARD_ROLLBACK passed=%d\n", valid);
	listener = bind_new("0.0.0.0", 0, 1);
	assert(listener >= 0 && !listen(listener, 4));
	port = port_of(listener);
	int pending = socket_new(0);
	struct sockaddr_in target = address("127.0.0.1", port);
	valid = !connect(pending, (struct sockaddr *)&target, sizeof(target));
	close(listener);
	if (valid) {
		struct pollfd ready = { .fd = pending, .events = POLLIN };
		int ret = poll(&ready, 1, 1000);
		assert(ret >= 0);
		char byte;
		int received = ret ? recv(pending, &byte, 1, 0) : -1;
		valid = ret && (received == 0 ||
				(received < 0 && errno == ECONNRESET));
	}
	close(pending);
	rebound = -1;
	for (int i = 0; i < 50 && rebound < 0; i++) {
		rebound = bind_new("0.0.0.0", port, 1);
		if (rebound < 0)
			usleep(20000);
	}
	valid &= rebound >= 0;
	passed += valid;
	if (rebound >= 0)
		close(rebound);
	printf("TCP_WILDCARD_CLOSE_PENDING passed=%d\n", valid);
	local = bind_new("127.0.0.1", 0, 1);
	assert(local >= 0);
	port = port_of(local);
	wildcard = bind_new("0.0.0.0", port, 1);
	assert(wildcard >= 0 && !listen(local, 4));
	valid = listen(wildcard, 4) < 0 && errno == EADDRINUSE;
	close(local);
	valid &= !listen(wildcard, 4);
	close(wildcard);
	rebound = bind_new("0.0.0.0", port, 0);
	valid &= rebound >= 0;
	passed += valid;
	if (rebound >= 0)
		close(rebound);
	printf("TCP_WILDCARD_LISTEN_ROLLBACK passed=%d\n", valid);
	valid = race_bind();
	passed += valid;
	printf("TCP_WILDCARD_RACE passed=%d\n", valid);
	printf("TCP_WILDCARD_%s cases=%d/9\n", passed == 9 ? "PASS" : "FAIL",
	       passed);
	return passed != 9;
}
