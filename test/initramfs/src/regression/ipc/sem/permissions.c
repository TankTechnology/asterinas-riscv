// SPDX-License-Identifier: MPL-2.0

// Regression for missing semget/semctl/semop access checks (LTP semget02).
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <grp.h>
#include <linux/capability.h>
#include <stdio.h>
#include <sys/sem.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static void expect(int result, int allowed)
{
	assert(allowed ? result >= 0 : result == -1 && errno == EACCES);
}

static void check(int id, key_t key, unsigned mode, int identity)
{
	gid_t group = 0;
	assert(!setgroups(identity == 2 ? 1 : 0, &group));
	assert(!setgid(identity == 1 ? 0 : 1001));
	if (identity != 0)
		assert(!setuid(1001));
	struct __user_cap_header_struct header = {
		.version = _LINUX_CAPABILITY_VERSION_3
	};
	struct __user_cap_data_struct caps[2] = { 0 };
	assert(!syscall(SYS_capset, &header, caps));
	unsigned granted = identity == 0 ? mode >> 6 :
			   identity == 3 ? mode :
					   mode >> 3;
	int read = !!(granted & 4), alter = !!(granted & 2);
	assert(semget(key, 0, 0) == id);
	// Request bits select access, not which owner's permission class to use.
	for (unsigned shift = 0; shift <= 6; shift += 3) {
		for (unsigned requested = 1; requested <= 7; requested++)
			expect(semget(key, 0, requested << shift),
			       (granted & requested) == requested);
	}
	assert(semget(key, 1, IPC_CREAT | IPC_EXCL | 0600) == -1 &&
	       errno == EEXIST);
	expect(semctl(id, 0, GETVAL), read);
	struct sembuf wait_zero = { .sem_num = 0,
				    .sem_op = 0,
				    .sem_flg = IPC_NOWAIT };
	expect(semop(id, &wait_zero, 1), read);
	struct sembuf increment = { .sem_num = 0,
				    .sem_op = 1,
				    .sem_flg = IPC_NOWAIT };
	expect(semop(id, &increment, 1), alter);
	expect(semctl(id, 0, SETVAL, 3), alter);
	// Only the owner or CAP_SYS_ADMIN may remove a set, independently of mode.
	if (identity != 0)
		assert(semctl(id, 0, IPC_RMID) == -1 && errno == EPERM);
}

int main(void)
{
	assert(geteuid() == 0);
	unsigned modes[] = { 0600, 0400, 0200, 0000, 0060, 0040, 0020,
			     0006, 0004, 0002, 0100, 0010, 0001, 0777 };
	unsigned cases = 0;
	for (unsigned m = 0; m < sizeof(modes) / sizeof(modes[0]); m++)
		for (int identity = 0; identity < 4; identity++) {
			key_t key = 0x51000000 | ((getpid() & 0x7fff) << 6) |
				    cases;
			int id =
				semget(key, 1, IPC_CREAT | IPC_EXCL | modes[m]);
			assert(id >= 0);
			pid_t child = fork();
			assert(child >= 0);
			if (!child) {
				alarm(3);
				check(id, key, modes[m], identity);
				_exit(0);
			}
			int status;
			assert(waitpid(child, &status, 0) == child);
			unsigned granted = identity == 0 ? modes[m] >> 6 :
					   identity == 3 ? modes[m] :
							   modes[m] >> 3;
			int value = semctl(id, 0, GETVAL);
			// Clean up before reporting a failed child; denied writes leave zero.
			assert(!semctl(id, 0, IPC_RMID));
			printf("SEM_PERMISSIONS_CASE index=%u mode=%o identity=%d status=%d value=%d\n",
			       cases++, modes[m], identity, status, value);
			fflush(stdout);
			assert(WIFEXITED(status) && !WEXITSTATUS(status));
			assert(value == (granted & 2 ? 3 : 0));
		}
	// CAP_IPC_OWNER overrides access denial, including a set with mode zero.
	int id = semget(IPC_PRIVATE, 1, 0);
	assert(id >= 0);
	assert(semctl(id, 0, GETVAL) == 0);
	assert(!semctl(id, 0, SETVAL, 1));
	assert(!semctl(id, 0, IPC_RMID));
	printf("SEM_PERMISSIONS_PASS cases=%u privileged_override=1\n", cases);
	return 0;
}
