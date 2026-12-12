// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE

#include <sys/socket.h>
#include <unistd.h>

#include "../common/test.h"

FN_TEST(recvmmsg_batch)
{
	int pair[2];
	char data[2][3] = { 0 };
	struct iovec iov[] = { { data[0], 3 }, { data[1], 3 } };
	struct mmsghdr msgs[] = {
		{ .msg_hdr = { .msg_iov = &iov[0], .msg_iovlen = 1 } },
		{ .msg_hdr = { .msg_iov = &iov[1], .msg_iovlen = 1 } },
	};

	TEST_SUCC(socketpair(AF_UNIX, SOCK_DGRAM, 0, pair));
	TEST_ERRNO(recvmmsg(pair[1], msgs, 2, MSG_DONTWAIT, NULL), EAGAIN);
	TEST_RES(send(pair[0], "a", 1, 0), _ret == 1);
	TEST_RES(send(pair[0], "bcde", 4, 0), _ret == 4);
	TEST_RES(recvmmsg(pair[1], msgs, 2, MSG_DONTWAIT, NULL),
		 _ret == 2 && msgs[0].msg_len == 1 && data[0][0] == 'a' &&
			 msgs[1].msg_len == 3 && !memcmp(data[1], "bcd", 3) &&
			 (msgs[1].msg_hdr.msg_flags & MSG_TRUNC));

	/* WAITFORONE must stop when the first packet drains the queue. */
	TEST_RES(send(pair[0], "z", 1, 0), _ret == 1);
	alarm(5);
	TEST_RES(recvmmsg(pair[1], msgs, 2, MSG_WAITFORONE, NULL),
		 _ret == 1 && data[0][0] == 'z');
	alarm(0);

	/* A zero timeout stops the batch after one successful receive. */
	struct timespec timeout = { 0 };
	TEST_RES(send(pair[0], "x", 1, 0), _ret == 1);
	TEST_RES(send(pair[0], "y", 1, 0), _ret == 1);
	TEST_RES(recvmmsg(pair[1], msgs, 2, MSG_DONTWAIT, &timeout),
		 _ret == 1 && data[0][0] == 'x');
	TEST_RES(recvmmsg(pair[1], msgs, 2, MSG_DONTWAIT, NULL),
		 _ret == 1 && data[0][0] == 'y');
	timeout.tv_nsec = 1000000000;
	TEST_ERRNO(recvmmsg(pair[1], msgs, 2, MSG_DONTWAIT, &timeout), EINVAL);
	TEST_SUCC(close(pair[0]));
	TEST_SUCC(close(pair[1]));
}
END_TEST()
