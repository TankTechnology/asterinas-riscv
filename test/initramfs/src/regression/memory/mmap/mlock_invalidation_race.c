// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

/* QEMU disk-overlay test only. Four variants write one page 64 times each
 * (1 MiB total). Pipe completion orders validation after each direct write;
 * during the write the reader faults the same mapping as often as possible.
 */
#define ROUNDS 64
static size_t page;

static void verify(unsigned int variant)
{
	char path[] = "/var/tmp/mlock-race-XXXXXX";
	int fd = mkstemp(path);
	assert(fd >= 0);
	void *buffer;
	assert(!posix_memalign(&buffer, page, page));
	memset(buffer, 0xff, page);
	assert(write(fd, buffer, page) == (ssize_t)page && !fsync(fd));
	int direct = open(path, O_RDWR | O_DIRECT);
	assert(direct >= 0 && !unlink(path));
	unsigned char *address = mmap(NULL, page, PROT_READ,
		variant & 1 ? MAP_SHARED : MAP_PRIVATE, fd, 0);
	assert(address != MAP_FAILED);
	int start[2], done[2];
	assert(!pipe(start) && !pipe(done));
	pid_t writer = fork();
	assert(writer >= 0);
	if (!writer) {
		alarm(8);
		assert(!close(start[1]) && !close(done[0]));
		for (unsigned int round = 0; round < ROUNDS; round++) {
			unsigned char value;
			assert(read(start[0], &value, 1) == 1 && value == round + 1);
			memset(buffer, value, page);
			assert(pwrite(direct, buffer, page, 0) == (ssize_t)page);
			assert(write(done[1], &value, 1) == 1);
		}
		_exit(0);
	}
	assert(!close(start[0]) && !close(done[1]));
	assert(!fcntl(done[0], F_SETFL, O_NONBLOCK));
	for (unsigned int round = 0; round < ROUNDS; round++) {
		if (variant & 2) assert(!munlock(address, page));
		assert(!madvise(address, page, MADV_DONTNEED));
		if (variant & 2) assert(!syscall(SYS_mlock2, address, page, MLOCK_ONFAULT));
		unsigned char expected = round + 1;
		assert(write(start[1], &expected, 1) == 1);
		for (;;) {
			volatile unsigned char observed = *address;
			(void)observed;
			unsigned char completed;
			ssize_t count = read(done[0], &completed, 1);
			if (count == 1) { assert(completed == expected); break; }
			assert(count == -1 && (errno == EAGAIN || errno == EINTR));
		}
		for (size_t byte = 0; byte < page; byte++) assert(address[byte] == expected);
	}
	int status;
	assert(waitpid(writer, &status, 0) == writer && WIFEXITED(status) && !WEXITSTATUS(status));
	assert(!close(start[1]) && !close(done[0]));
	assert(!munmap(address, page) && !close(direct) && !close(fd));
	free(buffer);
}

int main(void)
{
	static const char *names[] = {
		"private_fault_direct_write", "shared_fault_direct_write",
		"private_onfault_direct_write", "shared_onfault_direct_write",
	};
	page = sysconf(_SC_PAGESIZE);
	assert(page > 0);
	unsigned int passed = 0;
	for (unsigned int variant = 0; variant < 4; variant++) {
		fflush(NULL);
		pid_t child = fork();
		assert(child >= 0);
		if (!child) { alarm(8); verify(variant); _exit(0); }
		int status;
		assert(waitpid(child, &status, 0) == child);
		int valid = WIFEXITED(status) && !WEXITSTATUS(status);
		passed += valid;
		printf("MLOCK_RACE_CASE index=%u name=%s rounds=%u status=%d passed=%d\n",
			variant, names[variant], ROUNDS, status, valid);
	}
	printf("MLOCK_RACE_%s cases=%u/4 rounds=%u\n", passed == 4 ? "PASS" : "FAIL", passed, ROUNDS);
	return passed != 4;
}
