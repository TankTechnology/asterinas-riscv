// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

static void missing(int dir, const char *name)
{
	struct stat st;
	assert(fstatat(dir, name, &st, 0) == -1 && errno == ENOENT);
}

static void exercise(int dir, int index)
{
	char from[32], to[32];
	struct stat st;
	snprintf(from, sizeof(from), "missing-%d", index);
	snprintf(to, sizeof(to), "renamed-%d", index);
	missing(dir, from);
	missing(dir, to);
	int fd = openat(dir, from, O_CREAT | O_EXCL | O_RDWR, 0600);
	assert(fd >= 0 && !close(fd));
	assert(!fstatat(dir, from, &st, 0));
	assert(!renameat(dir, from, dir, to));
	missing(dir, from);
	assert(!fstatat(dir, to, &st, 0));
	assert(!unlinkat(dir, to, 0));
	missing(dir, to);
}

int main(void)
{
	char path[] = "/tmp/dentry-cache-XXXXXX";
	assert(mkdtemp(path));
	int dir = open(path, O_RDONLY | O_DIRECTORY);
	assert(dir >= 0);

	// Cross the global limit while the directory remains open.
	for (int i = 0; i < 12000; i++) {
		char name[32];
		snprintf(name, sizeof(name), "missing-%d", i);
		missing(dir, name);
	}

	// Exercise both early names and names beyond the cache budget.
	for (int i = 0; i < 4; i++) {
		pid_t pid = fork();
		assert(pid >= 0);
		if (!pid) {
			exercise(dir, i);
			exercise(dir, 11000 + i);
			_exit(0);
		}
	}
	for (int i = 0; i < 4; i++) {
		int status;
		assert(wait(&status) > 0 && WIFEXITED(status) && !WEXITSTATUS(status));
	}
	assert(!close(dir) && !rmdir(path));
	puts("NEGATIVE_CACHE_PASS");
	return 0;
}
