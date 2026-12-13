// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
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

static unsigned char *map_zero(int fd, int prot, int flags, size_t pages, off_t offset)
{
	void *address = mmap(NULL, pages * page, prot, flags, fd, offset);
	assert(address != MAP_FAILED);
	return address;
}

static void wait_success(pid_t child)
{
	int status;
	assert(child > 0 && waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && !WEXITSTATUS(status));
}

static void expect_bus(unsigned char *address)
{
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		volatile unsigned char value = *address;
		(void)value;
		_exit(2);
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFSIGNALED(status) && WTERMSIG(status) == SIGBUS);
}

static void verify(int variant)
{
	int fd = open("/dev/zero", variant == 2 || variant == 3 || variant == 4 || variant == 23 ? O_RDONLY : O_RDWR);
	assert(fd >= 0);
	if (variant == 4 || variant == 5 || variant == 6 || variant == 7 || variant == 8) {
		if (variant != 4) {
			assert(!close(fd));
			fd = open(variant == 7 ? "/dev/null" : variant == 8 ? "/dev/full" : "/dev/zero",
				variant == 5 ? O_WRONLY : variant == 6 ? O_PATH : O_RDWR);
			assert(fd >= 0);
		}
		errno = 0;
		assert(mmap(NULL, page, PROT_READ | PROT_WRITE, variant == 4 ? MAP_SHARED : MAP_PRIVATE, fd, 0) == MAP_FAILED);
		assert(errno == (variant == 6 ? EBADF : variant >= 7 ? ENODEV : EACCES));
		assert(!close(fd));
		return;
	}
	int shared = variant == 1 || variant == 3 || variant == 10 || variant == 11 ||
		variant == 15 || variant == 16 || variant == 18 || variant == 20 ||
		variant == 24 || variant == 25;
	int prot = variant == 3 || variant == 23 ? PROT_READ : PROT_READ | PROT_WRITE;
	off_t offset = variant == 14 || variant == 15 ? page : variant == 16 ? 4 * page : 0;
	unsigned char *mapping = map_zero(fd, prot, shared ? MAP_SHARED : MAP_PRIVATE, 2, offset);
	if (variant == 0 || variant == 1 || variant == 2) {
		for (size_t i = 0; i < 2 * page; i++) assert(mapping[i] == 0);
		mapping[0] = 42; mapping[page] = 43;
		assert(mapping[0] == 42 && mapping[page] == 43);
	} else if (variant == 3) {
		assert(mapping[0] == 0);
		assert(mprotect(mapping, page, PROT_READ | PROT_WRITE) == -1 && errno == EACCES);
	} else if (variant == 9 || variant == 10) {
		unsigned char *other = map_zero(fd, PROT_READ | PROT_WRITE, shared ? MAP_SHARED : MAP_PRIVATE, 2, 0);
		mapping[0] = 42;
		assert(other[0] == 0);
		other[0] = 43;
		assert(mapping[0] == 42);
		assert(!munmap(other, 2 * page));
	} else if (variant == 11 || variant == 12) {
		mapping[0] = 42;
		pid_t child = fork();
		assert(child >= 0);
		if (!child) { assert(mapping[0] == 42); mapping[0] = 43; _exit(0); }
		wait_success(child);
		assert(mapping[0] == (shared ? 43 : 42));
	} else if (variant == 13) {
		assert(!close(fd)); fd = -1;
		mapping[0] = 42;
		assert(mapping[0] == 42);
	} else if (variant == 14) {
		assert(mapping[0] == 0 && mapping[page] == 0);
		mapping[page] = 42;
	} else if (variant == 15) {
		assert(mapping[0] == 0);
		expect_bus(mapping + page);
	} else if (variant == 16) {
		expect_bus(mapping);
	} else if (variant == 17 || variant == 18) {
		mapping[0] = 42;
		unsigned char *expanded = mremap(mapping, 2 * page, 3 * page, MREMAP_MAYMOVE);
		assert(expanded != MAP_FAILED && expanded[0] == 42);
		if (shared) expect_bus(expanded + 2 * page);
		else { assert(expanded[2 * page] == 0); expanded[2 * page] = 43; }
		assert(!munmap(expanded, 3 * page) && !close(fd));
		return;
	} else if (variant == 19 || variant == 20) {
		unsigned char vector[2];
		assert(!mincore(mapping, 2 * page, vector));
		assert(!(vector[0] & 1) && !(vector[1] & 1));
		mapping[0] = 42;
		assert(!mincore(mapping, 2 * page, vector));
		assert((vector[0] & 1) && !(vector[1] & 1));
	} else if (variant == 21) {
		mapping[0] = 42;
		unsigned char *replacement = mmap(mapping, 2 * page, PROT_READ | PROT_WRITE,
			MAP_PRIVATE | MAP_FIXED, fd, 0);
		assert(replacement == mapping && mapping[0] == 0);
	} else if (variant == 22) {
		assert(!munmap(mapping, 2 * page));
		mapping = map_zero(fd, PROT_WRITE, MAP_SHARED, 2, 0);
#if defined(__riscv) || defined(__x86_64__)
		assert(*(volatile unsigned char *)mapping == 0);
#endif
		mapping[0] = 42;
	} else if (variant == 23) {
		assert(!mprotect(mapping, 2 * page, PROT_READ | PROT_WRITE));
		mapping[0] = 42;
	} else if (variant == 24) {
		assert(!munmap(mapping, 2 * page));
		mapping = map_zero(fd, PROT_READ | PROT_WRITE, MAP_SHARED_VALIDATE, 2, 0);
		mapping[0] = 42;
	} else if (variant == 25) {
		unsigned char *destination = mmap(NULL, 2 * page, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
		assert(destination != MAP_FAILED);
		mapping[0] = 42;
		unsigned char *moved = mremap(mapping, 2 * page, 2 * page,
			MREMAP_MAYMOVE | MREMAP_FIXED, destination);
		assert(moved == destination && moved[0] == 42);
		mapping = moved;
	} else assert(0);
	if (fd >= 0) {
		struct stat info;
		assert(!fstat(fd, &info) && info.st_size == 0);
		unsigned char value = 0xff;
		assert(read(fd, &value, 1) == 1 && value == 0);
		assert(!close(fd));
	}
	assert(!munmap(mapping, 2 * page));
}

int main(void)
{
	page = sysconf(_SC_PAGESIZE);
	assert(page > 0);
	int passed = 0;
	for (int variant = 0; variant < 26; variant++) {
		fflush(NULL);
		pid_t child = fork();
		assert(child >= 0);
		if (!child) { alarm(8); verify(variant); fflush(NULL); _exit(0); }
		int status;
		assert(waitpid(child, &status, 0) == child);
		int valid = WIFEXITED(status) && !WEXITSTATUS(status);
		passed += valid;
		printf("ZERO_MAPPING_CASE variant=%d status=%d passed=%d\n", variant, status, valid);
	}
	printf("ZERO_MAPPING_%s cases=%d/26\n", passed == 26 ? "PASS" : "FAIL", passed);
	return passed != 26;
}
