// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(e)                                                        \
	do {                                                            \
		if (!(e)) {                                             \
			fprintf(stderr, "lease line %d: %s errno=%d\n", \
				__LINE__, #e, errno);                   \
			exit(1);                                        \
		}                                                       \
	} while (0)

static sigset_t mask;

static void notice(int fd)
{
	siginfo_t info = { 0 };
	struct timespec timeout = { .tv_sec = 2 };
	CHECK(sigtimedwait(&mask, &info, &timeout) == SIGRTMIN + 3);
	CHECK(info.si_fd == fd && info.si_code == POLL_MSG);
}

static void set_signal(int fd)
{
	CHECK(fcntl(fd, F_SETSIG, SIGRTMIN + 3) == 0);
}

int main(void)
{
	char path[] = "/tmp/lease-case-XXXXXX";
	struct stat st;
	setbuf(stdout, NULL);
	alarm(12);
	sigemptyset(&mask);
	sigaddset(&mask, SIGRTMIN + 3);
	sigaddset(&mask, SIGIO);
	CHECK(sigprocmask(SIG_BLOCK, &mask, NULL) == 0);

	int fd = mkstemp(path);
	CHECK(fd >= 0 && write(fd, "xyz", 3) == 3);
	CHECK(fcntl(fd, F_GETLEASE) == F_UNLCK);
	CHECK(fcntl(fd, F_SETLEASE, F_UNLCK) == -1 && errno == EAGAIN);
	CHECK(fcntl(fd, F_SETLEASE, F_RDLCK) == -1 && errno == EAGAIN);
	CHECK(fchmod(fd, 0700) == 0);
	pid_t child = fork();
	CHECK(child >= 0);
	if (!child) {
		execl(path, path, (char *)NULL);
		_exit(errno == ETXTBSY ? 0 : 1);
	}
	int status;
	CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	      WEXITSTATUS(status) == 0);
	CHECK(open("/proc/self/exe", O_WRONLY) == -1 && errno == ETXTBSY);
	CHECK(close(fd) == 0);
	puts("LEASE_EXEC_PASS");

	fd = open(path, O_RDONLY);
	int other = open(path, O_RDONLY);
	CHECK(fd >= 0 && other >= 0);
	CHECK(fcntl(fd, F_SETLEASE, F_WRLCK) == -1 && errno == EAGAIN);
	CHECK(fcntl(fd, F_SETLEASE, F_RDLCK) == 0);
	CHECK(fcntl(other, F_SETLEASE, F_RDLCK) == 0);
	CHECK(close(other) == 0);
	int alias = dup(fd);
	CHECK(alias >= 0 && fcntl(alias, F_GETLEASE) == F_RDLCK);
	set_signal(fd);
	CHECK(open(path, O_WRONLY | O_NONBLOCK | O_TRUNC) == -1 &&
	      errno == EAGAIN);
	notice(fd);
	CHECK(fstat(fd, &st) == 0 && st.st_size == 3);
	CHECK(fcntl(alias, F_GETLEASE) == F_UNLCK);
	CHECK(close(fd) == 0);
	CHECK(open(path, O_WRONLY | O_NONBLOCK) == -1 && errno == EAGAIN);
	CHECK(fcntl(alias, F_SETLEASE, F_UNLCK) == 0);
	CHECK(close(alias) == 0);
	puts("LEASE_READ_PASS");

	fd = open(path, O_RDONLY);
	CHECK(fd >= 0);
	set_signal(fd);
	CHECK(fcntl(fd, F_SETLEASE, F_WRLCK) == 0);
	CHECK(fcntl(fd, F_GETLEASE) == F_WRLCK);
	CHECK(open(path, O_RDONLY | O_NONBLOCK) == -1 && errno == EAGAIN);
	notice(fd);
	CHECK(fcntl(fd, F_GETLEASE) == F_RDLCK);
	CHECK(fcntl(fd, F_SETLEASE, F_RDLCK) == 0);
	other = open(path, O_RDONLY | O_NONBLOCK);
	CHECK(other >= 0 && close(other) == 0);
	puts("LEASE_DOWNGRADE_PASS");

	child = fork();
	CHECK(child >= 0);
	if (!child) {
		close(fd);
		alarm(5);
		int writer = open(path, O_WRONLY);
		_exit(writer >= 0 && close(writer) == 0 ? 0 : 1);
	}
	notice(fd);
	CHECK(fcntl(fd, F_SETLEASE, F_UNLCK) == 0);
	CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	      WEXITSTATUS(status) == 0);
	CHECK(close(fd) == 0 && unlink(path) == 0);
	puts("LEASE_WAKE_PASS");
	return 0;
}
