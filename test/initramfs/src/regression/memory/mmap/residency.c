// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

static size_t page;

static unsigned char *anonymous(size_t pages, int prot, int flags)
{
	void *mapping = mmap(NULL, pages * page, prot, MAP_ANONYMOUS | flags, -1, 0);
	assert(mapping != MAP_FAILED);
	return mapping;
}

static void check(unsigned char *mapping, size_t pages, const unsigned char *expected)
{
	unsigned char vector[601];
	assert(pages < sizeof(vector));
	memset(vector, 0xee, sizeof(vector));
	assert(!mincore(mapping, pages * page, vector));
	for (size_t i = 0; i < pages; i++) assert((vector[i] & 1) == expected[i]);
	assert(vector[pages] == 0xee);
}

static void wait_child(pid_t child)
{
	int status;
	assert(child > 0 && waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && !WEXITSTATUS(status));
}

static void verify(int variant)
{
	unsigned char expected[600] = { 0 };
	unsigned char *mapping = anonymous(3, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	unsigned char vector[4] = { 0xee, 0xee, 0xee, 0xee };
	if (variant == 0) {
		check(mapping, 3, expected);
		check(mapping, 3, expected); /* A query must not fault pages in. */
	} else if (variant == 1) {
		mapping[page] = 42;
		expected[1] = 1;
		check(mapping, 3, expected);
	} else if (variant == 2) {
		mapping[0] = 42;
		assert(!madvise(mapping, page, MADV_DONTNEED));
		check(mapping, 3, expected);
	} else if (variant == 3) {
		assert(!mprotect(mapping, 3 * page, PROT_NONE));
		check(mapping, 3, expected);
	} else if (variant == 4) {
		unsigned char *shared = anonymous(3, PROT_READ | PROT_WRITE, MAP_SHARED);
		pid_t child = fork();
		assert(child >= 0);
		if (!child) { shared[page] = 42; _exit(0); }
		wait_child(child);
		expected[1] = 1;
		check(shared, 3, expected); /* Backing page exists, parent PTE does not. */
		assert(!munmap(shared, 3 * page));
	} else if (variant == 5 || variant == 6 || (variant >= 14 && variant <= 16)) {
		int fd = memfd_create("residency-regression", 0);
		assert(fd >= 0 && !ftruncate(fd, 3 * page));
		if (variant == 5) {
			assert(pwrite(fd, "X", 1, page) == 1);
			expected[1] = 1;
		}
		if (variant == 6) assert(!ftruncate(fd, page));
		unsigned char *file = mmap(NULL, 3 * page, PROT_READ, MAP_PRIVATE, fd, 0);
		assert(file != MAP_FAILED);
		if (variant >= 14) {
			assert(getuid() == 0);
			assert(!fchmod(fd, variant == 15 ? 0666 : 0444));
			if (variant == 16) assert(!fchown(fd, 65534, 65534));
			check(file, 3, expected);
			assert(!setgid(65534) && !setuid(65534));
			if (variant == 14) memset(expected, 1, 3);
		}
		check(file, 3, expected);
		assert(!munmap(file, 3 * page) && !close(fd));
	} else if (variant == 7) {
		unsigned char *output = anonymous(1, PROT_READ, MAP_PRIVATE);
		assert(mincore(mapping, page, output) == -1 && errno == EFAULT);
		assert(!munmap(output, page));
	} else if (variant == 8) {
		assert(mincore(mapping, page, NULL) == -1 && errno == EFAULT);
	} else if (variant == 9) {
		assert(mincore(mapping + 1, 0, vector) == -1 && errno == EINVAL);
		assert(mincore(mapping, SIZE_MAX, vector) == -1 && errno == ENOMEM);
		assert(mincore(mapping, page, (void *)UINTPTR_MAX) == -1 && errno == EFAULT);
	} else if (variant == 10) {
		assert(!mincore(NULL, 0, NULL));
		assert(!mincore(mapping, 1, vector));
		assert(vector[0] == 0 && vector[1] == 0xee);
	} else if (variant == 11) {
		assert(!munmap(mapping + page, page));
		assert(mincore(mapping, 3 * page, vector) == -1 && errno == ENOMEM);
		assert(vector[0] == 0 && vector[1] == 0xee);
	} else if (variant == 12) {
		unsigned char *large = anonymous(600, PROT_READ | PROT_WRITE, MAP_PRIVATE);
		large[255 * page] = large[256 * page] = large[599 * page] = 42;
		expected[255] = expected[256] = expected[599] = 1;
		check(large, 600, expected);
		assert(!munmap(large, 600 * page));
	} else if (variant == 13) {
		assert(!mincore(mapping, page, mapping));
		assert(mapping[0] == 0);
		expected[0] = 1;
		check(mapping, 3, expected);
	} else if (variant >= 17 && variant <= 20) {
		int shared = (variant - 17) & 1;
		int prot = PROT_WRITE | (variant >= 19 ? PROT_EXEC : 0);
		unsigned char *reserved = anonymous(2, PROT_NONE, shared ? MAP_PRIVATE : MAP_SHARED);
		unsigned char *writable = mmap(reserved + page, page, prot,
			MAP_ANONYMOUS | MAP_FIXED | (shared ? MAP_SHARED : MAP_PRIVATE), -1, 0);
		assert(writable == reserved + page);
		FILE *maps = fopen("/proc/self/maps", "r");
		assert(maps);
		char line[512], perms[8];
		unsigned long start, end;
		int found = 0;
		while (fgets(line, sizeof(line), maps)) {
			if (sscanf(line, "%lx-%lx %7s", &start, &end, perms) == 3 &&
			    start == (uintptr_t)writable) {
				assert(perms[0] == '-' && perms[1] == 'w');
				assert(perms[2] == (variant >= 19 ? 'x' : '-'));
				assert(perms[3] == (shared ? 's' : 'p'));
				found = 1;
			}
		}
		assert(found && !fclose(maps));
#if defined(__riscv) || defined(__x86_64__)
		/* Read before the first write faults a hardware-readable W mapping. */
		assert(*(volatile unsigned char *)writable == 0);
		*writable = 42;
		assert(*(volatile unsigned char *)writable == 42);
#endif
		assert(!munmap(reserved, 2 * page));
	} else if (variant == 21 || variant == 22) {
		int fd = memfd_create("residency-write-only", 0);
		assert(fd >= 0 && !ftruncate(fd, 2 * page));
		assert(pwrite(fd, "X", 1, 0) == 1);
		unsigned char *file = mmap(NULL, 2 * page, PROT_WRITE,
			variant == 21 ? MAP_PRIVATE : MAP_SHARED, fd, 0);
		assert(file != MAP_FAILED);
#if defined(__riscv) || defined(__x86_64__)
		assert(*(volatile unsigned char *)file == 'X');
		file[0] = 'Y';
		assert(*(volatile unsigned char *)file == 'Y');
		char value;
		assert(pread(fd, &value, 1, 0) == 1);
		assert(value == (variant == 21 ? 'X' : 'Y'));
#endif
		assert(!munmap(file, 2 * page) && !close(fd));
	} else if (variant == 23) {
		unsigned char *writable = anonymous(1, PROT_WRITE, MAP_PRIVATE);
		writable[0] = 42;
		pid_t child = fork();
		assert(child >= 0);
		if (!child) {
#if defined(__riscv) || defined(__x86_64__)
			assert(*(volatile unsigned char *)writable == 42);
#endif
			writable[0] = 43;
			_exit(0);
		}
		wait_child(child);
#if defined(__riscv) || defined(__x86_64__)
		assert(*(volatile unsigned char *)writable == 42);
#endif
		assert(!munmap(writable, page));
	} else if (variant == 24) {
		mapping[0] = 42;
		assert(!mprotect(mapping, page, PROT_WRITE));
#if defined(__riscv) || defined(__x86_64__)
		assert(*(volatile unsigned char *)mapping == 42);
#endif
		mapping[0] = 43;
	} else assert(0);
	assert(!munmap(mapping, 3 * page));
}

int main(void)
{
	page = sysconf(_SC_PAGESIZE);
	assert(page > 0);
	int passed = 0;
	for (int variant = 0; variant < 25; variant++) {
		fflush(NULL);
		pid_t child = fork();
		assert(child >= 0);
		if (!child) {
			alarm(8);
			verify(variant);
			fflush(NULL);
			_exit(0);
		}
		int status;
		assert(waitpid(child, &status, 0) == child);
		int valid = WIFEXITED(status) && !WEXITSTATUS(status);
		passed += valid;
		printf("RESIDENCY_CASE variant=%d status=%d passed=%d\n", variant, status, valid);
	}
	printf("RESIDENCY_%s cases=%d/25\n", passed == 25 ? "PASS" : "FAIL", passed);
	return passed != 25;
}
