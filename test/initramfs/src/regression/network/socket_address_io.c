// SPDX-License-Identifier: MPL-2.0

// Regressions for sendto01/recvfrom01/recvmsg01 address handling: TCP ignores
// destination contents, but not copy faults; receive copyout and import differ.
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <netinet/in.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

enum group { SEND_ADDRESS, UDP_ZERO_ADDRESS, RECEIVE_ADDRESS, FD_PRECEDENCE };

static void make_pair(int type, int pair[2])
{
	int listener = socket(AF_INET, type, 0);
	assert(listener >= 0);
	struct sockaddr_in addr = { .sin_family = AF_INET,
				    .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
	assert(!bind(listener, (struct sockaddr *)&addr, sizeof(addr)));
	socklen_t size = sizeof(addr);
	assert(!getsockname(listener, (struct sockaddr *)&addr, &size));
	if (type == SOCK_STREAM)
		assert(!listen(listener, 1));
	pair[0] = socket(AF_INET, type, 0);
	assert(pair[0] >= 0);
	assert(!connect(pair[0], (struct sockaddr *)&addr, size));
	if (type == SOCK_STREAM) {
		pair[1] = accept(listener, NULL, NULL);
		assert(pair[1] >= 0 && !close(listener));
	} else {
		pair[1] = listener;
		size = sizeof(addr);
		assert(!getsockname(pair[0], (struct sockaddr *)&addr, &size));
		assert(!connect(pair[1], (struct sockaddr *)&addr, size));
	}
}

static ssize_t send_address(int fd, int api, void *addr, socklen_t size)
{
	struct iovec iov = { .iov_base = "x", .iov_len = 1 };
	struct mmsghdr msg = { .msg_hdr = { .msg_name = addr,
					    .msg_namelen = size,
					    .msg_iov = &iov,
					    .msg_iovlen = 1 } };
	int flags = MSG_NOSIGNAL | MSG_DONTWAIT;
	if (api == 0)
		return sendto(fd, "x", 1, flags, addr, size);
	if (api == 1)
		return sendmsg(fd, &msg.msg_hdr, flags);
	int ret = sendmmsg(fd, &msg, 1, flags);
	if (ret == 1)
		assert(msg.msg_len == 1);
	return ret;
}

static void check_delivery(int pair[2], int failed)
{
	char byte;
	if (failed)
		assert(send(pair[0], "v", 1, MSG_NOSIGNAL) == 1);
	assert(recv(pair[1], &byte, 1, 0) == 1 && byte == (failed ? 'v' : 'x'));
	assert(recv(pair[1], &byte, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);
}

static void check_send(int api, int variant)
{
	int pair[2];
	make_pair(SOCK_STREAM, pair);
	struct sockaddr_storage storage = { .ss_family = AF_UNSPEC };
	void *addr = &storage;
	socklen_t size = sizeof(struct sockaddr_in);
	int error = 0;
	long page_size = sysconf(_SC_PAGESIZE);
	assert(page_size > 128);
	char *mapping = mmap(NULL, page_size * 2, PROT_READ | PROT_WRITE,
			     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	assert(mapping != MAP_FAILED);
	assert(!mprotect(mapping + page_size, page_size, PROT_NONE));
	switch (variant) {
	case 0:
		break; // AF_UNSPEC is ignored by connected TCP.
	case 1:
		storage.ss_family = 0x7fff;
		break;
	case 2:
		size = 1;
		break;
	case 3:
		addr = (void *)-1;
		size = 0;
		break;
	case 4:
		size = 129;
		error = api == 0 ? EINVAL : 0;
		break;
	case 5:
		size = (socklen_t)-1;
		error = EINVAL;
		break;
	case 6:
		addr = NULL;
		size = (socklen_t)-1;
		break;
	case 7:
		addr = (void *)-1;
		error = EFAULT;
		break;
	case 8:
		addr = mapping + page_size - 1;
		size = 2;
		error = EFAULT;
		break;
	case 9:
		addr = mapping + page_size - 128;
		size = 129;
		error = api == 0 ? EINVAL : 0;
		break;
	default:
		assert(0);
	}
	ssize_t ret = send_address(pair[0], api, addr, size);
	int saved_errno = errno;
	printf("SOCKET_ADDRESS_SEND api=%d variant=%d ret=%zd errno=%d expected=%d\n",
	       api, variant, ret, saved_errno, error);
	assert(error ? ret == -1 && saved_errno == error : ret == 1);
	check_delivery(pair, error != 0);
	assert(!munmap(mapping, page_size * 2));
	assert(!close(pair[0]) && !close(pair[1]));
}

static void udp_zero_address(int api)
{
	int pair[2];
	make_pair(SOCK_DGRAM, pair);
	ssize_t ret = send_address(pair[0], api, (void *)-1, 0);
	assert(api == 0 ? ret == -1 && errno == EINVAL : ret == 1);
	check_delivery(pair, api == 0);
	assert(!close(pair[0]) && !close(pair[1]));
}

static void check_receive(int variant)
{
	int pair[2];
	make_pair(SOCK_STREAM, pair);
	int eof = variant == 1 || variant == 3;
	int empty = variant == 6;
	if (eof)
		assert(!shutdown(pair[1], SHUT_WR));
	else if (!empty)
		assert(send(pair[1], "c", 1, MSG_NOSIGNAL) == 1);
	char byte = '#';
	struct sockaddr_storage addr;
	memset(&addr, 0xaa, sizeof(addr));
	socklen_t size = (socklen_t)-1;
	struct iovec iov = { .iov_base = &byte, .iov_len = 1 };
	struct msghdr msg = { .msg_name = &addr,
			      .msg_namelen = size,
			      .msg_iov = &iov,
			      .msg_iovlen = 1 };
	ssize_t ret;
	int error = EINVAL, preserved = 0;
	switch (variant) {
	case 0: // recvfrom copies the payload before rejecting the output length.
	case 1:
		ret = recvfrom(pair[0], &byte, 1, MSG_DONTWAIT,
			       (struct sockaddr *)&addr, &size);
		break;
	case 2: // recvmsg rejects the header before touching the payload.
	case 3:
		ret = recvmsg(pair[0], &msg, MSG_DONTWAIT);
		preserved = 1;
		break;
	case 4:
		ret = recvfrom(pair[0], &byte, 1, MSG_DONTWAIT, NULL,
			       (socklen_t *)-1);
		error = 0;
		break;
	case 5:
		msg.msg_name = NULL;
		ret = recvmsg(pair[0], &msg, MSG_DONTWAIT);
		assert(msg.msg_namelen == (socklen_t)-1);
		error = 0;
		break;
	case 6: // No successful receive means no output-length access at all.
		ret = recvfrom(pair[0], &byte, 1, MSG_DONTWAIT,
			       (struct sockaddr *)&addr, &size);
		error = EAGAIN;
		break;
	case 7:
		ret = recvfrom(pair[0], &byte, 1, MSG_DONTWAIT,
			       (struct sockaddr *)&addr, (socklen_t *)-1);
		error = EFAULT;
		break;
	case 8: // TCP has no output address, so it must not touch this pointer.
		size = sizeof(addr);
		ret = recvfrom(pair[0], &byte, 1, MSG_DONTWAIT,
			       (struct sockaddr *)-1, &size);
		assert(size == 0);
		error = 0;
		break;
	case 9:
		msg.msg_name = (void *)-1;
		msg.msg_namelen = sizeof(addr);
		ret = recvmsg(pair[0], &msg, MSG_DONTWAIT);
		assert(msg.msg_namelen == 0);
		error = 0;
		break;
	case 10:
		msg.msg_iov = (void *)-1;
		ret = recvmsg(pair[0], &msg, MSG_DONTWAIT);
		preserved = 1;
		break;
	case 11:
		size = 0;
		ret = recvfrom(pair[0], &byte, 1, MSG_DONTWAIT,
			       (struct sockaddr *)&addr, &size);
		assert(size == 0);
		error = 0;
		break;
	default:
		assert(0);
		ret = -1;
	}
	int saved_errno = errno;
	printf("SOCKET_ADDRESS_RECEIVE variant=%d ret=%zd errno=%d expected=%d\n",
	       variant, ret, saved_errno, error);
	assert(error ? ret == -1 && saved_errno == error : ret == 1);
	assert(byte == (eof || empty || preserved ? '#' : 'c'));
	if (preserved && !eof)
		assert(recv(pair[0], &byte, 1, MSG_DONTWAIT) == 1 &&
		       byte == 'c');
	ssize_t remaining = recv(pair[0], &byte, 1, MSG_DONTWAIT);
	assert(eof ? remaining == 0 : remaining == -1 && errno == EAGAIN);
	assert(!close(pair[0]) && !close(pair[1]));
}

static void fd_precedence(int api)
{
	ssize_t ret;
	if (api == 0)
		ret = sendto(-1, "x", 1, MSG_NOSIGNAL, (void *)-1, 1);
	else if (api == 1)
		ret = sendmsg(-1, (void *)-1, MSG_NOSIGNAL);
	else
		ret = recvmsg(-1, (void *)-1, MSG_DONTWAIT);
	assert(ret == -1 && errno == EBADF);
}

static int run(enum group group, int api, int variant)
{
	fflush(NULL);
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		alarm(3);
		switch (group) {
		case SEND_ADDRESS:
			check_send(api, variant);
			break;
		case UDP_ZERO_ADDRESS:
			udp_zero_address(api);
			break;
		case RECEIVE_ADDRESS:
			check_receive(variant);
			break;
		case FD_PRECEDENCE:
			fd_precedence(api);
			break;
		}
		fflush(NULL);
		_exit(0);
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	int passed = WIFEXITED(status) && !WEXITSTATUS(status);
	printf("SOCKET_ADDRESS_CASE group=%d api=%d variant=%d status=%d passed=%d\n",
	       group, api, variant, status, passed);
	return passed;
}

int main(void)
{
	int passed = 0, total = 0;
	for (int api = 0; api < 3; api++) {
		for (int variant = 0; variant < 10; variant++) {
			passed += run(SEND_ADDRESS, api, variant);
			total++;
		}
		passed += run(UDP_ZERO_ADDRESS, api, 0);
		passed += run(FD_PRECEDENCE, api, 0);
		total += 2;
	}
	for (int variant = 0; variant < 12; variant++) {
		passed += run(RECEIVE_ADDRESS, 0, variant);
		total++;
	}
	printf("SOCKET_ADDRESS_%s cases=%d/%d\n",
	       passed == total ? "PASS" : "FAIL", passed, total);
	return passed != total;
}
