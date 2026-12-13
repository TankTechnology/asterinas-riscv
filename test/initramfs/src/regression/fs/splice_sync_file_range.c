// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include "../common/test.h"

#include <errno.h>
#include <fcntl.h>
#include <string.h>
#include <sys/types.h>
#include <unistd.h>

#define TEST_FILE "/tmp/splice-sync-file-range-test"

static void reset_file(void)
{
	int fd = CHECK(open(TEST_FILE, O_CREAT | O_TRUNC | O_RDWR, 0644));
	CHECK_WITH(write(fd, "hello world", 11), _ret == 11);
	CHECK(close(fd));
}

FN_TEST(sync_file_range_checks)
{
	reset_file();

	int fd = CHECK(open(TEST_FILE, O_RDWR));
	// `SYNC_FILE_RANGE_WRITE` is a hint; the whole file is flushed.
	TEST_SUCC(sync_file_range(fd, 0, 11, SYNC_FILE_RANGE_WRITE));
	// Unknown flag bits are rejected.
	TEST_ERRNO(sync_file_range(fd, 0, 11, 0x80), EINVAL);
	CHECK(close(fd));

	// Linux accepts read-only descriptors even with the writeback hint.
	int ro = CHECK(open(TEST_FILE, O_RDONLY));
	TEST_SUCC(sync_file_range(ro, 0, 11, 0));
	TEST_SUCC(sync_file_range(ro, 0, 11, SYNC_FILE_RANGE_WAIT_BEFORE |
					      SYNC_FILE_RANGE_WRITE |
					      SYNC_FILE_RANGE_WAIT_AFTER));
	CHECK(close(ro));
}
END_TEST()

FN_TEST(splice_requires_a_pipe)
{
	reset_file();

	int in = CHECK(open(TEST_FILE, O_RDONLY));
	int out = CHECK(open(TEST_FILE, O_WRONLY));

	// Neither side is a pipe.
	TEST_ERRNO(splice(in, NULL, out, NULL, 1, 0), EINVAL);
	// A zero-length request succeeds before the pipe check.
	TEST_RES(splice(in, NULL, out, NULL, 0, 0), _ret == 0);

	CHECK(close(in));
	CHECK(close(out));
}
END_TEST()

FN_TEST(splice_file_to_pipe)
{
	reset_file();

	int in = CHECK(open(TEST_FILE, O_RDONLY));
	int pipefd[2];
	CHECK(pipe(pipefd));

	TEST_RES(splice(in, NULL, pipefd[1], NULL, 5, 0), _ret == 5);

	char buffer[16] = { 0 };
	CHECK_WITH(read(pipefd[0], buffer, sizeof(buffer)), _ret == 5);
	CHECK_WITH(memcmp(buffer, "hello", 5), _ret == 0);
	// The NULL offset advances the input file position.
	CHECK_WITH(lseek(in, 0, SEEK_CUR), _ret == 5);

	// The rest of the file, then EOF.
	TEST_RES(splice(in, NULL, pipefd[1], NULL, 100, 0), _ret == 6);
	memset(buffer, 0, sizeof(buffer));
	CHECK_WITH(read(pipefd[0], buffer, sizeof(buffer)), _ret == 6);
	CHECK_WITH(memcmp(buffer, " world", 6), _ret == 0);
	TEST_RES(splice(in, NULL, pipefd[1], NULL, 100, 0), _ret == 0);

	CHECK(close(in));
	CHECK(close(pipefd[0]));
	CHECK(close(pipefd[1]));
}
END_TEST()

FN_TEST(splice_pipe_to_file)
{
	int pipefd[2];
	CHECK(pipe(pipefd));
	CHECK_WITH(write(pipefd[1], "HELLO", 5), _ret == 5);

	int out = CHECK(open(TEST_FILE, O_CREAT | O_TRUNC | O_RDWR, 0644));
	TEST_RES(splice(pipefd[0], NULL, out, NULL, 5, 0), _ret == 5);

	char buffer[8] = { 0 };
	CHECK_WITH(pread(out, buffer, 5, 0), _ret == 5);
	CHECK_WITH(memcmp(buffer, "HELLO", 5), _ret == 0);
	// The NULL offset advances the output file position.
	CHECK_WITH(lseek(out, 0, SEEK_CUR), _ret == 5);

	CHECK(close(out));
	CHECK(close(pipefd[0]));
	CHECK(close(pipefd[1]));
}
END_TEST()

FN_TEST(splice_offsets)
{
	reset_file();

	// An explicit input offset reads from there and leaves the file
	// position untouched.
	int pipefd[2];
	CHECK(pipe(pipefd));
	int in = CHECK(open(TEST_FILE, O_RDONLY));
	loff_t in_offset = 6;
	TEST_RES(splice(in, &in_offset, pipefd[1], NULL, 5, 0), _ret == 5);
	CHECK_WITH(in_offset, _ret == 11);
	CHECK_WITH(lseek(in, 0, SEEK_CUR), _ret == 0);

	char buffer[8] = { 0 };
	CHECK_WITH(read(pipefd[0], buffer, 5), _ret == 5);
	CHECK_WITH(memcmp(buffer, "world", 5), _ret == 0);

	// An explicit output offset writes there and leaves the file position
	// untouched.
	int pipe2fd[2];
	CHECK(pipe(pipe2fd));
	CHECK_WITH(write(pipe2fd[1], "XYZ", 3), _ret == 3);
	int out = CHECK(open(TEST_FILE, O_RDWR));
	loff_t out_offset = 1;
	TEST_RES(splice(pipe2fd[0], NULL, out, &out_offset, 3, 0), _ret == 3);
	CHECK_WITH(out_offset, _ret == 4);
	CHECK_WITH(lseek(out, 0, SEEK_CUR), _ret == 0);
	memset(buffer, 0, sizeof(buffer));
	CHECK_WITH(pread(out, buffer, 3, 1), _ret == 3);
	CHECK_WITH(memcmp(buffer, "XYZ", 3), _ret == 0);

	// A pipe has no file offset to give.
	loff_t pipe_offset = 0;
	TEST_ERRNO(splice(pipe2fd[0], &pipe_offset, out, NULL, 1, 0), ESPIPE);
	TEST_ERRNO(splice(in, NULL, pipefd[1], &pipe_offset, 1, 0), ESPIPE);

	CHECK(close(in));
	CHECK(close(out));
	CHECK(close(pipefd[0]));
	CHECK(close(pipefd[1]));
	CHECK(close(pipe2fd[0]));
	CHECK(close(pipe2fd[1]));
}
END_TEST()
