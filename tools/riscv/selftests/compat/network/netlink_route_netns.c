// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <linux/rtnetlink.h>
#include <sched.h>
#include <stdbool.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

#define SHARED_PORT 0x4e4c4e53U

static int route_socket(void)
{
	struct sockaddr_nl addr = { .nl_family = AF_NETLINK, .nl_pid = SHARED_PORT };
	int fd = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
	assert(fd >= 0);
	assert(bind(fd, (struct sockaddr *)&addr, sizeof(addr)) == 0);
	return fd;
}

struct snapshot {
	bool lo, address, main_route;
	int eth_index;
};

static void inspect(struct nlmsghdr *msg, struct snapshot *view)
{
	if (msg->nlmsg_type == RTM_NEWLINK) {
		struct ifinfomsg *link = NLMSG_DATA(msg);
		assert(msg->nlmsg_len >= NLMSG_LENGTH(sizeof(*link)));
		int left = IFLA_PAYLOAD(msg);
		for (struct rtattr *a = IFLA_RTA(link); RTA_OK(a, left);
		     a = RTA_NEXT(a, left)) {
			if (a->rta_type != IFLA_IFNAME)
				continue;
			assert(memchr(RTA_DATA(a), 0, RTA_PAYLOAD(a)));
			if (!strcmp(RTA_DATA(a), "lo"))
				view->lo = true;
			if (!strcmp(RTA_DATA(a), "eth0"))
				view->eth_index = link->ifi_index;
		}
	} else if (msg->nlmsg_type == RTM_NEWADDR) {
		struct ifaddrmsg *addr = NLMSG_DATA(msg);
		assert(msg->nlmsg_len >= NLMSG_LENGTH(sizeof(*addr)));
		if (addr->ifa_family == AF_INET && addr->ifa_index == view->eth_index)
			view->address = true;
	} else {
		assert(msg->nlmsg_type == RTM_NEWROUTE);
		struct rtmsg *route = NLMSG_DATA(msg);
		assert(msg->nlmsg_len >= NLMSG_LENGTH(sizeof(*route)));
		if (route->rtm_family == AF_INET && route->rtm_table == RT_TABLE_MAIN)
			view->main_route = true;
	}
}

static void dump(int fd, int type, size_t size, struct snapshot *view)
{
	struct {
		struct nlmsghdr header;
		union {
			struct ifinfomsg link;
			struct ifaddrmsg address;
			struct rtmsg route;
		} body;
	} request = { .header = {
		.nlmsg_len = NLMSG_LENGTH(size),
		.nlmsg_type = type,
		.nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP,
		.nlmsg_seq = type,
	} };
	if (type == RTM_GETROUTE)
		request.body.route.rtm_family = AF_INET;
	int len = request.header.nlmsg_len;
	assert(send(fd, &request, len, 0) == len);
	for (;;) {
		_Alignas(struct nlmsghdr) char buf[8192];
		int left = recv(fd, buf, sizeof(buf), 0);
		assert(left > 0);
		for (struct nlmsghdr *msg = (void *)buf; NLMSG_OK(msg, left);
		     msg = NLMSG_NEXT(msg, left)) {
			assert(msg->nlmsg_seq == type);
			assert(!(msg->nlmsg_flags & NLM_F_DUMP_INTR));
			if (msg->nlmsg_type == NLMSG_DONE)
				return;
			assert(msg->nlmsg_type != NLMSG_ERROR);
			inspect(msg, view);
		}
		assert(left == 0);
	}
}

static void check_namespace(int fd, bool ethernet)
{
	struct snapshot view = {};
	dump(fd, RTM_GETLINK, sizeof(struct ifinfomsg), &view);
	dump(fd, RTM_GETADDR, sizeof(struct ifaddrmsg), &view);
	dump(fd, RTM_GETROUTE, sizeof(struct rtmsg), &view);
	assert(view.lo && (view.eth_index != 0) == ethernet);
	assert(view.address == ethernet && view.main_route == ethernet);
}

int main(void)
{
	alarm(8);
	int original = route_socket();
	check_namespace(original, true);
	assert(unshare(CLONE_NEWNET) == 0);
	int isolated = route_socket();
	check_namespace(isolated, false);
	// Existing sockets retain their original namespace after unshare.
	check_namespace(original, true);
	close(isolated);
	close(original);
	puts("netlink route socket namespace regression passed.");
	return 0;
}
