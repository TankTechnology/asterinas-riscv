// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <unistd.h>

// Ninja samples the filesystem clock by repeatedly opening an empty lock
// file with O_TRUNC. Set an old mtime to avoid depending on clock resolution.
static void check_open(const char *path, int fd, int flags)
{
	const struct timespec times[] = { { .tv_nsec = UTIME_OMIT },
					  { .tv_sec = 1 } };
	struct stat st;
	assert(futimens(fd, times) == 0);
	int other = open(path, O_WRONLY | flags, 0600);
	assert(other >= 0);
	assert(close(other) == 0);
	assert(fstat(fd, &st) == 0);
	assert(st.st_size == 0);
	if (flags & O_TRUNC) {
		assert(st.st_mtim.tv_sec > 1);
		assert(st.st_ctim.tv_sec == st.st_mtim.tv_sec);
		assert(st.st_ctim.tv_nsec == st.st_mtim.tv_nsec);
	} else {
		assert(st.st_mtim.tv_sec == 1);
	}
}

int main(void)
{
	char path[] = "/tmp/open-trunc-XXXXXX";
	int fd = mkstemp(path);
	assert(fd >= 0);
	check_open(path, fd, 0);
	check_open(path, fd, O_TRUNC);
	check_open(path, fd, O_CREAT | O_TRUNC);
	assert(write(fd, "x", 1) == 1);
	check_open(path, fd, O_TRUNC);
	assert(close(fd) == 0);
	assert(unlink(path) == 0);
	puts("TRUNCATE_ON_OPEN_PASS");
	return 0;
}
