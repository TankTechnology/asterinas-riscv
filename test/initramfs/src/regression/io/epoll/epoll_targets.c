// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/epoll.h>
#include <unistd.h>

static unsigned int failed;

static void check(const char *target, const char *operation, int actual,
                  int expected)
{
	printf("%s %s expected=%d actual=%d\n", target, operation, expected,
	       actual);
	if (actual != expected)
		failed++;
}

static int control(int epfd, int fd, int op)
{
	struct epoll_event event = { .events = EPOLLIN, .data.fd = fd };
	return epoll_ctl(epfd, op, fd, &event) == 0 ? 0 : errno;
}

static void check_target(int epfd, const char *name, int fd, int error)
{
	assert(fd >= 0);
	check(name, "add", control(epfd, fd, EPOLL_CTL_ADD), error);
	check(name, "modify", control(epfd, fd, EPOLL_CTL_MOD), error);
	check(name, "delete", control(epfd, fd, EPOLL_CTL_DEL), error);
}

static void check_path(int epfd, const char *path, int flags, int error)
{
	int fd = open(path, flags);
	check_target(epfd, path, fd, error);
	assert(close(fd) == 0);
}

int main(void)
{
	char path[] = "/tmp/epoll-target-XXXXXX";
	int file = mkstemp(path);
	int epfd = epoll_create1(EPOLL_CLOEXEC);
	assert(file >= 0 && epfd >= 0);
	struct pollfd ordinary = { .fd = file, .events = POLLIN | POLLOUT };
	check("ordinary file", "poll", poll(&ordinary, 1, 0), 1);
	check("ordinary file", "revents", ordinary.revents, POLLIN | POLLOUT);
	check_target(epfd, "ordinary file", file, EPERM);
	check_path(epfd, ".", O_DIRECTORY | O_RDONLY, EPERM);
	check_path(epfd, "/dev/null", O_RDWR, EPERM);
	check_path(epfd, "/proc/uptime", O_RDONLY, 0);
	check_path(epfd, "/proc/self/mountinfo", O_RDONLY, 0);
	check_path(epfd, path, O_PATH, EBADF);
	int pathfd = open(path, O_PATH);
	assert(pathfd >= 0);
	int duplicate = dup(pathfd);
	check_target(epfd, "duplicate O_PATH", duplicate, EBADF);
	assert(close(duplicate) == 0 && close(pathfd) == 0);
	int pipefd[2];
	assert(pipe(pipefd) == 0);
	check("pipe", "register", control(epfd, pipefd[0], EPOLL_CTL_ADD), 0);
	struct epoll_event event;
	check("empty pipe", "wait", epoll_wait(epfd, &event, 1, 0), 0);
	assert(write(pipefd[1], "x", 1) == 1);
	int ready = epoll_wait(epfd, &event, 1, 1000);
	check("written pipe", "wait", ready, 1);
	check("written pipe", "event", ready == 1 && event.data.fd == pipefd[0] &&
					       (event.events & EPOLLIN), 1);
	assert(close(pipefd[0]) == 0 && close(pipefd[1]) == 0);
	assert(close(epfd) == 0 && close(file) == 0 && unlink(path) == 0);
	return failed ? EXIT_FAILURE : EXIT_SUCCESS;
}
