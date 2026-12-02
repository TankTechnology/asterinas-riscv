// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/openat2.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

static void check_versioned_args(int dirfd)
{
	struct {
		struct open_how how;
		unsigned long long extension;
	} args = { 0 };
	const char *file = "dir/file";

	int fd = syscall(SYS_openat2, dirfd, file, &args, sizeof(args));
	assert(fd >= 0 && close(fd) == 0);

	args.extension = 1;
	assert(syscall(SYS_openat2, dirfd, file, &args, sizeof(args)) == -1 &&
	       errno == E2BIG);
	assert(syscall(SYS_openat2, dirfd, file, &args, sizeof(args.how) - 1) == -1 &&
	       errno == EINVAL);

	args.how.mode = 0600;
	assert(syscall(SYS_openat2, dirfd, file, &args, sizeof(args.how)) == -1 &&
	       errno == EINVAL);
	puts("OPENAT2_ABI_PASS");
}

static void check_open(int dirfd, const char *name, int flags,
		       unsigned int resolve, mode_t type, int expected_errno)
{
	struct open_how how = { .flags = flags, .resolve = resolve };
	struct stat st;
	int fd = syscall(SYS_openat2, dirfd, name, &how, sizeof(how));
	int error = fd < 0 ? errno : 0;

	printf("openat2 %s flags=%x resolve=%x expected=%d actual=%d\n",
	       name, flags, resolve, expected_errno, error);
	assert(error == expected_errno);
	if (fd >= 0) {
		assert(fstat(fd, &st) == 0 && (st.st_mode & S_IFMT) == type);
		assert(close(fd) == 0);
	}
}

int main(void)
{
	char path[] = "/tmp/openat2-links-XXXXXX";
	assert(mkdtemp(path) != NULL);
	int dirfd = open(path, O_RDONLY | O_DIRECTORY);
	assert(dirfd >= 0);
	assert(mkdirat(dirfd, "dir", 0700) == 0);
	int fd = openat(dirfd, "dir/file", O_CREAT | O_EXCL | O_RDWR, 0600);
	assert(fd >= 0 && close(fd) == 0);
	assert(symlinkat("dir", dirfd, "link") == 0);

	check_versioned_args(dirfd);
	check_open(dirfd, "dir/file", O_RDONLY, RESOLVE_NO_SYMLINKS, S_IFREG, 0);
	check_open(dirfd, "link/file", O_RDONLY, 0, S_IFREG, 0);
	check_open(dirfd, "link/file", O_RDONLY, RESOLVE_NO_MAGICLINKS, S_IFREG, 0);
	check_open(dirfd, "link/file", O_RDONLY, RESOLVE_NO_SYMLINKS, 0, ELOOP);
	check_open(dirfd, "link", O_PATH, RESOLVE_NO_SYMLINKS, 0, ELOOP);
	check_open(dirfd, "link", O_PATH | O_NOFOLLOW, RESOLVE_NO_SYMLINKS, S_IFLNK, 0);
	check_open(dirfd, "link/", O_PATH | O_NOFOLLOW, RESOLVE_NO_SYMLINKS, 0, ELOOP);
	check_open(AT_FDCWD, "/proc/self/exe", O_RDONLY, 0, S_IFREG, 0);
	check_open(AT_FDCWD, "/proc/self/exe", O_RDONLY, RESOLVE_NO_MAGICLINKS, 0, ELOOP);
	check_open(AT_FDCWD, "/proc/self/exe", O_PATH | O_NOFOLLOW,
		   RESOLVE_NO_MAGICLINKS, S_IFLNK, 0);

	assert(unlinkat(dirfd, "link", 0) == 0);
	assert(unlinkat(dirfd, "dir/file", 0) == 0);
	assert(unlinkat(dirfd, "dir", AT_REMOVEDIR) == 0);
	assert(close(dirfd) == 0 && rmdir(path) == 0);
	puts("OPENAT2_LINKS_PASS");
	return 0;
}
