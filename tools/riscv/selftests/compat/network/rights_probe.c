// SPDX-License-Identifier: MPL-2.0
// Check both collection and survival of queued UNIX rights.
#define _GNU_SOURCE
#include <assert.h>
#include <fcntl.h>
#include <poll.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

static void send_pair(int fd, int writer, int receiver)
{
	int files[] = {writer, receiver};
	size_t size = receiver < 0 ? sizeof(int) : sizeof(files);
	char data = 'x';
	struct iovec iov = { &data, 1 };
	char control[CMSG_SPACE(sizeof(files))] = {};
	struct msghdr msg = {
		.msg_iov = &iov, .msg_iovlen = 1,
		.msg_control = control, .msg_controllen = CMSG_SPACE(size)
	};
	struct cmsghdr *cm = CMSG_FIRSTHDR(&msg);
	cm->cmsg_level = SOL_SOCKET;
	cm->cmsg_type = SCM_RIGHTS;
	cm->cmsg_len = CMSG_LEN(size);
	memcpy(CMSG_DATA(cm), files, size);
	assert(sendmsg(fd, &msg, MSG_DONTWAIT | MSG_NOSIGNAL) == 1);
}

static int observe(int type, int cycle, int crossed)
{
	int p[2], x[2], y[2];
	assert(!pipe2(p, O_CLOEXEC | O_NONBLOCK));
	assert(!socketpair(AF_UNIX, type | SOCK_CLOEXEC, 0, x));
	if (crossed) {
		assert(!socketpair(AF_UNIX, type | SOCK_CLOEXEC, 0, y));
		send_pair(x[0], p[1], y[1]);
		send_pair(y[0], p[1], x[1]);
	} else {
		send_pair(x[0], p[1], cycle ? x[1] : -1);
	}
	assert(!close(p[1]));
	struct pollfd item = {p[0], POLLIN, 0};
	assert(!poll(&item, 1, 0));
	assert(!close(x[0]));
	assert(!close(x[1]));
	if (crossed) {
		assert(!close(y[0]));
		assert(!close(y[1]));
	}
	int ready = poll(&item, 1, 1500);
	assert(ready >= 0);
	char byte;
	int eof = ready && (item.revents & POLLHUP) && !read(p[0], &byte, 1);
	printf("UNREAD type=%d cycle=%d crossed=%d eof=%d\n",type,cycle,crossed,eof);
	assert(!close(p[0]));
	return eof;
}

static int receive_pair(int fd, int flags)
{
	int files[2];
	char control[CMSG_SPACE(sizeof(files))] = {};
	char byte;
	struct iovec iov = { &byte, 1 };
	struct msghdr msg = {
		.msg_iov = &iov, .msg_iovlen = 1,
		.msg_control = control, .msg_controllen = sizeof(control)
	};
	assert(recvmsg(fd, &msg, flags | MSG_DONTWAIT) == 1 && byte == 'x');
	struct cmsghdr *cm = CMSG_FIRSTHDR(&msg);
	assert(cm && cm->cmsg_level == SOL_SOCKET && cm->cmsg_type == SCM_RIGHTS);
	assert(cm->cmsg_len == CMSG_LEN(sizeof(files)));
	memcpy(files, CMSG_DATA(cm), sizeof(files));
	assert(write(files[0], "a", 1) == 1);
	assert(!close(files[0]));
	return files[1];
}

static void expect_eof(int reader)
{
	struct pollfd item = { reader, POLLIN, 0 };
	char byte;
	assert(poll(&item, 1, 1500) == 1 && (item.revents & POLLHUP));
	assert(!read(reader, &byte, 1));
	assert(!close(reader));
}

// A duplicate held by a different process roots both sides. After a peek,
// the returned socket must keep the graph readable even without the duplicate.
static void live(int type)
{
	int p[2], x[2], y[2], status;
	assert(!pipe2(p, O_CLOEXEC | O_NONBLOCK));
	assert(!socketpair(AF_UNIX, type | SOCK_CLOEXEC, 0, x));
	assert(!socketpair(AF_UNIX, type | SOCK_CLOEXEC, 0, y));
	send_pair(x[0], p[1], y[1]);
	send_pair(y[0], p[1], x[1]);
	int root = dup(x[1]);
	assert(root >= 0);
	assert(!close(x[0]) && !close(x[1]) && !close(y[0]) && !close(y[1]));
	assert(!close(p[1]));
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		struct pollfd item = { p[0], POLLIN, 0 };
		assert(!poll(&item, 1, 450));
		int second = receive_pair(root, MSG_PEEK);
		assert(!close(root));
		assert(!poll(NULL, 0, 350));
		int first = receive_pair(second, 0);
		assert(!close(second));
		assert(!close(receive_pair(first, 0)));
		assert(!close(first));
		_exit(0);
	}
	assert(!close(root));
	assert(waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status));
	char bytes[3];
	assert(read(p[0], bytes, sizeof(bytes)) == 3 && !memcmp(bytes, "aaa", 3));
	expect_eof(p[0]);
	printf("LIVE type=%d fork=1 peek=1 recv=2\n", type);
}

// Two queued references to the same socket must both count as internal.
static void exec_close(int type)
{
	int p[2], x[2], gate[2], ready[2], status;
	assert(!pipe(gate) && !pipe(ready));
	assert(!pipe2(p, O_CLOEXEC | O_NONBLOCK));
	assert(!socketpair(AF_UNIX, type | SOCK_CLOEXEC, 0, x));
	send_pair(x[0], p[1], x[1]);
	send_pair(x[0], p[1], x[1]);
	assert(!close(p[1]));
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		assert(!close(gate[1]) && !close(ready[0]));
		assert(dup2(ready[1], STDOUT_FILENO) == STDOUT_FILENO);
		assert(dup2(gate[0], STDIN_FILENO) == STDIN_FILENO);
		execl("/bin/sh", "sh", "-c", "echo r && read word && test x$word = xok", (char *)NULL);
		_exit(127);
	}
	assert(!close(x[1]) && !close(gate[0]) && !close(ready[1]));
	// Wait for exec before dropping the peer. Linux may defer collection
	// until the next UNIX socket release.
	char byte;
	assert(read(ready[0], &byte, 1) == 1 && byte == 'r');
	assert(!close(ready[0]) && !close(x[0]));
	expect_eof(p[0]);
	assert(waitpid(child, &status, WNOHANG) == 0);
	assert(write(gate[1], "ok\n", 3) == 3 && !close(gate[1]));
	assert(waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status));
	printf("EXEC_CLOSE type=%d queued=2\n", type);
}

static void pending(int type, int consume)
{
	struct sockaddr_un addr = { .sun_family = AF_UNIX };
	int len = snprintf(addr.sun_path + 1, sizeof(addr.sun_path) - 1,
			   "rights-%d-%d-%d", getpid(), type, consume);
	socklen_t size = offsetof(struct sockaddr_un, sun_path) + 1 + len;
	int server = socket(AF_UNIX, type, 0), client = socket(AF_UNIX, type, 0);
	int p[2];
	assert(!pipe2(p, O_CLOEXEC | O_NONBLOCK));
	assert(!bind(server, (void *)&addr, size) && !listen(server, 1));
	assert(!connect(client, (void *)&addr, size));
	send_pair(client, p[1], server);
	assert(!close(p[1]));
	if (consume) {
		struct pollfd item = { p[0], POLLIN, 0 };
		assert(!poll(&item, 1, 400));
		int accepted = accept(server, NULL, NULL);
		assert(accepted >= 0 && !close(server));
		assert(!poll(&item, 1, 400));
		int copy = receive_pair(accepted, 0);
		assert(!close(copy) && !close(accepted));
		char byte;
		assert(read(p[0], &byte, 1) == 1 && byte == 'a');
	} else {
		assert(!close(server));
	}
	assert(!close(client));
	expect_eof(p[0]);
	printf("PENDING type=%d accepted=%d\n", type, consume);
}

int main(void)
{
	const int kinds[] = {SOCK_STREAM, SOCK_DGRAM, SOCK_SEQPACKET};
	int controls = 0, released = 0;
	for (unsigned i = 0; i < 3; i++) {
		controls += observe(kinds[i], 0, 0);
		released += observe(kinds[i], 1, 0);
		released += observe(kinds[i], 1, 1);
		live(kinds[i]);
		exec_close(kinds[i]);
		if (kinds[i] != SOCK_DGRAM) {
			pending(kinds[i], 0);
			pending(kinds[i], 1);
		}
	}
	printf("UNREAD_TOTAL controls=%d/3 cycles=%d/6\n",controls,released);
	return controls == 3 && released == 6 ? 0 : 1;
}
