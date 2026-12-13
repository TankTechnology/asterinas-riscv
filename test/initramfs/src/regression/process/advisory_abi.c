// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>

static void range_sync(void)
{
	char name[] = "/tmp/advisory-abi-XXXXXX";
	int fd = mkstemp(name);
	assert(fd >= 0);
	int ro = open(name, O_RDONLY), path = open(name, O_PATH);
	assert(ro >= 0 && path >= 0);
	assert(ftruncate(fd, 4096) == 0);
	assert(write(fd, "checked", 7) == 7);
	assert(syscall(SYS_sync_file_range, ro, 0LL, 4096LL, 7) == 0);
	assert(syscall(SYS_sync_file_range, fd, 0LL, 4096LL, 0) == 0);
	errno = 0;
	assert(syscall(SYS_sync_file_range, path, 0LL, 1LL, 7) == -1 &&
	       errno == EBADF);
	int pipefd[2], socketfd[2];
	assert(pipe(pipefd) == 0);
	assert(socketpair(AF_UNIX, SOCK_STREAM, 0, socketfd) == 0);
	int nullfd = open("/dev/null", O_RDWR);
	assert(nullfd >= 0);
	int badtypes[] = { pipefd[0], pipefd[1], socketfd[0], nullfd };
	for (unsigned i = 0; i < sizeof(badtypes) / sizeof(badtypes[0]); i++) {
		errno = 0;
		assert(syscall(SYS_sync_file_range, badtypes[i], 0LL, 1LL, 7) ==
			       -1 &&
		       errno == ESPIPE);
	}
	errno = 0;
	assert(syscall(SYS_sync_file_range, fd, -1LL, 1LL, 7) == -1 &&
	       errno == EINVAL);
	assert(close(fd) == 0 && close(ro) == 0 && close(path) == 0);
	assert(close(pipefd[0]) == 0 && close(pipefd[1]) == 0);
	assert(close(socketfd[0]) == 0 && close(socketfd[1]) == 0);
	assert(close(nullfd) == 0 && unlink(name) == 0);
}

static void lazy_free(void)
{
	long page = sysconf(_SC_PAGESIZE);
	assert(page > 0);
	char name[] = "/tmp/advisory-map-XXXXXX";
	int fd = mkstemp(name);
	assert(fd >= 0 && ftruncate(fd, page) == 0);
	int flags[] = { MAP_PRIVATE, MAP_SHARED, MAP_PRIVATE | MAP_ANONYMOUS,
			MAP_SHARED | MAP_ANONYMOUS };
	for (unsigned i = 0; i < 4; i++) {
		char *p = mmap(NULL, page, PROT_READ | PROT_WRITE, flags[i],
			       flags[i] & MAP_ANONYMOUS ? -1 : fd, 0);
		assert(p != MAP_FAILED);
		*p = 42;
		errno = 0;
		int result = madvise(p, page, MADV_FREE);
		if (i == 2) {
			assert(result == 0);
			/* Lazy free may retain contents until reclaim, as it does here. */
			assert(*p == 42 || *p == 0);
		} else {
			assert(result == -1 && errno == EINVAL);
		}
		assert(munmap(p, page) == 0);
	}
	assert(close(fd) == 0 && unlink(name) == 0);
}

int main(void)
{
	alarm(15);
	range_sync();
	puts("ADVISORY_ABI_RANGE_SYNC_PASS");
	lazy_free();
	puts("ADVISORY_ABI_LAZY_FREE_PASS");
	puts("ADVISORY_ABI_PASS cases=2/2");
	return 0;
}
