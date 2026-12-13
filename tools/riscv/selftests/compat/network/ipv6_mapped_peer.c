// SPDX-License-Identifier: MPL-2.0

#include <arpa/inet.h>
#include <assert.h>
#include <errno.h>
#include <stdio.h>
#include <sys/socket.h>
#include <unistd.h>

static void check_peer(int fd, int local, in_port_t port)
{
	struct sockaddr_in6 peer;
	socklen_t len = sizeof(peer);
	int rc = local ? getsockname(fd, (struct sockaddr *)&peer, &len) :
			 getpeername(fd, (struct sockaddr *)&peer, &len);
	assert(rc == 0 && len == sizeof(peer));
	assert(peer.sin6_family == AF_INET6);
	assert(IN6_IS_ADDR_V4MAPPED(&peer.sin6_addr));
	assert(!port || peer.sin6_port == port);
}

static void check_mapped(int type)
{
	int server = socket(AF_INET, type, 0);
	int client = socket(AF_INET6, type, 0);
	struct sockaddr_in local = { .sin_family = AF_INET,
				     .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
	socklen_t len = sizeof(local);
	assert(server >= 0 && client >= 0);
	assert(bind(server, (struct sockaddr *)&local, len) == 0);
	assert(getsockname(server, (struct sockaddr *)&local, &len) == 0);
	if (type == SOCK_STREAM)
		assert(listen(server, 1) == 0);

	struct sockaddr_in6 mapped = { .sin6_family = AF_INET6,
				       .sin6_port = local.sin_port };
	assert(inet_pton(AF_INET6, "::ffff:127.0.0.1", &mapped.sin6_addr) == 1);
	assert(connect(client, (struct sockaddr *)&mapped, sizeof(mapped)) == 0);
	check_peer(client, 0, local.sin_port);
	check_peer(client, 1, 0);

	int reader = type == SOCK_STREAM ? accept(server, NULL, NULL) : server;
	assert(reader >= 0);
	assert(send(client, "z", 1, 0) == 1);
	char byte = 0;
	assert(recv(reader, &byte, 1, 0) == 1 && byte == 'z');
	if (reader != server)
		close(reader);
	close(server);
	close(client);
}

static void check_release(int type)
{
	int owner = socket(AF_INET6, type, 0);
	int v4 = socket(AF_INET, type, 0);
	struct sockaddr_in6 any6 = { .sin6_family = AF_INET6 };
	socklen_t len = sizeof(any6);
	assert(owner >= 0 && v4 >= 0);
	assert(bind(owner, (struct sockaddr *)&any6, len) == 0);
	assert(getsockname(owner, (struct sockaddr *)&any6, &len) == 0);
	struct sockaddr_in one = { .sin_family = AF_INET,
				   .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
				   .sin_port = any6.sin6_port };
	assert(bind(v4, (struct sockaddr *)&one, sizeof(one)) == -1);
	assert(errno == EADDRINUSE);
	assert(close(owner) == 0);
	assert(bind(v4, (struct sockaddr *)&one, sizeof(one)) == 0);
	close(v4);
}

int main(void)
{
	alarm(15);
	check_release(SOCK_STREAM);
	check_release(SOCK_DGRAM);
	check_mapped(SOCK_STREAM);
	check_mapped(SOCK_DGRAM);
	puts("MAPPED_PEERS_AND_RELEASE_OK");
	return 0;
}
