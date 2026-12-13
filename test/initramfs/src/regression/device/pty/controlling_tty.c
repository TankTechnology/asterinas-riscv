// SPDX-License-Identifier: MPL-2.0

#define _XOPEN_SOURCE 600
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
#include <termios.h>
#include <unistd.h>

static int checks_failed;

static void check(int passed, const char *what)
{
	if (passed)
		return;
	fprintf(stderr, "%s: errno=%d\n", what, errno);
	++checks_failed;
}

static void check_no_tty(const char *where)
{
	int fd = open("/dev/tty", O_RDWR);

	check(fd == -1 && errno == ENXIO, where);
	if (fd >= 0)
		close(fd);
}

static int exercise(int flags, int explicit_attach)
{
	checks_failed = 0;
	alarm(5);
	signal(SIGHUP, SIG_IGN);
	pid_t sid = setsid();
	if (sid == -1) {
		perror("setsid");
		return 1;
	}
	check_no_tty("new session has no controlling terminal");

	int master = posix_openpt(O_RDWR | O_NOCTTY);
	if (master < 0 || grantpt(master) < 0) {
		perror("allocate PTY");
		return 1;
	}
	char *path = ptsname(master);
	if (path == NULL) {
		perror("ptsname");
		return 1;
	}
	int locked = open(path, O_RDWR);
	check(locked == -1 && errno == EIO, "locked slave returns EIO");
	if (locked >= 0)
		close(locked);
	if (unlockpt(master) < 0) {
		perror("unlockpt");
		return 1;
	}

	int slave = open(path, flags);
	if (slave < 0) {
		perror("open unlocked slave");
		return 1;
	}
	if (flags == O_WRONLY || explicit_attach)
		check_no_tty("slave open leaves session unattached");
	if (explicit_attach)
		check(ioctl(slave, TIOCSCTTY, 0) == 0, "explicit TIOCSCTTY");
	if (flags != O_WRONLY) {
		int tty = open("/dev/tty", O_RDWR);
		check(tty >= 0, "open controlling /dev/tty");
		if (tty >= 0) {
			check(tcgetsid(tty) == sid, "controlling session ID");
			check(tcgetpgrp(tty) == getpgrp(), "initial foreground group");
			close(tty);
		}
	}
	close(slave);
	close(master);
	return checks_failed != 0;
}

int main(void)
{
	const struct {
		const char *name;
		int flags, explicit_attach;
	} cases[] = {
		{ "readable-open", O_RDWR, 0 },
		{ "noctty-then-ioctl", O_RDWR | O_NOCTTY, 1 },
		{ "write-only-open", O_WRONLY, 0 },
	};
	int failed = 0;

	for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); ++i) {
		pid_t child = fork();
		int status;

		if (child == 0)
			_exit(exercise(cases[i].flags, cases[i].explicit_attach));
		if (child < 0 || waitpid(child, &status, 0) != child) {
			perror("fork/waitpid");
			return 1;
		}
		int passed = WIFEXITED(status) && WEXITSTATUS(status) == 0;
		fprintf(stderr, "controlling_tty %s %s\n", cases[i].name,
			passed ? "PASS" : "FAIL");
		failed |= !passed;
	}
	return failed;
}
