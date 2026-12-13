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
#include <sys/socket.h>
#include <unistd.h>

/* Linux netlink intro: a successful single query with NLM_F_ACK needs both
 * its data reply and a zero-error NLMSG_ERROR. All requests are read-only.
 * Use a bounded poll so a missing ACK reports failure instead of hanging. */
static int check_query(unsigned int index, unsigned short flags,
		       unsigned int sequence, int want_error)
{
	int fd = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
	assert(fd >= 0);
	struct sockaddr_nl local = { .nl_family = AF_NETLINK };
	assert(bind(fd, (struct sockaddr *)&local, sizeof(local)) == 0);
	socklen_t local_len = sizeof(local);
	assert(getsockname(fd, (struct sockaddr *)&local, &local_len) == 0);
	struct {
		struct nlmsghdr header;
		struct ifinfomsg body;
	} request = {
		.header = { .nlmsg_len = sizeof(request),
			    .nlmsg_type = RTM_GETLINK,
			    .nlmsg_flags = NLM_F_REQUEST | flags,
			    .nlmsg_seq = sequence,
			    .nlmsg_pid = local.nl_pid },
		.body = { .ifi_family = AF_UNSPEC, .ifi_index = index },
	};
	struct sockaddr_nl kernel = { .nl_family = AF_NETLINK };
	assert(sendto(fd, &request, sizeof(request), 0,
		      (struct sockaddr *)&kernel,
		      sizeof(kernel)) == sizeof(request));
	int data = 0, acks = 0, done = 0, valid = 1;
	/* There are at most a few replies for this test machine. */
	for (int batch = 0; batch < 8; batch++) {
		struct pollfd ready = { .fd = fd, .events = POLLIN };
		int ret = poll(&ready, 1, (data || acks || done) ? 100 : 1000);
		assert(ret >= 0);
		if (!ret)
			break;
		_Alignas(struct nlmsghdr) char buffer[16384];
		int length = recv(fd, buffer, sizeof(buffer), MSG_DONTWAIT);
		assert(length > 0);
		int remaining = length;
		for (struct nlmsghdr *h = (struct nlmsghdr *)buffer;
		     NLMSG_OK(h, remaining); h = NLMSG_NEXT(h, remaining)) {
			valid &= h->nlmsg_seq == sequence &&
				 h->nlmsg_pid == local.nl_pid;
			if (h->nlmsg_type == RTM_NEWLINK) {
				data++;
			} else if (h->nlmsg_type == NLMSG_ERROR) {
				if (h->nlmsg_len <
				    NLMSG_LENGTH(sizeof(struct nlmsgerr))) {
					valid = 0;
					continue;
				}
				struct nlmsgerr *error = NLMSG_DATA(h);
				valid &= error->error == want_error &&
					 error->msg.nlmsg_seq == sequence &&
					 error->msg.nlmsg_type == RTM_GETLINK;
				acks++;
			} else if (h->nlmsg_type == NLMSG_DONE) {
				valid &= (h->nlmsg_flags & NLM_F_MULTI) != 0 &&
					 h->nlmsg_len >=
						 NLMSG_LENGTH(sizeof(int)) &&
					 *(int *)NLMSG_DATA(h) == 0;
				done++;
			} else {
				valid = 0;
			}
		}
		valid &= remaining == 0;
	}
	assert(close(fd) == 0);
	if (want_error)
		valid &= data == 0 && acks == 1 && done == 0;
	else if ((flags & NLM_F_DUMP) == NLM_F_DUMP)
		valid &= data > 0 && acks == 0 && done == 1;
	else
		valid &= data == 1 && acks == !!(flags & NLM_F_ACK) &&
			 done == 0;
	printf("NETLINK_ACK_CASE seq=%u data=%d ack=%d done=%d passed=%d\n",
	       sequence, data, acks, done, valid);
	return valid;
}

int main(void)
{
	alarm(10);
	unsigned int index = if_nametoindex("lo");
	assert(index);
	int passed = 0;
	passed += check_query(index, NLM_F_ACK, 101, 0);
	passed += check_query(index, 0, 102, 0);
	passed += check_query(0, NLM_F_DUMP | NLM_F_ACK, 103, 0);
	passed += check_query(INT_MAX, NLM_F_ACK, 104, -ENODEV);
	passed += check_query(INT_MAX, 0, 105, -ENODEV);
	printf("NETLINK_ACK_%s cases=%d/5\n", passed == 5 ? "PASS" : "FAIL",
	       passed);
	return passed != 5;
}
