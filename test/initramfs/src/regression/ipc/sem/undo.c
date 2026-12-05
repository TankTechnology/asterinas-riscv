// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/sem.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

enum { SYSVSEM_RESOURCE = 6 };
static int semid, parent_to_child[2], child_to_parent[2];
static char stack[131072] __attribute__((aligned(16)));

static void op(unsigned short index, short delta, short flags)
{
	struct sembuf s = {index, delta, flags};
	assert(semop(semid, &s, 1) == 0);
}

static void value(int index, int expected)
{
	assert(semctl(semid, index, GETVAL) == expected);
}

static void notify(int fd)
{
	assert(write(fd, "!", 1) == 1);
}

static void receive(int fd)
{
	char marker;
	assert(read(fd, &marker, 1) == 1 && marker == '!');
}

static void reap(pid_t child)
{
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static long compare(pid_t first, pid_t second)
{
	return syscall(SYS_kcmp, first, second, SYSVSEM_RESOURCE, 0, 0);
}

static int worker(void *unused)
{
	(void)unused;
	op(0, 3, SEM_UNDO);
	op(1, 2, SEM_UNDO);
	notify(child_to_parent[1]);
	receive(parent_to_child[0]);
	return 0;
}

static pid_t start_worker(int flags)
{
	pid_t child = clone(worker, stack + sizeof(stack), SIGCHLD | flags, NULL);
	assert(child > 0);
	receive(child_to_parent[0]);
	value(0, 3);
	value(1, 2);
	return child;
}

static void finish_worker(pid_t child)
{
	notify(parent_to_child[1]);
	reap(child);
}

static void exercise(void)
{
	pid_t child = start_worker(0);
	long forward = compare(getpid(), child);
	long reverse = compare(child, getpid());
	assert((forward == 1 && reverse == 2) || (forward == 2 && reverse == 1));
	assert(semctl(semid, 0, SETVAL, 7) == 0);
	finish_worker(child);
	value(0, 7);
	value(1, 0);
	assert(semctl(semid, 1, GETPID) == child);
	puts("PASS private exit and selective SETVAL");

	assert(semctl(semid, 0, SETVAL, 0) == 0);
	child = start_worker(0);
	unsigned short new_values[] = {5, 6};
	assert(semctl(semid, 0, SETALL, new_values) == 0);
	finish_worker(child);
	value(0, 5);
	value(1, 6);
	puts("PASS SETALL clears all adjustments");

	unsigned short zero[] = {0, 0};
	assert(semctl(semid, 0, SETALL, zero) == 0);
	child = start_worker(CLONE_SYSVSEM);
	assert(compare(getpid(), child) == 0);
	finish_worker(child);
	value(0, 3);
	value(1, 2);
	assert(unshare(CLONE_SYSVSEM) == 0);
	value(0, 0);
	value(1, 0);
	assert(semctl(semid, 0, GETPID) == getpid());
	puts("PASS last shared owner applies adjustments");

	child = start_worker(CLONE_SYSVSEM);
	assert(unshare(CLONE_SYSVSEM) == 0);
	assert(compare(getpid(), child) > 0);
	value(0, 3);
	finish_worker(child);
	value(0, 0);
	value(1, 0);
	puts("PASS unshare leaves child owning adjustments");

	struct sembuf rollback[] = {{0, 1, SEM_UNDO}, {0, -2, IPC_NOWAIT | SEM_UNDO}};
	assert(semop(semid, rollback, 2) == -1 && errno == EAGAIN);
	value(0, 0);
	rollback[1].sem_op = -1;
	assert(semop(semid, rollback, 2) == 0);
	value(0, 0);
	assert(unshare(CLONE_SYSVSEM) == 0);
	value(0, 0);
	puts("PASS duplicate vector ordering and rollback");

	op(0, 32767, SEM_UNDO);
	op(0, -32767, 0);
	op(0, 1, SEM_UNDO);
	op(0, -1, 0);
	struct sembuf overflow = {0, 1, SEM_UNDO};
	assert(semop(semid, &overflow, 1) == -1 && errno == ERANGE);
	value(0, 0);
	assert(unshare(CLONE_SYSVSEM) == 0);
	value(0, 0);
	puts("PASS undo adjustment range and exit clamp");

	child = start_worker(0);
	pid_t waiter = fork();
	assert(waiter >= 0);
	if (waiter == 0) {
		struct sembuf wait_then_adjust[] = {{0, 0, 0}, {1, 5, SEM_UNDO}};
		assert(semop(semid, wait_then_adjust, 2) == 0);
		notify(child_to_parent[1]);
		receive(parent_to_child[0]);
		_exit(0);
	}
	for (int i = 0; semctl(semid, 0, GETZCNT) != 1; ++i) {
		assert(i < 5000);
		usleep(1000);
	}
	finish_worker(child);
	receive(child_to_parent[0]);
	value(0, 0);
	value(1, 5);
	finish_worker(waiter);
	value(1, 0);
	puts("PASS exit wakes queued vector and charges waiter's undo");

	child = start_worker(0);
	assert(semctl(semid, 0, IPC_RMID) == 0);
	semid = semget(IPC_PRIVATE, 2, IPC_CREAT | 0600);
	assert(semid >= 0);
	assert(semctl(semid, 0, SETVAL, 9) == 0);
	finish_worker(child);
	value(0, 9);
	puts("PASS IPC_RMID retires old adjustments");

	assert(clone(worker, stack + sizeof(stack), SIGCHLD | CLONE_NEWIPC | CLONE_SYSVSEM, NULL) == -1 && errno == EINVAL);
	puts("PASS incompatible clone flags");
}

int main(void)
{
	setbuf(stdout, NULL);
	semid = semget(IPC_PRIVATE, 2, IPC_CREAT | 0600);
	assert(semid >= 0 && pipe(parent_to_child) == 0 && pipe(child_to_parent) == 0);
	alarm(15);
	exercise();
	assert(semctl(semid, 0, IPC_RMID) == 0);
	return 0;
}
