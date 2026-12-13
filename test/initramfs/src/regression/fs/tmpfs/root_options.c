// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

int main(void)
{
	char dir[] = "/tmp/tmpfs-owner-XXXXXX";
	struct stat info;
	assert(mkdtemp(dir));
	const char *bad[] = { "mode=888", "uid=-1", "gid=4294967295" };
	for (int i = 0; i < 3; i++) {
		assert(mount("tmpfs", dir, "tmpfs", 0, bad[i]) == -1);
		assert(errno == EINVAL);
	}
	assert(!mount("tmpfs", dir, "tmpfs", 0,
		      "mode=0700,size=32m,uid=1000,gid=1001"));
	assert(!stat(dir, &info));
	assert(info.st_uid == 1000 && info.st_gid == 1001);
	assert((info.st_mode & 07777) == 0700);
	pid_t pid = fork();
	assert(pid >= 0);
	if (!pid) {
		assert(!setgid(1001) && !setuid(1000));
		int d = open(dir, O_DIRECTORY | O_RDONLY);
		assert(d >= 0);
		int fd = openat(d, "session", O_CREAT | O_EXCL | O_RDWR, 0600);
		assert(fd >= 0 && !close(fd) && !unlinkat(d, "session", 0));
		assert(!close(d));
		_exit(0);
	}
	int status;
	assert(waitpid(pid, &status, 0) == pid && !status);
	assert(!umount(dir));
	assert(!mount("tmpfs", dir, "tmpfs", 0, NULL));
	assert(!stat(dir, &info) && (info.st_mode & 07777) == 01777);
	assert(!umount(dir) && !rmdir(dir));
	puts("TMPFS_ROOT_OPTIONS_PASS");
	return 0;
}
