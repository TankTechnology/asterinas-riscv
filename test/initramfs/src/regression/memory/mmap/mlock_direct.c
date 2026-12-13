// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

/* Explicit file changes differ from optional reclaim: O_DIRECT must update
 * locked shared views while preserving independent private COW contents.
 * Run only on a disk-backed private QEMU root overlay, never tmpfs.
 */
static size_t page;

static void verify(unsigned int variant)
{
	char path[] = "/var/tmp/mlock-direct-XXXXXX";
	int fd = mkstemp(path);
	assert(fd >= 0);
	void *buffer;
	assert(!posix_memalign(&buffer, page, page));
	memset(buffer, 42, page);
	assert(write(fd, buffer, page) == (ssize_t)page && !fsync(fd));
	int direct = open(path, O_RDWR | O_DIRECT);
	assert(direct >= 0 && !unlink(path));
	int shared = variant == 0 || variant == 2;
	unsigned char *address = mmap(NULL, page, PROT_READ | PROT_WRITE,
		shared ? MAP_SHARED : MAP_PRIVATE, fd, 0);
	assert(address != MAP_FAILED && address[0] == 42);
	if (!shared) address[0] = 77;
	if (variant == 2) assert(!syscall(SYS_mlock2, address, page, MLOCK_ONFAULT));
	else if (variant != 3) assert(!mlock(address, page));
	((unsigned char *)buffer)[0] = 99;
	assert(pwrite(direct, buffer, page, 0) == (ssize_t)page);
	assert(address[0] == (shared ? 99 : 77));
	unsigned char value;
	assert(pread(fd, &value, 1, 0) == 1 && value == 99);
	assert(!munmap(address, page) && !close(direct) && !close(fd));
	free(buffer);
}

int main(void)
{
	static const char *names[] = {
		"eager_shared_direct_write_visible", "eager_private_cow_preserved",
		"onfault_shared_direct_write_visible", "unlocked_private_cow_preserved",
	};
	page = sysconf(_SC_PAGESIZE);
	assert(page > 0);
	unsigned int passed = 0;
	for (unsigned int i = 0; i < 4; i++) {
		fflush(NULL);
		pid_t child = fork();
		assert(child >= 0);
		if (!child) { alarm(8); verify(i); _exit(0); }
		int status;
		assert(waitpid(child, &status, 0) == child);
		int valid = WIFEXITED(status) && !WEXITSTATUS(status);
		passed += valid;
		printf("MLOCK_DIRECT_CASE index=%u name=%s status=%d passed=%d\n", i, names[i], status, valid);
	}
	printf("MLOCK_DIRECT_%s cases=%u/4\n", passed == 4 ? "PASS" : "FAIL", passed);
	return passed != 4;
}
