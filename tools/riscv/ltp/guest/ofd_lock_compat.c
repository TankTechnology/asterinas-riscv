// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(condition)                                                       \
	do {                                                                   \
		if (!(condition)) {                                            \
			fprintf(stderr, "line %d: %s (errno=%d)\n", __LINE__,  \
				#condition, errno);                           \
			exit(EXIT_FAILURE);                                    \
		}                                                              \
	} while (0)

static char path[] = "./ofd-lock.XXXXXX";

static struct flock whole_file(int type)
{
	return (struct flock){ .l_type = type, .l_whence = SEEK_SET };
}

static void lock_range(int fd, int command, int type)
{
	struct flock lock = whole_file(type);
	CHECK(fcntl(fd, command, &lock) == 0);
}

static void assert_conflict(int fd, int command, short expected_type, pid_t pid)
{
	struct flock lock = whole_file(F_WRLCK);
	CHECK(fcntl(fd, command, &lock) == 0);
	CHECK(lock.l_type == expected_type);
	if (expected_type != F_UNLCK)
		CHECK(lock.l_pid == pid);
}

static void assert_contended(int fd, int command)
{
	struct flock lock = whole_file(F_WRLCK);
	CHECK(fcntl(fd, command, &lock) == -1);
	CHECK(errno == EAGAIN || errno == EACCES);
}

static void cleanup(void)
{
	unlink(path);
}

int main(void)
{
	alarm(12);
	if (getenv("TMPDIR") != NULL)
		CHECK(chdir(getenv("TMPDIR")) == 0);
	int original = mkstemp(path);
	CHECK(original >= 0);
	CHECK(atexit(cleanup) == 0);
	int separate = open(path, O_RDWR | O_CLOEXEC);
	int duplicate = dup(original);
	CHECK(separate >= 0 && duplicate >= 0);

	lock_range(original, F_OFD_SETLK, F_WRLCK);
	assert_conflict(duplicate, F_OFD_GETLK, F_UNLCK, 0);
	assert_conflict(separate, F_OFD_GETLK, F_WRLCK, -1);
	assert_contended(separate, F_OFD_SETLK);
	CHECK(close(original) == 0);
	assert_contended(separate, F_OFD_SETLK);

	// Classic and open-description locks conflict even in the same process.
	assert_conflict(duplicate, F_GETLK, F_WRLCK, -1);
	assert_contended(duplicate, F_SETLK);
	lock_range(duplicate, F_OFD_SETLK, F_UNLCK);
	lock_range(separate, F_SETLK, F_WRLCK);
	assert_conflict(duplicate, F_OFD_GETLK, F_WRLCK, getpid());
	assert_contended(duplicate, F_OFD_SETLK);
	lock_range(separate, F_SETLK, F_UNLCK);

	struct flock invalid = whole_file(F_RDLCK);
	invalid.l_pid = getpid();
	CHECK(fcntl(duplicate, F_OFD_GETLK, &invalid) == -1 && errno == EINVAL);
	CHECK(fcntl(duplicate, F_OFD_SETLK, &invalid) == -1 && errno == EINVAL);
	int readonly = open(path, O_RDONLY | O_CLOEXEC);
	CHECK(readonly >= 0);
	struct flock write_lock = whole_file(F_WRLCK);
	CHECK(fcntl(readonly, F_OFD_SETLK, &write_lock) == -1 && errno == EBADF);
	CHECK(close(readonly) == 0);

	// A forked descriptor keeps the lock after the parent closes its copy.
	lock_range(duplicate, F_OFD_SETLK, F_WRLCK);
	int barrier[2];
	CHECK(pipe(barrier) == 0);
	pid_t child = fork();
	CHECK(child >= 0);
	if (child == 0) {
		alarm(6);
		close(barrier[1]);
		char ready;
		if (read(barrier[0], &ready, 1) != 1 || close(duplicate) != 0)
			_exit(1);
		_exit(0);
	}
	CHECK(close(barrier[0]) == 0);
	CHECK(close(duplicate) == 0);
	assert_contended(separate, F_OFD_SETLK);
	CHECK(write(barrier[1], "x", 1) == 1);
	CHECK(close(barrier[1]) == 0);
	int status;
	CHECK(waitpid(child, &status, 0) == child);
	CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
	lock_range(separate, F_OFD_SETLKW, F_WRLCK);
	CHECK(close(separate) == 0);

	puts("OFD_LOCK_COMPAT_PASS cases=4");
	return 0;
}
