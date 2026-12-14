// SPDX-License-Identifier: MPL-2.0
// Run in an isolated guest with a writable cgroup2 root.
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static int linux_guest;

static unsigned groups(void)
{
	char full[4096], partial[4096], name[64], controllers[512];
	int fd = open("/proc/cgroups", O_RDONLY);
	assert(fd >= 0);
	ssize_t n = read(fd, full, sizeof(full) - 1);
	assert(n > 0 && n < sizeof(full) - 1);
	full[n] = 0;
	assert(lseek(fd, 0, SEEK_SET) == 0);
	ssize_t offset = 0;
	while (offset < n) {
		ssize_t r = read(fd, partial + offset, 7);
		assert(r > 0);
		offset += r;
	}
	assert(offset == n && !memcmp(partial, full, n));
	assert(!read(fd, partial, 1) && !close(fd));

	FILE *input = fopen("cgroup.controllers", "r");
	assert(input && fgets(controllers, sizeof(controllers), input));
	assert(!fclose(input));
	char *save, *line = strtok_r(full, "\n", &save);
	assert(line && !strcmp(line, "#subsys_name\thierarchy\tnum_cgroups\tenabled"));
	unsigned count = 0, rows = 0;
	char *next = strtok(controllers, " \t\n");
	while ((line = strtok_r(NULL, "\n", &save))) {
		unsigned hierarchy, total, enabled;
		assert(sscanf(line, "%63s %u %u %u", name, &hierarchy, &total, &enabled) == 4);
		if (!linux_guest) {
			assert(next && !strcmp(next, name));
			assert(enabled == 1 && hierarchy == 0);
			next = strtok(NULL, " \t\n");
		}
		// A Linux build may omit controllers without a v1 interface.
		if (!enabled || hierarchy)
			continue;
		assert(total && (!rows || count == total));
		count = total;
		rows++;
	}
	assert(rows && (linux_guest || (!next && rows == 4)));
	return count;
}

static void expect_groups(unsigned expected)
{
	// Linux may defer dropping the final reference after rmdir.
	for (int i = 0; i < 100; i++) {
		if (groups() == expected)
			return;
		usleep(10000);
	}
	fprintf(stderr, "expected %u groups, found %u\n", expected, groups());
	abort();
}

int main(int argc, char **argv)
{
	linux_guest = argc > 1 && !strcmp(argv[1], "linux");
	assert(!chdir("/sys/fs/cgroup"));
	unsigned start = groups();
	assert(!mkdir("counts", 0755));
	assert(mkdir("counts", 0755) == -1 && errno == EEXIST);
	expect_groups(start + 1);
	assert(!mkdir("counts/child", 0755));
	assert(rmdir("counts") == -1);
	expect_groups(start + 2);
	assert(!rmdir("counts/child"));
	expect_groups(start + 1);
	assert(!rmdir("counts"));
	expect_groups(start);
	printf("GROUP_COUNTS_PASS base=%u changes=1,2,1,0 short_reads=7\n", start);
}
