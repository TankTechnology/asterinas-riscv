// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>

int main(void)
{
	char path[64];
	const char *entries[] = { "cwd", "root", "smaps" };
	pid_t parent = getpid();
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		assert(!setgid(1002) && !setuid(1002));
		for (int i = 0; i < 3; i++) {
			snprintf(path, sizeof(path), "/proc/%d/%s", parent, entries[i]);
			assert(open(path, O_RDONLY) == -1 && errno == EACCES);
		}
		_exit(0);
	}
	int status;
	assert(waitpid(child, &status, 0) == child && status == 0);
	puts("PROC_ACCESS_PASS");
	return 0;
}
