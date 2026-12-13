// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

/* Bounded cache-reclaim regressions, not a pressure test. Use a private QEMU
 * disk overlay: tmpfs cannot verify disk-backed POSIX_FADV_DONTNEED behavior.
 */
static size_t page;

static void wait_success(pid_t child)
{
	int status;
	assert(child > 0 && waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && !WEXITSTATUS(status));
}

static int cached(unsigned char *address)
{
	unsigned char vector;
	assert(!mincore(address, page, &vector));
	return vector & 1;
}

static void verify(unsigned int variant)
{
	char path[] = "/var/tmp/mlock-cache-XXXXXX";
	int fd = mkstemp(path);
	assert(fd >= 0 && !unlink(path) && !ftruncate(fd, 4 * page));
	unsigned char value = 42;
	assert(pwrite(fd, &value, 1, 0) == 1 && !fsync(fd));
	assert(pread(fd, &value, 1, 0) == 1 && value == 42);
	int shared = variant == 2 || variant == 4 || variant == 5 || variant == 6;
	unsigned char *address = mmap(NULL, 4 * page, PROT_READ | PROT_WRITE,
		shared ? MAP_SHARED : MAP_PRIVATE, fd, 0);
	assert(address != MAP_FAILED && cached(address));
	if (variant == 0 || variant == 1 || variant == 7) {
		/* A private COW frame must survive eviction of its original file page. */
		address[0] = 77;
		if (variant != 1) assert(!mlock(address, page));
		unsigned char *alias = mmap(NULL, 4 * page, PROT_READ, MAP_SHARED, fd, 0);
		assert(alias != MAP_FAILED && cached(alias));
		assert(!posix_fadvise(fd, 0, 4 * page, POSIX_FADV_DONTNEED));
		assert(address[0] == 77 && cached(address));
		assert(pread(fd, &value, 1, 0) == 1 && value == 42);
		if (variant == 7) {
			/* The COW lock cannot pin an unrelated original file-cache frame.
			 * pread above re-warmed it, so request eviction once more.
			 */
			assert(!posix_fadvise(fd, 0, 4 * page, POSIX_FADV_DONTNEED));
			assert(!cached(alias) && address[0] == 77);
		}
		assert(!munmap(alias, 4 * page));
	} else if (variant == 2 || variant == 3) {
		/* ONFAULT reserves virtual space without pinning an unmapped cache page. */
		assert(!syscall(SYS_mlock2, address, 4 * page, MLOCK_ONFAULT));
		assert(!posix_fadvise(fd, 0, 4 * page, POSIX_FADV_DONTNEED));
		assert(!cached(address));
		assert(address[0] == 42 && cached(address));
	} else if (variant == 4) {
		assert(!mlock(address, page));
		pid_t child = fork();
		assert(child >= 0);
		if (!child) { assert(!madvise(address, page, MADV_DONTNEED)); _exit(0); }
		wait_success(child);
		assert(!posix_fadvise(fd, 0, 4 * page, POSIX_FADV_DONTNEED));
		assert(cached(address) && address[0] == 42);
	} else if (variant == 5) {
		assert(!mlock(address, page));
		assert(!munmap(address, 4 * page));
		address = mmap(NULL, 4 * page, PROT_READ, MAP_SHARED, fd, 0);
		assert(address != MAP_FAILED);
		assert(!posix_fadvise(fd, 0, 4 * page, POSIX_FADV_DONTNEED));
		assert(!cached(address));
	} else if (variant == 6) {
		assert(!mlock(address, page));
		int ready[2], release[2];
		assert(!pipe(ready) && !pipe(release));
		pid_t child = fork();
		assert(child >= 0);
		if (!child) {
			assert(!close(ready[0]) && !close(release[1]));
			assert(!mlock(address, page));
			assert(write(ready[1], "r", 1) == 1);
			char byte;
			assert(read(release[0], &byte, 1) == 1);
			assert(address[0] == 42 && !munlock(address, page));
			_exit(0);
		}
		assert(!close(ready[1]) && !close(release[0]));
		char byte;
		assert(read(ready[0], &byte, 1) == 1 && !munlock(address, page));
		assert(!posix_fadvise(fd, 0, 4 * page, POSIX_FADV_DONTNEED));
		assert(cached(address));
		assert(write(release[1], "r", 1) == 1);
		wait_success(child);
		assert(!close(ready[0]) && !close(release[1]));
	} else assert(0);
	assert(!munmap(address, 4 * page) && !close(fd));
}

int main(void)
{
	static const char *names[] = {
		"locked_private_cow_survives", "unlocked_private_cow_survives",
		"onfault_shared_unmapped_cache_reclaimable", "onfault_private_unmapped_cache_reclaimable",
		"parent_lock_survives_child_discard", "unmap_releases_cache_pin",
		"child_lock_survives_parent_unlock", "cow_lock_does_not_pin_original_cache",
	};
	page = sysconf(_SC_PAGESIZE);
	assert(page > 0);
	unsigned int passed = 0;
	for (unsigned int i = 0; i < sizeof(names) / sizeof(names[0]); i++) {
		fflush(NULL);
		pid_t child = fork();
		assert(child >= 0);
		if (!child) { alarm(8); verify(i); _exit(0); }
		int status;
		assert(waitpid(child, &status, 0) == child);
		int valid = WIFEXITED(status) && !WEXITSTATUS(status);
		passed += valid;
		printf("MLOCK_CACHE_CASE index=%u name=%s status=%d passed=%d\n", i, names[i], status, valid);
	}
	printf("MLOCK_CACHE_%s cases=%u/8\n", passed == 8 ? "PASS" : "FAIL", passed);
	return passed != 8;
}
