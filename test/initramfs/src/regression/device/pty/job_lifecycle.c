// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pty.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
#include <termios.h>
#include <unistd.h>

static void require(int passed, const char *operation)
{
	if (!passed) {
		fprintf(stderr, "job_lifecycle: %s failed (errno %d)\n",
			operation, errno);
		_exit(1);
	}
}

static void send_byte(int fd, char byte)
{
	require(write(fd, &byte, 1) == 1, "write handshake or tty input");
}

static void receive_byte(int fd, char expected)
{
	char actual;

	require(read(fd, &actual, 1) == 1 && actual == expected,
		"read handshake");
}

static _Noreturn void run_shell(int slave, int notify)
{
	struct termios attributes;
	int ready[2], status;

	alarm(5);
	require(setsid() == getpid(), "setsid");
	require(ioctl(slave, TIOCSCTTY, 0) == 0, "attach slave");
	require(tcgetattr(slave, &attributes) == 0, "tcgetattr");
	attributes.c_lflag |= ISIG | ICANON;
	attributes.c_cc[VINTR] = 3;
	attributes.c_cc[VSUSP] = 26;
	require(tcsetattr(slave, TCSANOW, &attributes) == 0, "tcsetattr");
	signal(SIGTTOU, SIG_IGN);
	require(pipe(ready) == 0, "create readiness pipe");

	pid_t job = fork();
	require(job >= 0, "fork job");
	if (job == 0) {
		alarm(6);
		close(ready[0]);
		close(notify);
		require(setpgid(0, 0) == 0, "create job process group");
		signal(SIGTSTP, SIG_DFL);
		signal(SIGINT, SIG_DFL);
		send_byte(ready[1], 'r');
		close(ready[1]);
		for (;;)
			pause();
	}

	close(ready[1]);
	receive_byte(ready[0], 'r');
	close(ready[0]);
	require(tcsetpgrp(slave, job) == 0, "give terminal to job");
	require(tcgetpgrp(slave) == job, "read foreground process group");
	send_byte(notify, 'f');
	fprintf(stderr, "job_lifecycle: waiting for terminal stop\n");
	require(waitpid(job, &status, WUNTRACED) == job &&
			WIFSTOPPED(status) && WSTOPSIG(status) == SIGTSTP,
		"wait for terminal stop");
	require(tcsetpgrp(slave, getpgrp()) == 0, "restore shell foreground");
	require(tcsetpgrp(slave, job) == 0, "restore job foreground");
	require(kill(-job, SIGCONT) == 0, "continue job group");
	fprintf(stderr, "job_lifecycle: waiting for continued job\n");
	require(waitpid(job, &status, WCONTINUED) == job && WIFCONTINUED(status),
		"wait for continued job");
	send_byte(notify, 'c');
	fprintf(stderr, "job_lifecycle: waiting to reap interrupted job\n");
	require(waitpid(job, &status, 0) == job && WIFSIGNALED(status) &&
			WTERMSIG(status) == SIGINT,
		"reap job killed by terminal interrupt");
	require(tcsetpgrp(slave, getpgrp()) == 0, "return terminal to shell");
	require(waitpid(job, &status, WNOHANG) == -1 && errno == ECHILD,
		"job already reaped");
	_exit(0);
}

static void check_master_hangup(void)
{
	int master, slave, notify[2], status;

	alarm(6);
	require(openpty(&master, &slave, NULL, NULL, NULL) == 0,
		"openpty for hangup");
	require(pipe(notify) == 0, "create hangup coordination pipe");
	pid_t leader = fork();
	require(leader >= 0, "fork hangup session leader");
	if (leader == 0) {
		alarm(5);
		close(master);
		close(notify[0]);
		require(setsid() == getpid(), "setsid for hangup");
		require(ioctl(slave, TIOCSCTTY, 0) == 0, "attach hangup slave");
		require(signal(SIGHUP, SIG_DFL) != SIG_ERR, "set hangup disposition");
		send_byte(notify[1], 'h');
		for (;;)
			pause();
	}
	close(slave);
	close(notify[1]);
	receive_byte(notify[0], 'h');
	close(notify[0]);
	require(close(master) == 0, "close hangup master");
	require(waitpid(leader, &status, 0) == leader && WIFSIGNALED(status) &&
			WTERMSIG(status) == SIGHUP,
		"hangup signals the session leader");
}

int main(void)
{
	int master, slave, notify[2], status;
	char name[256];

	alarm(6);
	require(openpty(&master, &slave, name, NULL, NULL) == 0, "openpty");
	require(pipe(notify) == 0, "create coordination pipe");
	pid_t shell = fork();
	require(shell >= 0, "fork shell");
	if (shell == 0) {
		close(master);
		close(notify[0]);
		run_shell(slave, notify[1]);
	}
	close(slave);
	close(notify[1]);
	receive_byte(notify[0], 'f');
	send_byte(master, 26);
	receive_byte(notify[0], 'c');
	send_byte(master, 3);
	require(waitpid(shell, &status, 0) == shell && WIFEXITED(status) &&
			WEXITSTATUS(status) == 0,
		"reap shell");
	close(notify[0]);
	close(master);
	require(access(name, F_OK) == -1 && errno == ENOENT, "reclaim PTY node");
	check_master_hangup();
	puts("job_lifecycle PASS");
	return 0;
}
