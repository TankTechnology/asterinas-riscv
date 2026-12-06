// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <linux/capability.h>
#include <linux/netlink.h>
#include <linux/rtnetlink.h>
#include <net/if.h>
#include <stdio.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>

static void set_net_admin(const struct __user_cap_header_struct *h,
			  struct __user_cap_data_struct data[2], int enable)
{
	unsigned int mask = 1U << (CAP_NET_ADMIN % 32);
	if (enable)
		data[CAP_NET_ADMIN / 32].effective |= mask;
	else
		data[CAP_NET_ADMIN / 32].effective &= ~mask;
	assert(syscall(SYS_capset, h, data) == 0);
}

/* Both update types name the existing loopback and request no flag changes. */
static void request(int fd, unsigned short type, unsigned int index, int want)
{
	static unsigned int seq;
	struct {
		struct nlmsghdr hdr;
		struct ifinfomsg msg;
	} req = {
		.hdr = { .nlmsg_len = NLMSG_LENGTH(sizeof(struct ifinfomsg)),
			 .nlmsg_type = type,
			 .nlmsg_flags = NLM_F_REQUEST |
					(type == RTM_GETLINK ? 0 : NLM_F_ACK),
			 .nlmsg_seq = ++seq },
		.msg = { .ifi_family = AF_UNSPEC, .ifi_index = index },
	};
	struct sockaddr_nl kernel = { .nl_family = AF_NETLINK };
	assert(sendto(fd, &req, req.hdr.nlmsg_len, 0, (struct sockaddr *)&kernel,
		      sizeof(kernel)) == req.hdr.nlmsg_len);
	union {
		struct nlmsghdr hdr;
		char bytes[8192];
	} reply;
	ssize_t n = recv(fd, &reply, sizeof(reply), 0);
	assert(n >= (ssize_t)NLMSG_HDRLEN && NLMSG_OK(&reply.hdr, n));
	assert(reply.hdr.nlmsg_seq == seq);
	if (type == RTM_GETLINK) {
		assert(reply.hdr.nlmsg_type == RTM_NEWLINK);
		assert(reply.hdr.nlmsg_len >= NLMSG_LENGTH(sizeof(struct ifinfomsg)));
		struct ifinfomsg *link = NLMSG_DATA(&reply.hdr);
		assert(link->ifi_index == (int)index);
	} else {
		assert(reply.hdr.nlmsg_type == NLMSG_ERROR);
		assert(reply.hdr.nlmsg_len >= NLMSG_LENGTH(sizeof(struct nlmsgerr)));
		struct nlmsgerr *err = NLMSG_DATA(&reply.hdr);
		assert(err->error == -want && err->msg.nlmsg_seq == seq);
	}
	printf("NETLINK_OPENER_CASE type=%u want_errno=%d pass=1\n", type, want);
}

int main(void)
{
	alarm(15);
	unsigned int index = if_nametoindex("lo");
	assert(index != 0);
	struct __user_cap_header_struct h = { .version = _LINUX_CAPABILITY_VERSION_3 };
	struct __user_cap_data_struct data[2];
	assert(syscall(SYS_capget, &h, data) == 0);
	assert(data[CAP_NET_ADMIN / 32].effective & (1U << (CAP_NET_ADMIN % 32)));

	int privileged = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
	assert(privileged >= 0);
	set_net_admin(&h, data, 0);
	int ordinary = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
	assert(ordinary >= 0);
	request(privileged, RTM_SETLINK, index, EPERM);
	request(privileged, RTM_NEWLINK, index, EPERM);

	/* The ordinary fd is still unbound when the capability is restored. */
	set_net_admin(&h, data, 1);
	request(privileged, RTM_SETLINK, index, 0);
	request(ordinary, RTM_SETLINK, index, EPERM);
	request(ordinary, RTM_NEWLINK, index, EPERM);
	request(ordinary, RTM_GETLINK, index, 0);
	assert(close(ordinary) == 0 && close(privileged) == 0);
	puts("NETLINK_OPENER_PASS cases=6");
	return 0;
}
