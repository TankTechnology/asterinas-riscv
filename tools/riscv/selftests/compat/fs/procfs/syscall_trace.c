// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define TRACE "/proc/trace/"
#define ENTER TRACE "events/syscall/sys_enter/enable"
#define EXIT TRACE "events/syscall/sys_exit/enable"

static void set_switch(const char *path, const char *value)
{
	int fd = open(path, O_WRONLY | O_CLOEXEC);
	assert(fd >= 0);
	size_t size = strlen(value);
	assert(write(fd, value, size) == (ssize_t)size);
	assert(close(fd) == 0);
}

static char *read_snapshot(int fd, size_t chunk)
{
	const size_t limit = 1024 * 1024;
	char *buffer = malloc(limit);
	assert(buffer);
	size_t total = 0;
	while (total < limit - 1) {
		size_t available = limit - 1 - total;
		ssize_t count = read(fd, buffer + total,
				     chunk < available ? chunk : available);
		assert(count >= 0);
		if (count == 0)
			break;
		total += count;
	}
	assert(total < limit - 1);
	buffer[total] = '\0';
	return buffer;
}

static void check_unprivileged(int inherited)
{
	pid_t child = fork();
	assert(child >= 0);
	if (child == 0) {
		assert(setgid(65534) == 0 && setuid(65534) == 0);
		char byte;
		errno = 0;
		assert(pread(inherited, &byte, 1, 0) == -1 && errno == EPERM);
		errno = 0;
		assert(open(ENTER, O_WRONLY) == -1 &&
		       (errno == EACCES || errno == EPERM));
		_exit(0);
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

int main(void)
{
	set_switch(TRACE "tracing_on", "0\n");
	int empty = open(TRACE "trace", O_RDONLY);
	assert(empty >= 0);
    char *initial = read_snapshot(empty, 4096);
	set_switch(ENTER, "1\n");
	set_switch(EXIT, "1\n");
	set_switch(TRACE "tracing_on", "1\n");
	assert(syscall(SYS_getpid) == getpid());
	errno = 0;
	assert(syscall(SYS_close, -1) == -1 && errno == EBADF);
	int first = open(TRACE "trace", O_RDONLY);
	assert(first >= 0);

	char expected[128];
	snprintf(expected, sizeof(expected), "sys_enter: nr=%ld",
		 (long)SYS_getpid);
	char *original = read_snapshot(first, 17);
	assert(strstr(original, expected));
	snprintf(expected, sizeof(expected), "sys_exit: nr=%ld ret=-%d",
		 (long)SYS_close, EBADF);
	assert(strstr(original, expected));

	// Overflow one ring while the already opened file retains its contents.
	cpu_set_t pinned;
	int cpu = sched_getcpu();
	assert(cpu >= 0 && cpu < CPU_SETSIZE);
	CPU_ZERO(&pinned);
	CPU_SET(cpu, &pinned);
	assert(sched_setaffinity(0, sizeof(pinned), &pinned) == 0);
	assert(sched_getcpu() == cpu);
	for (int i = 0; i < 1024; i++)
		assert(syscall(SYS_getpid) > 0);
	set_switch(TRACE "tracing_on", "0\n");

	int second = open(TRACE "trace", O_RDONLY);
	assert(second >= 0);
	char *later = read_snapshot(second, 4096);
    snprintf(expected, sizeof(expected), "sys_exit: nr=%ld ret=%ld",
             (long)SYS_getpid, (long)getpid());
    assert(strstr(later, expected));
	assert(lseek(first, 0, SEEK_SET) == 0);
	char *again = read_snapshot(first, 3);
	assert(strcmp(original, again) == 0);
    assert(lseek(empty, 0, SEEK_SET) == 0);
    char *before = read_snapshot(empty, 97);
    assert(strcmp(initial, before) == 0);
	check_unprivileged(first);

	int control = open(ENTER, O_WRONLY);
	assert(control >= 0);
	errno = 0;
	assert(write(control, "10", 2) == -1 && errno == EINVAL);
	assert(close(control) == 0);
	set_switch(ENTER, "0\n");
	set_switch(EXIT, "0\n");
	set_switch(TRACE "tracing_on", "1\n");
	free(before);
    free(initial);
	free(again);
	free(later);
	free(original);
	assert(close(second) == 0 && close(first) == 0 && close(empty) == 0);
	puts("SYSCALL_TRACE_REGRESSION_PASS");
	return 0;
}
