// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mount.h>
#include <sys/wait.h>
#include <unistd.h>

/* A cached poll waker must not pin the exiting task's working directory. */
static void check_exit(int wait_for_timeout)
{
	char path[] = "/tmp/waiter-exit.XXXXXX";
	int status;

	assert(mkdtemp(path));
	assert(mount("tmpfs", path, "tmpfs", 0, "size=64k") == 0);
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		assert(chdir(path) == 0);
		if (wait_for_timeout)
			assert(poll(NULL, 0, 10) == 0);
		_exit(0);
	}
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
	/* The scheduler may still be releasing the final task reference. */
	for (int i = 0; umount(path) != 0; i++) {
		assert(errno == EBUSY && i < 50);
		usleep(10000);
	}
	assert(rmdir(path) == 0);
	printf("WAITER_EXIT_PASS poll=%d\n", wait_for_timeout);
}

int main(void)
{
	check_exit(0);
	check_exit(1);
	return 0;
}
