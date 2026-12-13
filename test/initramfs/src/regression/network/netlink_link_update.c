// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <limits.h>
#include <linux/netlink.h>
#include <linux/rtnetlink.h>
#include <net/if.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

/* Public ABI regression for ip link set: no data-plane traffic or down/up
 * cycling. Loopback must already be up; updates request the same state. */
static int exchange(unsigned short type, unsigned short modifiers,
		    unsigned int index, unsigned int header_pid, int want_error)
{
	int fd = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
	assert(fd >= 0);
	struct sockaddr_nl local = { .nl_family = AF_NETLINK };
	assert(bind(fd, (struct sockaddr *)&local, sizeof(local)) == 0);
	socklen_t length = sizeof(local);
	assert(getsockname(fd, (struct sockaddr *)&local, &length) == 0);
	struct {
		struct nlmsghdr header;
		struct ifinfomsg body;
	} request = {
		.header = { .nlmsg_len = sizeof(request),
			    .nlmsg_type = type,
			    .nlmsg_flags = NLM_F_REQUEST | NLM_F_ACK |
					   modifiers,
			    .nlmsg_seq = 700 + type,
			    .nlmsg_pid = header_pid },
		.body = { .ifi_family = AF_UNSPEC,
			  .ifi_index = index,
			  .ifi_flags = type == RTM_NEWLINK ? IFF_UP : 0,
			  .ifi_change = type == RTM_NEWLINK ? IFF_UP : 0 },
	};
	struct sockaddr_nl kernel = { .nl_family = AF_NETLINK };
	assert(sendto(fd, &request, sizeof(request), 0,
		      (struct sockaddr *)&kernel,
		      sizeof(kernel)) == sizeof(request));
	struct pollfd ready = { .fd = fd, .events = POLLIN };
	int ret = poll(&ready, 1, 1000);
	assert(ret >= 0);
	int valid = 0, error_code = INT_MAX;
	unsigned int reply_pid = 0;
	if (ret) {
		_Alignas(struct nlmsghdr) char buffer[4096];
		struct sockaddr_nl sender;
		length = sizeof(sender);
		int bytes = recvfrom(fd, buffer, sizeof(buffer), MSG_DONTWAIT,
				     (struct sockaddr *)&sender, &length);
		assert(bytes >= (int)NLMSG_LENGTH(sizeof(struct nlmsgerr)));
		struct nlmsghdr *h = (struct nlmsghdr *)buffer;
		struct nlmsgerr *error = NLMSG_DATA(h);
		error_code = error->error;
		reply_pid = h->nlmsg_pid;
		valid = NLMSG_OK(h, bytes) && h->nlmsg_type == NLMSG_ERROR &&
			h->nlmsg_len >= NLMSG_LENGTH(sizeof(*error)) &&
			h->nlmsg_seq == request.header.nlmsg_seq &&
			h->nlmsg_pid == local.nl_pid &&
			sender.nl_family == AF_NETLINK && sender.nl_pid == 0 &&
			error->error == want_error &&
			!memcmp(&error->msg, &request.header,
				sizeof(request.header));
	}
	assert(close(fd) == 0);
	printf("LINK_UPDATE_CASE type=%u request_pid=%u reply_pid=%u port=%u error=%d expected=%d passed=%d\n",
	       type, header_pid, reply_pid, local.nl_pid, error_code,
	       want_error, valid);
	return valid;
}

int main(void)
{
	assert(getuid() == 0);
	alarm(20);
	unsigned int index = if_nametoindex("lo");
	assert(index);
	int fd = socket(AF_INET, SOCK_DGRAM, 0);
	assert(fd >= 0);
	struct ifreq interface = { .ifr_name = "lo" };
	assert(ioctl(fd, SIOCGIFFLAGS, &interface) == 0);
	assert(interface.ifr_flags & IFF_UP);
	short before = interface.ifr_flags;
	int passed = 0;
	passed += exchange(RTM_NEWLINK, 0, index, 0, 0);
	passed += exchange(RTM_SETLINK, 0, index, 0, 0);
	passed += exchange(RTM_NEWLINK, 0, index, 123456, 0);
	passed += exchange(0x7fff, 0, index, 0, -EOPNOTSUPP);
	passed += exchange(0x7fff, 0, index, 123456, -EOPNOTSUPP);
	passed += exchange(RTM_NEWLINK, 0, INT_MAX, 0, -ENODEV);
	passed += exchange(RTM_NEWLINK, NLM_F_CREATE | NLM_F_EXCL, index, 0,
			   -EEXIST);
	fflush(stdout);
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		assert(setuid(65534) == 0);
		int denied = exchange(RTM_NEWLINK, 0, index, 0, -EPERM);
		denied += exchange(RTM_SETLINK, 0, index, 0, -EPERM);
		fflush(stdout);
		_exit(denied == 2 ? 0 : 1);
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	if (WIFEXITED(status) && WEXITSTATUS(status) == 0)
		passed += 2;
	assert(ioctl(fd, SIOCGIFFLAGS, &interface) == 0);
	assert(interface.ifr_flags == before);
	assert(close(fd) == 0);
	printf("LINK_UPDATE_%s cases=%d/9\n", passed == 9 ? "PASS" : "FAIL",
	       passed);
	return passed != 9;
}
