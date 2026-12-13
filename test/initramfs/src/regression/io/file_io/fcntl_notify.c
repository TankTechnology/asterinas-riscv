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

#define CHECK(e)                                                       \
	do {                                                           \
		if (!(e)) {                                            \
			fprintf(stderr, "FAIL line %d: %s errno=%d\n", \
				__LINE__, #e, errno);                  \
			exit(1);                                       \
		}                                                      \
	} while (0)
static sigset_t set;
static int signum;

static void receive(int signo, int fd)
{
	siginfo_t info = { 0 };
	struct timespec timeout = { .tv_nsec = signo ? 250000000 : 5000000 };
	int got = sigtimedwait(&set, &info, &timeout);
	if (!signo) {
		CHECK(got < 0 && errno == EAGAIN);
		return;
	}
	CHECK(got == signo);
	if (signo == signum) {
		CHECK(info.si_fd == fd && info.si_code == POLL_MSG);
	}
}

static void touch(const char *path)
{
	int fd = open(path, O_CREAT | O_EXCL | O_WRONLY, 0600);
	CHECK(fd >= 0);
	CHECK(close(fd) == 0);
}

int main(void)
{
	char root[] = "/tmp/dnotify-case-XXXXXX";
	signum = SIGRTMIN + 2;
	sigemptyset(&set);
	sigaddset(&set, SIGIO);
	sigaddset(&set, signum);
	CHECK(sigprocmask(SIG_BLOCK, &set, NULL) == 0);
	CHECK(mkdtemp(root) && chdir(root) == 0);
	CHECK(mkdir("a", 0700) == 0 && mkdir("b", 0700) == 0);
	int d = open("a", O_DIRECTORY | O_RDONLY);
	int other = open("a", O_DIRECTORY | O_RDONLY);
	int path = open("a", O_DIRECTORY | O_PATH);
	int reg = open("file", O_CREAT | O_RDWR, 0600);
	CHECK(d >= 0 && other >= 0 && path >= 0 && reg >= 0);
	CHECK(fcntl(reg, F_NOTIFY, DN_CREATE) < 0 && errno == ENOTDIR);
	CHECK(fcntl(reg, F_NOTIFY, 0) == 0);
	CHECK(fcntl(path, F_NOTIFY, DN_CREATE) < 0 && errno == EBADF);
	CHECK(fcntl(-1, F_NOTIFY, 0) < 0 && errno == EBADF);
	puts("PASS descriptor and zero-mask semantics");
	CHECK(fcntl(d, F_NOTIFY, DN_CREATE) == 0);
	CHECK(fcntl(d, F_GETOWN) == getpid());
	touch("a/first");
	receive(SIGIO, d);
	touch("a/second");
	receive(0, -1);
	puts("PASS default SIGIO and one-shot");
	int alias = dup(d);
	CHECK(alias >= 0 && fcntl(d, F_SETSIG, signum) == 0);
	CHECK(fcntl(d, F_NOTIFY, DN_CREATE | DN_MULTISHOT) == 0);
	CHECK(fcntl(alias, F_NOTIFY, DN_DELETE) == 0);
	CHECK(chmod("a/first", 0660) == 0);
	receive(0, -1);
	touch("a/third");
	receive(signum, alias);
	CHECK(unlink("a/third") == 0);
	receive(signum, alias);
	CHECK(rename("a/first", "b/moved") == 0);
	receive(signum, alias);
	CHECK(rename("b/moved", "a/first") == 0);
	receive(signum, alias);
	puts("PASS cumulative masks, latest fd, and moved-in/out events");
	CHECK(close(other) == 0);
	pid_t pid = fork();
	CHECK(pid >= 0);
	if (!pid)
		_exit(close(d) == 0 && close(alias) == 0 ? 0 : 1);
	int status = 0;
	CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) &&
	      WEXITSTATUS(status) == 0);
	touch("a/fourth");
	receive(signum, alias);
	CHECK(close(d) == 0);
	touch("a/fifth");
	receive(0, -1);
	puts("PASS other-description and forked-file-table isolation, duplicate close");
	CHECK(fcntl(alias, F_NOTIFY, DN_ATTRIB | DN_MULTISHOT) == 0);
	CHECK(chmod("a", 0710) == 0);
	receive(signum, alias);
	CHECK(fcntl(alias, F_NOTIFY, DN_MULTISHOT) == 0);
	CHECK(chmod("a", 0700) == 0);
	receive(0, -1);
	puts("PASS directory self attribute and multishot-only cancellation");
	CHECK(fcntl(alias, F_NOTIFY, DN_RENAME | DN_MULTISHOT) == 0);
	CHECK(rename("a/first", "a/local") == 0);
	receive(signum, alias);
	receive(0, -1);
	CHECK(rename("a/local", "b/remote") == 0);
	receive(0, -1);
	CHECK(fcntl(alias, F_NOTIFY, 0) == 0);
	puts("PASS same-parent rename only");
	int io = open("a/second", O_RDWR);
	CHECK(io >= 0);
	CHECK(fcntl(alias, F_NOTIFY, DN_ACCESS | DN_MODIFY | DN_MULTISHOT) ==
	      0);
	CHECK(write(io, "x", 1) == 1);
	receive(signum, alias);
	char x;
	CHECK(pread(io, &x, 1, 0) == 1 && x == 'x');
	receive(signum, alias);
	CHECK(close(alias) == 0 && close(io) == 0 && close(path) == 0 &&
	      close(reg) == 0);
	CHECK(unlink("a/second") == 0 && unlink("a/fourth") == 0 &&
	      unlink("a/fifth") == 0);
	CHECK(unlink("b/remote") == 0 && unlink("file") == 0 &&
	      rmdir("a") == 0 && rmdir("b") == 0);
	CHECK(chdir("/") == 0 && rmdir(root) == 0);
	puts("PASS child access and modify; directory-notify suite complete");
	return 0;
}
