// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <unistd.h>

#include "../../common/test.h"

FN_TEST(file_advice_requires_valid_range_and_descriptor)
{
	char path[] = "/tmp/asterinas-fadvise.XXXXXX";
	int file = TEST_SUCC(mkstemp(path));
	int path_only = TEST_SUCC(open(path, O_PATH));
	TEST_SUCC(unlink(path));
	int pipe_fds[2];
	TEST_SUCC(pipe(pipe_fds));

	TEST_RES(posix_fadvise(file, 0, 0, POSIX_FADV_NORMAL), _ret == 0);
	TEST_RES(posix_fadvise(file, -1, 0, POSIX_FADV_NORMAL), _ret == EINVAL);
	TEST_RES(posix_fadvise(file, 0, -1, POSIX_FADV_NORMAL), _ret == EINVAL);
	TEST_RES(posix_fadvise(path_only, 0, 0, POSIX_FADV_NORMAL), _ret == EBADF);
	TEST_RES(posix_fadvise(pipe_fds[0], 0, 0, POSIX_FADV_NORMAL), _ret == ESPIPE);
	TEST_RES(posix_fadvise(-1, 0, 0, -1), _ret == EBADF);

	TEST_SUCC(close(pipe_fds[1]));
	TEST_SUCC(close(pipe_fds[0]));
	TEST_SUCC(close(path_only));
	TEST_SUCC(close(file));
}
END_TEST()
