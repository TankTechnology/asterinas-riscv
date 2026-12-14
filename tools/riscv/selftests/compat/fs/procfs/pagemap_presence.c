// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

#define PAGES 131
#define PRESENT (UINT64_C(1) << 63)

static int open_map(void)
{
	int fd = open("/proc/self/pagemap", O_RDONLY);
	assert(fd >= 0);
	return fd;
}

static void wait_ok(pid_t child)
{
	int status;
	assert(child > 0 && waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

int main(int argc, char **argv)
{
	uint64_t entries[PAGES];
	if (argc == 3 && !strcmp(argv[1], "exec")) {
		assert(pread(atoi(argv[2]), entries, 8, 0) == 0);
		return 0;
	}
	int linux_guest = argc == 2 && !strcmp(argv[1], "linux");
	int fd = open_map();
	long page = sysconf(_SC_PAGESIZE);
	assert(page > 0);
	unsigned char *p = mmap(NULL, page * PAGES, PROT_READ | PROT_WRITE,
				MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	assert(p != MAP_FAILED);
	off_t base = (uintptr_t)p / page * 8;
	assert(pread(fd, entries, 7, base) == -1 && errno == EINVAL);
	assert(pread(fd, entries, 8, base + 1) == -1 && errno == EINVAL);
	assert(pread(fd, entries, 8, base) == 8 && !(entries[0] & PRESENT));
	p[0] = p[64 * page] = p[130 * page] = 17;
	assert(lseek(fd, base, SEEK_SET) == base);
	assert(read(fd, entries, sizeof(entries)) == sizeof(entries));
	for (int i = 0; i < PAGES; i++) {
		int present = i == 0 || i == 64 || i == 130;
		assert(!!(entries[i] & PRESENT) == present);
		if (!linux_guest)
			assert(entries[i] == (present ? PRESENT : 0));
	}
	assert(munmap(p, page * PAGES) == 0);
	assert(pread(fd, entries, 8, base) == 8 && !(entries[0] & PRESENT));
	assert(close(fd) == 0);

	pid_t child = fork();
	if (!child) {
		char descriptor[32];
		snprintf(descriptor, sizeof(descriptor), "%d", open_map());
		execl(argv[0], argv[0], "exec", descriptor, NULL);
		_exit(1);
	}
	wait_ok(child);
	char path[80];
	snprintf(path, sizeof(path), "/proc/%d/pagemap", getpid());
	child = fork();
	if (!child) {
		assert(setuid(1001) == 0);
		assert(open(path, O_RDONLY) == -1 && (errno == EACCES || errno == EPERM));
		_exit(0);
	}
	wait_ok(child);
	puts("PAGEMAP_PRESENCE_OK");
}
