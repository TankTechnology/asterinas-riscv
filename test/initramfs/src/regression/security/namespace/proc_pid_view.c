// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <assert.h>
#include <dirent.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

static char stack[65536];
static char path[] = "/tmp/proc-view-XXXXXX";

static int read_self_at(int fd, const char *name)
{
	char text[80] = {};
	ssize_t n = readlinkat(fd, name, text, sizeof(text) - 1);
	assert(n > 0 && n < (ssize_t)sizeof(text) - 1);
	return atoi(text);
}

static int child(void *arg)
{
	int inherited = *(int *)arg;
	assert(getpid() == 1 && getppid() == 0);
	int outer = read_self_at(inherited, "self");
	assert(outer > 1);
	assert(mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) == 0);
	assert(mount("proc", path, "proc", 0, NULL) == 0);
	int view = open(path, O_DIRECTORY | O_RDONLY);
	assert(view >= 0 && read_self_at(view, "self") == 1);
	char link[40] = {};
	assert(readlinkat(view, "thread-self", link, sizeof(link)) == 8);
	assert(strcmp(link, "1/task/1") == 0);
	DIR *dir = fdopendir(dup(view));
	assert(dir);
	int count = 0;
	struct dirent *ent;
	while ((ent = readdir(dir))) {
		if (ent->d_name[0] < '0' || ent->d_name[0] > '9')
			continue;
		assert(strcmp(ent->d_name, "1") == 0);
		count++;
	}
	assert(count == 1 && closedir(dir) == 0);
	FILE *status = fdopen(openat(view, "1/status", O_RDONLY), "r");
	assert(status);
	char line[512];
	int checks = 0;
	while (fgets(line, sizeof(line), status)) {
		if (!strcmp(line, "Tgid:\t1\n") || !strcmp(line, "Pid:\t1\n") ||
		    !strcmp(line, "PPid:\t0\n") || !strcmp(line, "NSpid:\t1\n"))
			checks++;
	}
	assert(checks == 4 && fclose(status) == 0);
	assert(close(view) == 0 && umount(path) == 0);
	return 0;
}

int main(void)
{
	assert(mkdtemp(path));
	int inherited = open("/proc", O_DIRECTORY | O_RDONLY);
	assert(inherited >= 0);
	pid_t pid = clone(child, stack + sizeof(stack),
			  CLONE_NEWNS | CLONE_NEWPID | SIGCHLD, &inherited);
	assert(pid > 0);
	int status;
	assert(waitpid(pid, &status, 0) == pid);
	assert(rmdir(path) == 0 && close(inherited) == 0);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
	puts("proc_pid_view PASS");
	return 0;
}
