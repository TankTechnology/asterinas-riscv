// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include "../common/test.h"

#include <errno.h>
#include <fcntl.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/types.h>
#include <unistd.h>

#define TEST_FILE "/tmp/splice-sync-file-range-test"

static void reset_file(void)
{
	int fd = CHECK(open(TEST_FILE, O_CREAT | O_TRUNC | O_RDWR, 0644));
	CHECK_WITH(write(fd, "hello world", 11), _ret == 11);
	CHECK(close(fd));
}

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

FN_TEST(splice_validation_preserves_input)
{
	int pipefd[2];
	CHECK(pipe(pipefd));
	int event = CHECK(eventfd(0, EFD_NONBLOCK));
	CHECK_WITH(write(pipefd[1], "x", 1), _ret == 1);
	TEST_ERRNO(splice(pipefd[0], NULL, event, NULL, 1, 0), EINVAL);
	TEST_ERRNO(splice(pipefd[0], NULL, pipefd[1], NULL, 1,
			  SPLICE_F_NONBLOCK),
		   EINVAL);
	reset_file();
	int out = CHECK(open(TEST_FILE, O_WRONLY | O_APPEND));
	TEST_ERRNO(splice(pipefd[0], NULL, out, NULL, 1, 0), EINVAL);
	char byte = 0;
	TEST_RES(read(pipefd[0], &byte, 1), _ret == 1 && byte == 'x');
	CHECK(close(out));
	CHECK(close(event));
	CHECK(close(pipefd[0]));
	CHECK(close(pipefd[1]));
	CHECK(unlink(TEST_FILE));
}
END_TEST()

FN_TEST(splice_full_pipe_preserves_input)
{
	int src[2], dst[2];
	CHECK(pipe2(src, O_DIRECT));
	CHECK(pipe2(dst, O_NONBLOCK));
	char page[4096] = { 0 };
	int capacity = CHECK(fcntl(dst[1], F_GETPIPE_SZ));
	for (int i = 0; i < capacity; i += sizeof(page))
		CHECK_WITH(write(dst[1], page, sizeof(page)),
			   _ret == sizeof(page));
	CHECK_WITH(write(src[1], "abcd", 4), _ret == 4);
	TEST_ERRNO(splice(src[0], NULL, dst[1], NULL, 2, SPLICE_F_NONBLOCK),
		   EAGAIN);
	reset_file();
	int fd = CHECK(open(TEST_FILE, O_RDONLY));
	TEST_ERRNO(splice(fd, NULL, dst[1], NULL, 2, SPLICE_F_NONBLOCK),
		   EAGAIN);
	TEST_RES(lseek(fd, 0, SEEK_CUR), _ret == 0);
	CHECK(close(fd));
	CHECK(unlink(TEST_FILE));

	for (int i = 0; i < capacity; i += sizeof(page))
		CHECK_WITH(read(dst[0], page, sizeof(page)),
			   _ret == sizeof(page));
	TEST_RES(splice(src[0], NULL, dst[1], NULL, 2, SPLICE_F_NONBLOCK),
		 _ret == 2);
	TEST_RES(read(dst[0], page, sizeof(page)), _ret == 2);
	TEST_RES(memcmp(page, "ab", 2), _ret == 0);
	CHECK(close(src[1]));
	TEST_RES(read(src[0], page, sizeof(page)), _ret == 2);
	TEST_RES(memcmp(page, "cd", 2), _ret == 0);
	CHECK(close(src[0]));
	CHECK(close(dst[0]));
	CHECK(close(dst[1]));
}
END_TEST()
