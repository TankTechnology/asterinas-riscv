// SPDX-License-Identifier: MPL-2.0
// Only set flags on a private loopback, never on a host interface.
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <net/if.h>
#include <netinet/in.h>
#include <poll.h>
#include <sched.h>
#include <stdio.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

static short flags(int fd)
{
	struct ifreq ifr = { .ifr_name = "lo" };
	assert(ioctl(fd, SIOCGIFFLAGS, &ifr) == 0);
	assert(ifr.ifr_flags & IFF_LOOPBACK);
	return ifr.ifr_flags;
}

static void check_route(int assigned, int up)
{
	struct sockaddr_in local = { .sin_family = AF_INET,
				     .sin_port = htons(12345),
				     .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
	int fd = socket(AF_INET, SOCK_DGRAM, 0);
	assert(fd >= 0);
	struct ifreq ifr = { .ifr_name = "lo" };
	int ret = ioctl(fd, SIOCGIFADDR, &ifr);
	if (assigned) {
		assert(ret == 0);
		struct sockaddr_in *addr = (struct sockaddr_in *)&ifr.ifr_addr;
		assert(addr->sin_addr.s_addr == local.sin_addr.s_addr);
	} else {
		assert(ret == -1 && errno == EADDRNOTAVAIL);
	}

	int receiver = socket(AF_INET, SOCK_DGRAM, 0);
	assert(receiver >= 0);
	struct sockaddr_in any = local;
	any.sin_addr.s_addr = INADDR_ANY;
	assert(bind(receiver, (struct sockaddr *)&any, sizeof(any)) == 0);
	ret = connect(fd, (struct sockaddr *)&local, sizeof(local));
	if (assigned) {
		assert(ret == 0);
		assert(write(fd, "x", 1) == 1);
		struct pollfd wait = { .fd = receiver, .events = POLLIN };
		assert(poll(&wait, 1, 150) == up);
		if (up) {
			char c;
			assert(read(receiver, &c, 1) == 1 && c == 'x');
		}
	} else {
		assert(ret == -1 && errno == ENETUNREACH);
	}
	assert(close(receiver) == 0);
	assert(close(fd) == 0);
}

int main(void)
{
	int parent = socket(AF_INET, SOCK_DGRAM, 0);
	assert(parent >= 0);
	short original = flags(parent);
	assert(unshare(CLONE_NEWNET) == 0);
	int fd = socket(AF_INET, SOCK_DGRAM, 0);
	assert(fd >= 0);
	short down = flags(fd);
	assert(!(down & IFF_UP));
	check_route(0, 0);

	struct ifreq ifr = { .ifr_name = "lo", .ifr_flags = IFF_UP };
	assert(ioctl(fd, SIOCSIFFLAGS, &ifr) == 0);
	short up = flags(fd);
	check_route(1, 1);
	assert((up & (IFF_UP | IFF_RUNNING)) == (IFF_UP | IFF_RUNNING));
	assert(flags(parent) == original);

	ifr.ifr_flags = 0;
	pid_t pid = fork();
	assert(pid >= 0);
	if (!pid) {
		assert(setgid(65534) == 0 && setuid(65534) == 0);
		assert(ioctl(fd, SIOCSIFFLAGS, &ifr) == -1 && errno == EPERM);
		_exit(0);
	}
	int status;
	assert(waitpid(pid, &status, 0) == pid);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
	assert(flags(fd) == up);
	assert(ioctl(fd, SIOCSIFFLAGS, &ifr) == 0);
	assert(!(flags(fd) & (IFF_UP | IFF_RUNNING)));
	check_route(1, 0);
	assert(flags(parent) == original);

	struct ifreq missing = { .ifr_name = "missing0" };
	assert(ioctl(fd, SIOCSIFFLAGS, &missing) == -1 && errno == ENODEV);
	assert(ioctl(fd, SIOCSIFFLAGS, (void *)1) == -1 && errno == EFAULT);
	assert(close(fd) == 0 && close(parent) == 0);
	puts("IF_FLAGS_PASS loopback=up,down inherited=unchanged unprivileged=EPERM udp=0,1,0");
	return 0;
}
