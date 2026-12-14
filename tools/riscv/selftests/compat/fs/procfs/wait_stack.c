// SPDX-License-Identifier: MPL-2.0
// Run as root, both with and without asterinas.stack_capture=1.
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static void wait_ok(pid_t child)
{
	int status;
	assert(child > 0 && waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

int main(void)
{
	char text[8192], path[128];
	int cmd = open("/proc/cmdline", O_RDONLY);
	assert(cmd >= 0);
	ssize_t n = read(cmd, text, sizeof(text) - 1);
	assert(n > 0 && close(cmd) == 0);
	text[n] = 0;
	int enabled = strstr(text, "asterinas.stack_capture=1") != NULL;
	int pipefd[2];
	assert(pipe(pipefd) == 0);
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		assert(close(pipefd[1]) == 0);
		char byte;
		assert(read(pipefd[0], &byte, 1) == 1 && byte == 'a');
		_exit(0);
	}
	assert(close(pipefd[0]) == 0);
	snprintf(path, sizeof(path), "/proc/%d/task/%d/stack", child, child);
	int fd = open(path, O_RDONLY);
	assert(fd >= 0);
	pid_t reader = fork();
	if (!reader) {
		assert(setuid(1001) == 0);
		assert(pread(fd, text, sizeof(text), 0) == -1);
		assert(errno == EPERM || errno == EACCES);
		_exit(0);
	}
	wait_ok(reader);
	if (enabled) {
		for (int i = 0; i < 200; i++) {
			n = pread(fd, text, sizeof(text) - 1, 0);
			assert(n >= 0);
			if (n > 0)
				break;
			usleep(10000);
		}
		assert(n > 0);
		text[n] = 0;
		assert(!strncmp(text, "[<0>] ", 6));
		assert(strstr(text, "+0x") && !strstr(text, "0xffffff"));
		printf("WAIT_FRAMES %s", text);
		char part[9];
		assert(pread(fd, part, sizeof(part), 3) == sizeof(part));
		assert(!memcmp(part, text + 3, sizeof(part)));
	} else {
		assert(pread(fd, text, sizeof(text), 0) == -1 && errno == EOPNOTSUPP);
	}
	assert(write(pipefd[1], "a", 1) == 1);
	wait_ok(child);
	assert(pread(fd, text, sizeof(text), 0) == 0);
	assert(close(fd) == 0 && close(pipefd[1]) == 0);
	printf("WAIT_STACK_OK enabled=%d\n", enabled);
}
