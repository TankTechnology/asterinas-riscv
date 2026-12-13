// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <arpa/inet.h>
#include <assert.h>
#include <linux/inet_diag.h>
#include <linux/netlink.h>
#include <linux/sock_diag.h>
#include <sched.h>
#include <stdio.h>
#include <sys/socket.h>
#include <unistd.h>

static int diag_socket(void)
{
	int fd = socket(AF_NETLINK, SOCK_RAW, NETLINK_SOCK_DIAG);
	assert(fd >= 0);
	return fd;
}

static int query(int fd, int protocol, unsigned short port, unsigned int states)
{
	struct {
		struct nlmsghdr header;
		struct inet_diag_req_v2 req;
	} msg = {
		.header = {
			.nlmsg_len = sizeof(msg),
			.nlmsg_type = SOCK_DIAG_BY_FAMILY,
			.nlmsg_flags = NLM_F_DUMP | NLM_F_REQUEST,
			.nlmsg_seq = 123,
		},
		.req = {
			.sdiag_family = AF_INET,
			.sdiag_protocol = protocol,
			.idiag_states = states,
			.id.idiag_sport = port,
		},
	};
	struct sockaddr_nl kernel = { .nl_family = AF_NETLINK };
	int found = 0;

	assert(sendto(fd, &msg, sizeof(msg), 0, (void *)&kernel,
		      sizeof(kernel)) == sizeof(msg));
	for (;;) {
		_Alignas(struct nlmsghdr) char buf[8192];
		int n = recv(fd, buf, sizeof(buf), 0);
		assert(n > 0);
		for (struct nlmsghdr *h = (void *)buf; NLMSG_OK(h, n);
		     h = NLMSG_NEXT(h, n)) {
			assert(h->nlmsg_seq == 123);
			if (h->nlmsg_type == NLMSG_DONE)
				return found;
			assert(h->nlmsg_type == SOCK_DIAG_BY_FAMILY);
			assert(h->nlmsg_len >= NLMSG_LENGTH(sizeof(struct inet_diag_msg)));
			struct inet_diag_msg *info = NLMSG_DATA(h);
			assert(info->idiag_family == AF_INET);
			assert(info->id.idiag_sport == port);
			assert(info->id.idiag_src[0] == htonl(INADDR_LOOPBACK));
			assert(info->idiag_state == (protocol == IPPROTO_TCP ? 10 : 7));
			found++;
		}
		assert(n == 0);
	}
}

static unsigned short bind_local(int fd)
{
	struct sockaddr_in addr = {
		.sin_family = AF_INET,
		.sin_addr.s_addr = htonl(INADDR_LOOPBACK),
	};
	socklen_t len = sizeof(addr);
	assert(bind(fd, (void *)&addr, sizeof(addr)) == 0);
	assert(getsockname(fd, (void *)&addr, &len) == 0);
	assert(addr.sin_port);
	return addr.sin_port;
}

int main(void)
{
	alarm(10);
	int tcp = socket(AF_INET, SOCK_STREAM, 0);
	int udp = socket(AF_INET, SOCK_DGRAM, 0);
	unsigned short sport = bind_local(tcp);
	unsigned short dport = bind_local(udp);
	assert(listen(tcp, 1) == 0);
	int old = diag_socket();
	assert(query(old, IPPROTO_TCP, sport, 1U << 10) == 1);
	assert(query(old, IPPROTO_TCP, sport, 1U << 1) == 0);
	assert(query(old, IPPROTO_UDP, dport, ~0U) == 1);

	// An existing diagnostic socket stays in its original namespace.
	assert(unshare(CLONE_NEWNET) == 0);
	int fresh = diag_socket();
	assert(query(fresh, IPPROTO_TCP, sport, ~0U) == 0);
	assert(query(old, IPPROTO_TCP, sport, ~0U) == 1);
	assert(query(fresh, IPPROTO_UDP, dport, ~0U) == 0);
	assert(close(udp) == 0);
	assert(query(old, IPPROTO_UDP, dport, ~0U) == 0);
	close(tcp);
	close(old);
	close(fresh);
	puts("SOCK_DIAG_NAMESPACE_PASS");
	return 0;
}
