// SPDX-License-Identifier: MPL-2.0

#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include "../../common/test.h"

FN_TEST(schedstat_record)
{
	char first[128] = { 0 };
	char next[128] = { 0 };
	int fd = open("/proc/self/schedstat", O_RDONLY);
	TEST_RES(fd, _ret >= 0);
	if (fd < 0)
		return;

	ssize_t size = read(fd, first, sizeof(first) - 1);
	TEST_RES(size, _ret > 0 && first[_ret - 1] == '\n');

	// Let the counters grow before asking for EOF on the same descriptor.
	struct timespec start, now;
	int rc = clock_gettime(CLOCK_MONOTONIC, &start);
	TEST_RES(rc, _ret == 0);
	if (rc < 0)
		goto out;
	do {
		rc = clock_gettime(CLOCK_MONOTONIC, &now);
		if (rc < 0) {
			TEST_RES(rc, _ret == 0);
			goto out;
		}
	} while ((now.tv_sec - start.tv_sec) * 1000000000L +
			 now.tv_nsec - start.tv_nsec < 200000000L);

	TEST_RES(read(fd, next, sizeof(next)), _ret == 0);
	TEST_RES(lseek(fd, 0, SEEK_SET), _ret == 0);
	TEST_RES(read(fd, next, sizeof(next) - 1), _ret > 0);
	TEST_RES(strcmp(first, next), _ret != 0);
out:
	TEST_SUCC(close(fd));
}
END_TEST()
