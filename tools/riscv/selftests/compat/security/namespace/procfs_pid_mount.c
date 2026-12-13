// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/wait.h>
#include <unistd.h>

static void expect_self_link(const char *path, pid_t pid)
{
	char expected[32];
	char actual[32] = { 0 };
	int len = snprintf(expected, sizeof(expected), "%d", pid);
	assert(len > 0 && len < (int)sizeof(expected));
	assert(readlink(path, actual, sizeof(actual)) == len);
	assert(strcmp(actual, expected) == 0);
}

static int child(void *opaque)
{
	int *parent_pid = opaque;
	pid_t outer_pid;
	char mountpoint[] = "/tmp/procfs-pid-mount-XXXXXX";
	char path[128];

	assert(close(parent_pid[1]) == 0);
	assert(read(parent_pid[0], &outer_pid, sizeof(outer_pid)) ==
	       sizeof(outer_pid));
	assert(close(parent_pid[0]) == 0);
	assert(outer_pid > 1 && getpid() == 1);
	expect_self_link("/proc/self", outer_pid);
	assert(access("/proc/thread-self/status", R_OK) == 0);

	char line[128];
	FILE *status_file = fopen("/proc/self/status", "r");
	assert(status_file);
	char expected[80];
	snprintf(expected, sizeof(expected), "NSpid:\t%d\t1\n", outer_pid);
	int outer_ids = 0;
	while (fgets(line, sizeof(line), status_file)) {
		if (!strcmp(line, expected))
			outer_ids++;
	}
	assert(outer_ids == 1 && fclose(status_file) == 0);

	int fd = open("/proc/self/setgroups", O_WRONLY | O_CLOEXEC);
	assert(fd >= 0);
	assert(write(fd, "deny", 4) == 4);
	assert(close(fd) == 0);

	assert(mkdtemp(mountpoint) != NULL);
	assert(mount("proc", mountpoint, "proc", 0, NULL) == 0);
	snprintf(path, sizeof(path), "%s/self", mountpoint);
	expect_self_link(path, 1);
	snprintf(path, sizeof(path), "%s/thread-self", mountpoint);
	char link[32] = { 0 };
	assert(readlink(path, link, sizeof(link)) == 8 && !strcmp(link, "1/task/1"));
	snprintf(path, sizeof(path), "%s/thread-self/status", mountpoint);
	status_file = fopen(path, "r");
	assert(status_file);
	int inner_ids = 0;
	while (fgets(line, sizeof(line), status_file)) {
		if (!strcmp(line, "Tgid:\t1\n") || !strcmp(line, "Pid:\t1\n") ||
		    !strcmp(line, "PPid:\t0\n") || !strcmp(line, "NSpid:\t1\n"))
			inner_ids++;
	}
	assert(inner_ids == 4 && fclose(status_file) == 0);
	snprintf(path, sizeof(path), "%s/%d", mountpoint, outer_pid);
	assert(access(path, F_OK) == -1 && errno == ENOENT);
	assert(umount(mountpoint) == 0);
	assert(rmdir(mountpoint) == 0);
	return 0;
}

int main(void)
{
	static _Alignas(16) char stack[1024 * 1024];
	int parent_pid[2];
	int status;

	assert(pipe(parent_pid) == 0);
	pid_t pid = clone(child, stack + sizeof(stack),
			  CLONE_NEWPID | CLONE_NEWUSER | CLONE_NEWNS | SIGCHLD,
			  parent_pid);
	assert(pid > 1);
	assert(close(parent_pid[0]) == 0);
	assert(write(parent_pid[1], &pid, sizeof(pid)) == sizeof(pid));
	assert(close(parent_pid[1]) == 0);
	assert(waitpid(pid, &status, 0) == pid);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
	puts("procfs PID mount view PASS");
	return 0;
}
