// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE

#include <fcntl.h>
#include <linux/sched.h>
#include <signal.h>
#include <stdint.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include "common/test.h"

#define ptr_to_u64(ptr) ((__u64)((uintptr_t)(ptr)))

static pid_t sys_clone3(struct clone_args *args)
{
	return syscall(SYS_clone3, args, sizeof(*args));
}

FN_TEST(set_tid_rejects_invalid_arrays)
{
	pid_t requested_pid = 1;
	struct clone_args args = {
		.exit_signal = SIGCHLD,
	};

	args.set_tid = ptr_to_u64(&requested_pid);
	TEST_ERRNO(sys_clone3(&args), EINVAL);

	args.set_tid = 0;
	args.set_tid_size = 1;
	TEST_ERRNO(sys_clone3(&args), EINVAL);

	args.set_tid = ptr_to_u64(&requested_pid);
	args.set_tid_size = 33;
	TEST_ERRNO(sys_clone3(&args), EINVAL);

	args.set_tid_size = 1;
	requested_pid = 0;
	TEST_ERRNO(sys_clone3(&args), EINVAL);

	requested_pid = -1;
	TEST_ERRNO(sys_clone3(&args), EINVAL);
}
END_TEST()

FN_TEST(set_tid_reserves_and_reuses_global_pid)
{
	static const pid_t requested_pid = 500000;
	int release_pipe[2];
	int status;
	pid_t child;
	struct clone_args args = {
		.exit_signal = SIGCHLD,
		.set_tid = ptr_to_u64(&requested_pid),
		.set_tid_size = 1,
	};

	TEST_SUCC(pipe(release_pipe));
	child = sys_clone3(&args);
	if (child == 0) {
		char byte;

		if (getpid() != requested_pid)
			_exit(10);
		if (read(release_pipe[0], &byte, sizeof(byte)) != sizeof(byte))
			_exit(11);
		_exit(0);
	}
	TEST_RES(child, _ret == requested_pid);

	child = TEST_ERRNO(sys_clone3(&args), EEXIST);
	if (child == 0)
		_exit(12);

	TEST_RES(write(release_pipe[1], "x", 1), _ret == 1);
	TEST_RES(waitpid(requested_pid, &status, 0),
		 _ret == requested_pid && WIFEXITED(status) &&
			 WEXITSTATUS(status) == 0);
	TEST_SUCC(close(release_pipe[0]));
	TEST_SUCC(close(release_pipe[1]));

	child = sys_clone3(&args);
	if (child == 0)
		_exit(getpid() == requested_pid ? 0 : 13);
	TEST_RES(child, _ret == requested_pid);
	TEST_RES(waitpid(requested_pid, &status, 0),
		 _ret == requested_pid && WIFEXITED(status) &&
			 WEXITSTATUS(status) == 0);
}
END_TEST()

FN_TEST(set_tid_maps_pid_namespace_levels)
{
	static const pid_t requested_pids[] = { 1, 500001 };
	int status;
	pid_t child;
	struct clone_args args = {
		.flags = CLONE_NEWPID,
		.exit_signal = SIGCHLD,
		.set_tid = ptr_to_u64(requested_pids),
		.set_tid_size = 2,
	};

	child = sys_clone3(&args);
	if (child == 0)
		_exit(getpid() == 1 ? 0 : 20);
	TEST_RES(child, _ret == requested_pids[1]);
	TEST_RES(waitpid(requested_pids[1], &status, 0),
		 _ret == requested_pids[1] && WIFEXITED(status) &&
			 WEXITSTATUS(status) == 0);
}
END_TEST()

FN_TEST(set_tid_checks_the_target_user_namespace)
{
	int status;
	pid_t child = TEST_SUCC(fork());

	if (child == 0) {
		static const pid_t requested_pid = 500002;
		struct clone_args args = {
			.exit_signal = SIGCHLD,
			.set_tid = ptr_to_u64(&requested_pid),
			.set_tid_size = 1,
		};

		if (unshare(CLONE_NEWUSER) < 0)
			_exit(30);
		errno = 0;
		if (sys_clone3(&args) != -1 || errno != EPERM)
			_exit(31);
		_exit(0);
	}

	TEST_RES(waitpid(child, &status, 0), _ret == child &&
						     WIFEXITED(status) &&
						     WEXITSTATUS(status) == 0);
}
END_TEST()

FN_TEST(set_tid_rolls_back_after_invalid_namespace_request)
{
	pid_t ids[] = { 2, 500003 };
	struct clone_args args = {
		.exit_signal = SIGCHLD,
		.set_tid = UINT64_MAX,
		.set_tid_size = 1,
	};
	int status;

	TEST_ERRNO(sys_clone3(&args), EFAULT);
	args.set_tid = ptr_to_u64(ids);
	args.set_tid_size = 2;
	TEST_ERRNO(sys_clone3(&args), EINVAL);
	args.flags = CLONE_NEWPID;
	TEST_ERRNO(sys_clone3(&args), EINVAL);

	/* Failure in the child namespace must release the outer PID. */
	ids[0] = 1;
	pid_t child = sys_clone3(&args);
	if (child == 0)
		_exit(getpid() == 1 ? 0 : 1);
	CHECK_WITH(child, _ret == ids[1]);
	TEST_RES(waitpid(child, &status, 0),
		 _ret == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
}
END_TEST()

FN_TEST(set_tid_concurrent_reservations)
{
	const pid_t requested_pid = 500004;
	struct clone_args args = {
		.exit_signal = SIGCHLD,
		.set_tid = ptr_to_u64(&requested_pid),
		.set_tid_size = 1,
	};
	int start[2], report[2], release[2], status;
	pid_t workers[2];
	char byte, results[2];

	CHECK(pipe(start));
	CHECK(pipe(report));
	CHECK(pipe(release));
	for (int i = 0; i < 2; i++) {
		workers[i] = CHECK(fork());
		if (workers[i] != 0)
			continue;

		if (read(start[0], &byte, 1) != 1)
			_exit(1);
		pid_t child = sys_clone3(&args);
		if (child == 0)
			_exit(getpid() == requested_pid ? 0 : 2);
		byte = child == requested_pid ? 'W' :
		       child == -1 && errno == EEXIST ? 'L' : '?';
		if (write(report[1], &byte, 1) != 1)
			_exit(3);
		if (child < 0)
			_exit(byte == 'L' ? 0 : 4);

		/* Keep the PID allocated until both contenders have returned. */
		if (read(release[0], &byte, 1) != 1)
			_exit(5);
		if (waitpid(child, &status, 0) != child || !WIFEXITED(status) ||
		    WEXITSTATUS(status) != 0)
			_exit(6);
		_exit(0);
	}
	CHECK(close(report[1]));
	CHECK_WITH(write(start[1], "xx", 2), _ret == 2);
	for (int i = 0; i < 2; i++)
		CHECK_WITH(read(report[0], &results[i], 1), _ret == 1);
	CHECK_WITH(write(release[1], "xx", 2), _ret == 2);
	TEST_RES(results[0], (_ret == 'W' && results[1] == 'L') ||
				     (_ret == 'L' && results[1] == 'W'));
	for (int i = 0; i < 2; i++)
		TEST_RES(waitpid(workers[i], &status, 0),
			 _ret == workers[i] && WIFEXITED(status) &&
				 WEXITSTATUS(status) == 0);
	CHECK(close(start[0]));
	CHECK(close(start[1]));
	CHECK(close(report[0]));
	CHECK(close(release[0]));
	CHECK(close(release[1]));
}
END_TEST()

FN_TEST(set_tid_does_not_retarget_process_descriptors)
{
	const pid_t requested_pid = 500006;
	struct clone_args args = {
		.exit_signal = SIGCHLD,
		.set_tid = ptr_to_u64(&requested_pid),
		.set_tid_size = 1,
	};
	int status, stale_dir = -1, stale_pidfd = -1;
	char path[64];

	snprintf(path, sizeof(path), "/proc/%d", requested_pid);
	for (int round = 0; round < 2; round++) {
		pid_t child = sys_clone3(&args);
		if (child == 0)
			_exit(0);
		CHECK_WITH(child, _ret == requested_pid);

		/* Keep the child waitable until both handles have been checked. */
		siginfo_t info;
		CHECK(waitid(P_PID, child, &info, WEXITED | WNOWAIT));
		int dir = CHECK(open(path, O_RDONLY | O_DIRECTORY));
		int pidfd = CHECK(syscall(SYS_pidfd_open, child, 0));
		TEST_SUCC(syscall(SYS_pidfd_send_signal, dir, 0, NULL, 0));
		TEST_SUCC(syscall(SYS_pidfd_send_signal, pidfd, 0, NULL, 0));
		if (round == 0) {
			stale_dir = dir;
			stale_pidfd = pidfd;
		} else {
			TEST_ERRNO(syscall(SYS_pidfd_send_signal, stale_dir, 0,
					   NULL, 0), ESRCH);
			TEST_ERRNO(syscall(SYS_pidfd_send_signal, stale_pidfd, 0,
					   NULL, 0), ESRCH);
			CHECK(close(dir));
			CHECK(close(pidfd));
		}
		CHECK_WITH(waitpid(child, &status, 0), _ret == child && status == 0);
	}
	CHECK(close(stale_dir));
	CHECK(close(stale_pidfd));
}
END_TEST()
