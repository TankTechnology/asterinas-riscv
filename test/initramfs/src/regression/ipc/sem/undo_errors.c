// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <limits.h>
#include <stdio.h>
#include <sys/prctl.h>
#include <sys/sem.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

struct result {
	int rc;
	int error;
};
static void set_mode(int id, int mode)
{
	struct semid_ds settings = { 0 };
	settings.sem_perm.uid = getuid();
	settings.sem_perm.gid = getgid();
	settings.sem_perm.mode = mode;
	assert(semctl(id, 0, IPC_SET, &settings) == 0);
}

static void run(const char *name, int id, unsigned short index, short flags,
		int expected_error, int expect_equal, int denied)
{
	int forward[2], reply[2];
	assert(!pipe(forward) && !pipe(reply));
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		close(forward[1]);
		close(reply[0]);
		char c;
		assert(read(forward[0], &c, 1) == 1);
		struct sembuf operation = { index, 1, flags };
		errno = 0;
		int rc = semop(id, &operation, 1);
		struct result observed = { rc, errno };
		if (id == denied)
			assert(semctl(id, 0, GETVAL) == -1 && errno == EACCES);
		assert(write(reply[1], &observed, sizeof(observed)) ==
		       sizeof(observed));
		assert(read(forward[0], &c, 1) == 1);
		_exit(0);
	}
	close(forward[0]);
	close(reply[1]);
	long before = syscall(SYS_kcmp, getpid(), child, 6, 0, 0);
	assert(before == 0);
	assert(write(forward[1], ".", 1) == 1);
	struct result observed;
	assert(read(reply[0], &observed, sizeof(observed)) == sizeof(observed));
	long after = syscall(SYS_kcmp, getpid(), child, 6, 0, 0);
	assert(after >= 0 && (after == 0) == expect_equal);
	assert(observed.rc == (expected_error ? -1 : 0) &&
	       observed.error == expected_error);
	if (id == denied) {
		// The caller lacked read and write access. The owner temporarily grants
		// read access to inspect the value while the calling child is still alive.
		set_mode(id, 0400);
		assert(semctl(id, 0, GETVAL) == 7);
		set_mode(id, 0);
	}
	printf("OBS %s before_equal=%d after_equal=%d rc=%d errno=%d\n", name,
	       before == 0, after == 0, observed.rc, observed.error);
	assert(write(forward[1], ".", 1) == 1);
	int status;
	assert(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	       WEXITSTATUS(status) == 0);
	close(forward[1]);
	close(reply[0]);
}

int main(void)
{
	setbuf(stdout, NULL);
	alarm(12);
	assert(!setgid(65534) && !setuid(65534));
	assert(!prctl(PR_SET_DUMPABLE, 1));
	int allowed = semget(IPC_PRIVATE, 1, 0600 | IPC_CREAT);
	int denied = semget(IPC_PRIVATE, 1, 0600 | IPC_CREAT);
	assert(allowed >= 0 && denied >= 0);
	assert(semctl(denied, 0, SETVAL, 7) == 0);
	set_mode(denied, 0);
	run("negative-ID", -1, 0, SEM_UNDO, EINVAL, 1, denied);
	run("missing-positive-ID", INT_MAX, 0, SEM_UNDO, EINVAL, 0, denied);
	run("denied-in-range", denied, 0, SEM_UNDO, EACCES, 0, denied);
	run("denied-out-of-range", denied, 1, SEM_UNDO, EFBIG, 0, denied);
	run("allowed-out-of-range", allowed, 1, SEM_UNDO, EFBIG, 0, denied);
	run("denied-out-of-range-no-undo", denied, 1, 0, EFBIG, 1, denied);
	run("valid-with-undo", allowed, 0, SEM_UNDO, 0, 0, denied);
	assert(semctl(allowed, 0, GETVAL) == 0);
	assert(!semctl(allowed, 0, IPC_RMID) && !semctl(denied, 0, IPC_RMID));
	return 0;
}
