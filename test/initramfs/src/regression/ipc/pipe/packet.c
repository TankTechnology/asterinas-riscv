// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

static char data[32 * PIPE_BUF + 7], out[sizeof(data)];

static void expect_pending(int fd, int bytes)
{
	int actual = -1;
	assert(ioctl(fd, FIONREAD, &actual) == 0 && actual == bytes);
}

static void close_pair(int fd[2])
{
	assert(close(fd[1]) == 0);
	assert(read(fd[0], out, sizeof(out)) == 0);
	assert(close(fd[0]) == 0);
}

static void packet_boundaries(void)
{
	int fd[2];
	assert(pipe2(fd, O_DIRECT | O_NONBLOCK) == 0);
	assert((fcntl(fd[0], F_GETFL) & O_DIRECT) == 0);
	assert((fcntl(fd[1], F_GETFL) & O_DIRECT) != 0);
	struct iovec input[] = {{ "abc", 3 }, { NULL, 0 }, { "def", 3 }};
	assert(writev(fd[1], input, 3) == 6);
	assert(write(fd[1], "next", 4) == 4);
	expect_pending(fd[0], 10);
	assert(read(fd[0], out, 0) == 0);
	assert(write(fd[1], "", 0) == 0);
	struct iovec output[] = {{ out, 2 }, { out + 2, 2 }};
	assert(readv(fd[0], output, 2) == 4);
	assert(memcmp(out, "abcd", 4) == 0);
	expect_pending(fd[0], 4);
	assert(read(fd[0], out, sizeof(out)) == 4);
	assert(memcmp(out, "next", 4) == 0);
	assert(read(fd[0], out, 1) == -1 && errno == EAGAIN);
	close_pair(fd);
}

static void capacity_and_poll(void)
{
	int fd[2];
	assert(pipe2(fd, O_DIRECT | O_NONBLOCK) == 0);

	int packets = 0;
	while (write(fd[1], "p", 1) == 1)
		packets++;
	assert(errno == EAGAIN && packets > 0);
	expect_pending(fd[0], packets);

	struct pollfd writable = { .fd = fd[1], .events = POLLOUT };
	assert(poll(&writable, 1, 0) == 0);
	assert(read(fd[0], out, sizeof(out)) == 1 && out[0] == 'p');
	assert(poll(&writable, 1, 0) == 1 && (writable.revents & POLLOUT));
	assert(write(fd[1], "last", 4) == 4);

	for (int i = 1; i < packets; i++)
		assert(read(fd[0], out, sizeof(out)) == 1 && out[0] == 'p');
	assert(read(fd[0], out, sizeof(out)) == 4);
	assert(memcmp(out, "last", 4) == 0);
	close_pair(fd);
}

static void capacity_and_resize(void)
{
	int fd[2];
	assert(pipe2(fd, O_DIRECT | O_NONBLOCK) == 0);
	assert(fcntl(fd[1], F_SETPIPE_SZ, 2 * PIPE_BUF) == 2 * PIPE_BUF);
	assert(write(fd[1], data, sizeof(data)) == 2 * PIPE_BUF);
	assert(read(fd[0], out, sizeof(out)) == PIPE_BUF);
	assert(memcmp(out, data, PIPE_BUF) == 0);
	assert(write(fd[1], "tail", 4) == 4);
	assert(fcntl(fd[1], F_SETPIPE_SZ, PIPE_BUF) == -1 && errno == EBUSY);
	assert(write(fd[1], "full", 4) == -1 && errno == EAGAIN);
	expect_pending(fd[0], PIPE_BUF + 4);
	assert(read(fd[0], out, sizeof(out)) == PIPE_BUF);
	assert(memcmp(out, data + PIPE_BUF, PIPE_BUF) == 0);
	assert(fcntl(fd[0], F_SETPIPE_SZ, PIPE_BUF) == PIPE_BUF);
	struct pollfd p = { .fd = fd[1], .events = POLLOUT };
	assert(poll(&p, 1, 0) == 0);
	assert(read(fd[0], out, sizeof(out)) == 4 && memcmp(out, "tail", 4) == 0);
	assert(poll(&p, 1, 0) == 1 && (p.revents & POLLOUT));
	close_pair(fd);
}

static void change_mode(void)
{
	int fd[2];
	assert(pipe2(fd, O_DIRECT | O_NONBLOCK) == 0);
	int alias = dup(fd[1]);
	assert(alias >= 0);
	assert(write(fd[1], "packet", 6) == 6);
	int flags = fcntl(alias, F_GETFL);
	assert(fcntl(alias, F_SETFL, flags & ~O_DIRECT) == 0);
	assert((fcntl(fd[1], F_GETFL) & O_DIRECT) == 0);
	assert(write(fd[1], "ab", 2) == 2);
	assert(write(alias, "c", 1) == 1);
	assert(read(fd[0], out, 1) == 1 && out[0] == 'p');
	assert(read(fd[0], out, 2) == 2 && memcmp(out, "ab", 2) == 0);
	assert(read(fd[0], out, sizeof(out)) == 1 && out[0] == 'c');
	assert(fcntl(alias, F_SETFL, flags) == 0);
	assert(write(fd[1], "x", 1) == 1 && write(alias, "y", 1) == 1);
	assert(read(fd[0], out, sizeof(out)) == 1 && out[0] == 'x');
	assert(read(fd[0], out, sizeof(out)) == 1 && out[0] == 'y');
	assert(close(alias) == 0);
	close_pair(fd);
}

static void blocking_large_write(void)
{
	int fd[2], status;
	assert(pipe2(fd, O_DIRECT) == 0);
	assert(fcntl(fd[1], F_SETPIPE_SZ, PIPE_BUF) == PIPE_BUF);
	pid_t writer = fork();
	assert(writer >= 0);
	if (writer == 0) {
		assert(close(fd[0]) == 0);
		assert(write(fd[1], data, sizeof(data)) == sizeof(data));
		_exit(0);
	}
	assert(close(fd[1]) == 0);
	for (size_t offset = 0; offset < sizeof(data);) {
		size_t len = sizeof(data) - offset;
		if (len > PIPE_BUF)
			len = PIPE_BUF;
		assert(read(fd[0], out, sizeof(out)) == (ssize_t)len);
		assert(memcmp(out, data + offset, len) == 0);
		offset += len;
	}
	assert(read(fd[0], out, sizeof(out)) == 0);
	assert(close(fd[0]) == 0);
	assert(waitpid(writer, &status, 0) == writer);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

int main(void)
{
	alarm(15);
	for (size_t i = 0; i < sizeof(data); i++)
		data[i] = i % 251;
	packet_boundaries();
	capacity_and_poll();
	capacity_and_resize();
	change_mode();
	blocking_large_write();
	puts("PACKET_PIPE_PASS boundaries capacity resize flags blocking");
	return 0;
}
