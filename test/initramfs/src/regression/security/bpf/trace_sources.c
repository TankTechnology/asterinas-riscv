// SPDX-License-Identifier: MPL-2.0

// Run in a private guest. To check a real BIO and IRQ, pass a directory
// on the guest's disposable block device as the only argument.
#define _GNU_SOURCE
#include <assert.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <arpa/inet.h>
#include <sys/ptrace.h>
#include <sys/wait.h>
#include <unistd.h>

#define BASE "/proc/trace/"
static const char *events[] = {
	"mm:page_fault_user", "ftrace:function", "security:capability_denied",
	"security:ptrace_attach", "block:block_rq_issue",
	"block:block_rq_complete", "irq:irq_handler_entry", "irq:irq_handler_exit",
	"net:net_poll", "security:alien_access_denied",
};

static char buf[256 * 1024];

static void snapshot(const char *file)
{
	int fd = open(file, O_RDONLY);
	assert(fd >= 0);
	size_t used = 0;
	while (used < sizeof(buf) - 1) {
		ssize_t n = read(fd, buf + used, sizeof(buf) - used - 1);
		assert(n >= 0);
		if (!n)
			break;
		used += n;
	}
	buf[used] = 0;
	close(fd);
}

static void enable(int i, const char *value)
{
	char path[128];
	snprintf(path, sizeof(path), BASE "events/%s/enable", events[i]);
	*strchr(path, ':') = '/';
	int fd = open(path, O_WRONLY);
	assert(fd >= 0);
	assert(write(fd, value, 1) == 1);
	close(fd);
}

static void wait_child(pid_t child)
{
	int status;
	assert(child > 0);
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

int main(int argc, char **argv)
{
	alarm(30);
	snapshot(BASE "available_events");
	for (unsigned i = 0; i < sizeof(events) / sizeof(events[0]); i++)
		assert(strstr(buf, events[i]));
	int count = argc == 2 ? 10 : 4;
	for (int i = 0; i < count; i++)
		enable(i, "1");

	volatile char *p = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
				MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	assert(p != MAP_FAILED);
	*p = 1;
	assert(munmap((void *)p, 4096) == 0);
	pid_t child = fork();
	if (!child) {
		assert(setuid(65534) == 0);
		assert(setpriority(PRIO_PROCESS, getppid(), -10) == -1);
		void *head;
		size_t size;
		assert(syscall(SYS_get_robust_list, getppid(), &head, &size) == -1);
		_exit(0);
	}
	wait_child(child);
	child = fork();
	if (!child) {
		assert(ptrace(PTRACE_TRACEME, 0, NULL, NULL) == 0);
		_exit(0);
	}
	wait_child(child);
	if (argc == 2) {
		// Exercise only the private QEMU user-mode gateway.
		struct sockaddr_in gateway = {
			.sin_family = AF_INET,
			.sin_port = htons(9),
			.sin_addr.s_addr = htonl(0x0a000202),
		};
		int udp = socket(AF_INET, SOCK_DGRAM, 0);
		assert(udp >= 0);
		assert(sendto(udp, "t", 1, 0, (void *)&gateway, sizeof(gateway)) == 1);
		close(udp);
		char path[256];
		assert(snprintf(path, sizeof(path), "%s/trace-XXXXXX", argv[1]) <
		       (int)sizeof(path));
		int fd = mkstemp(path);
		assert(fd >= 0);
		assert(write(fd, "trace", 5) == 5);
		assert(fsync(fd) == 0);
		assert(close(fd) == 0);
		assert(unlink(path) == 0);
	}

	for (int i = count - 1; i >= 0; i--)
		enable(i, "0");
	snapshot(BASE "trace");
	int missing = 0;
	for (int i = 0; i < count; i++) {
		int seen = strstr(buf, events[i]) != NULL;
		printf("TRACE_EVENT %s seen=%d\n", events[i], seen);
		missing += !seen;
	}
	assert(!missing);
	puts("TRACE_SOURCES_PASS");
}
