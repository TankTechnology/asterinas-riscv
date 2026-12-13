// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE

#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(condition)                                                      \
	do {                                                                  \
		if (!(condition)) {                                           \
			fprintf(stderr, "line %d: %s (errno=%d)\n", __LINE__, \
				#condition, errno);                          \
			exit(EXIT_FAILURE);                                   \
		}                                                             \
	} while (0)

static void send_byte(int fd)
{
	CHECK(write(fd, "x", 1) == 1);
}

static void receive_byte(int fd)
{
	char byte;
	CHECK(read(fd, &byte, 1) == 1 && byte == 'x');
}

static void assert_empty(const siginfo_t *info)
{
	CHECK(info->si_signo == 0 && info->si_errno == 0 && info->si_code == 0);
	CHECK(info->si_pid == 0 && info->si_status == 0 && info->si_uid == 0);
}

static long raw_waitid(idtype_t which, id_t id, siginfo_t *info, int options,
		       struct rusage *rusage)
{
	return syscall(SYS_waitid, which, id, info, options, rusage);
}

static void test_exec_and_wait(const char *self)
{
	int child_to_parent[2], parent_to_child[2];
	CHECK(pipe(child_to_parent) == 0 && pipe(parent_to_child) == 0);
	pid_t child = fork();
	CHECK(child >= 0);
	if (child == 0) {
		alarm(10);
		close(child_to_parent[0]);
		close(parent_to_child[1]);
		execl("/proc/self/no-such-executable", "missing", NULL);
		CHECK(errno == ENOENT);
		send_byte(child_to_parent[1]);
		receive_byte(parent_to_child[0]);

		char ready[16], release[16];
		snprintf(ready, sizeof(ready), "%d", child_to_parent[1]);
		snprintf(release, sizeof(release), "%d", parent_to_child[0]);
		execl(self, self, ready, release, NULL);
		perror("re-exec");
		_exit(127);
	}

	close(child_to_parent[1]);
	close(parent_to_child[0]);
	receive_byte(child_to_parent[0]);
	CHECK(setpgid(child, getpgrp()) == 0);
	fputs("PROCESS_WAIT_PHASE fork and failed exec\n", stderr);

	siginfo_t info;
	memset(&info, 0x5a, sizeof(info));
	CHECK(raw_waitid(P_PGID, 0, &info, WEXITED | WNOHANG, NULL) == 0);
	assert_empty(&info);

	send_byte(parent_to_child[1]);
	receive_byte(child_to_parent[0]);
	CHECK(setpgid(child, getpgrp()) == -1 && errno == EACCES);
	fputs("PROCESS_WAIT_PHASE successful exec\n", stderr);

	struct rusage usage;
	memset(&info, 0x5a, sizeof(info));
	memset(&usage, 0x5a, sizeof(usage));
	CHECK(raw_waitid(P_PID, child, &info, WEXITED | WNOHANG, &usage) == 0);
	assert_empty(&info);
	CHECK(usage.ru_utime.tv_sec == 0x5a5a5a5a5a5a5a5aL);

	send_byte(parent_to_child[1]);
	close(child_to_parent[0]);
	close(parent_to_child[1]);
	CHECK(raw_waitid(P_PGID, 0, &info, WEXITED | WNOWAIT, &usage) == 0);
	CHECK(info.si_pid == child && info.si_code == CLD_EXITED && info.si_status == 19);
	CHECK(usage.ru_utime.tv_sec >= 0 && usage.ru_utime.tv_sec < 10);
	CHECK(usage.ru_stime.tv_usec >= 0 && usage.ru_stime.tv_usec < 1000000);
	CHECK(raw_waitid(P_PID, child, &info, WSTOPPED | WNOHANG, NULL) == -1);
	CHECK(errno == ECHILD);
	CHECK(raw_waitid(P_PID, child, &info, WEXITED, NULL) == 0);
	CHECK(info.si_pid == child && info.si_code == CLD_EXITED && info.si_status == 19);
	fputs("PROCESS_WAIT_PHASE exit and resource use\n", stderr);
}

static void test_stop_continue(int block_continue)
{
	int barrier[2], ready[2];
	CHECK(pipe(barrier) == 0 && pipe(ready) == 0);
	pid_t child = fork();
	CHECK(child >= 0);
	if (child == 0) {
		alarm(10);
		close(barrier[1]);
		close(ready[0]);
		if (block_continue) {
			sigset_t mask;
			CHECK(sigemptyset(&mask) == 0);
			CHECK(sigaddset(&mask, SIGCONT) == 0);
			CHECK(sigprocmask(SIG_BLOCK, &mask, NULL) == 0);
		}
		send_byte(ready[1]);
		close(ready[1]);
		receive_byte(barrier[0]);
		_exit(0);
	}
	close(ready[1]);
	close(barrier[0]);
	receive_byte(ready[0]);
	close(ready[0]);
	usleep(20000);
	CHECK(kill(child, SIGSTOP) == 0);
	siginfo_t info;
	CHECK(raw_waitid(P_PID, child, &info, WSTOPPED | WNOWAIT, NULL) == 0);
	CHECK(info.si_pid == child && info.si_code == CLD_STOPPED && info.si_status == SIGSTOP);
	CHECK(raw_waitid(P_PID, child, &info, WSTOPPED, NULL) == 0);
	CHECK(info.si_code == CLD_STOPPED);
	fputs("PROCESS_WAIT_PHASE stop consumed\n", stderr);

	CHECK(kill(child, SIGCONT) == 0);
	CHECK(raw_waitid(P_PID, child, &info, WCONTINUED, NULL) == 0);
	CHECK(info.si_pid == child && info.si_code == CLD_CONTINUED && info.si_status == SIGCONT);
	fputs("PROCESS_WAIT_PHASE continue consumed\n", stderr);
	send_byte(barrier[1]);
	close(barrier[1]);
	int status;
	CHECK(waitpid(child, &status, 0) == child);
	CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

int main(int argc, char **argv)
{
	alarm(15);
	if (argc == 3) {
		send_byte(atoi(argv[1]));
		receive_byte(atoi(argv[2]));
		return 19;
	}
	CHECK(argc == 1);
	siginfo_t info;
	CHECK(raw_waitid(P_PID, 0, &info, WEXITED | WNOHANG, NULL) == -1);
	CHECK(errno == EINVAL);
	/* The bootstrap session can have PGID 0. setpgid(child, 0) would
	 * create a new child group instead of joining the caller's group. */
	if (getpgrp() == 0)
		CHECK(setpgid(0, 0) == 0);
	CHECK(getpgrp() > 0);
	test_exec_and_wait(argv[0]);
	test_stop_continue(0);
	test_stop_continue(1);
	puts("PROCESS_WAIT_COMPAT_PASS cases=7");
	return 0;
}
