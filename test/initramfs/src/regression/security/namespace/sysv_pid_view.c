// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/sem.h>
#include <sys/msg.h>
#include <sys/shm.h>
#include <sys/wait.h>
#include <unistd.h>

struct fixtures {
	int sem, msg, shm;
};
static char stack[65536];

static int view(struct fixtures *f, pid_t creator, pid_t actor)
{
	struct msqid_ds q;
	struct shmid_ds s;
	return semctl(f->sem, 0, GETPID) == actor &&
	       !msgctl(f->msg, IPC_STAT, &q) && q.msg_lspid == actor &&
	       !shmctl(f->shm, IPC_STAT, &s) && s.shm_cpid == creator &&
	       s.shm_lpid == actor;
}

static int child(void *arg)
{
	struct fixtures *f = arg;
	long type = 1;
	char *addr = shmat(f->shm, NULL, 0);
	if (getpid() != 1 || addr == (void *)-1 || shmdt(addr) ||
	    msgsnd(f->msg, &type, 0, IPC_NOWAIT) ||
	    semctl(f->sem, 0, SETVAL, 1))
		return 1;
	return !view(f, 0, 1);
}

int main(void)
{
	struct fixtures f = { semget(IPC_PRIVATE, 1, 0600),
			      msgget(IPC_PRIVATE, 0600),
			      shmget(IPC_PRIVATE, 4096, 0600) };
	pid_t p = -1;
	int st = -1, ok = 0;
	if (f.sem >= 0 && f.msg >= 0 && f.shm >= 0) {
		p = clone(child, stack + sizeof(stack), CLONE_NEWPID | SIGCHLD,
			  &f);
		ok = p > 1 && waitpid(p, &st, 0) == p && WIFEXITED(st) &&
		     !WEXITSTATUS(st) && view(&f, getpid(), p);
	}
	if (f.sem >= 0)
		semctl(f.sem, 0, IPC_RMID);
	if (f.msg >= 0)
		msgctl(f.msg, IPC_RMID, NULL);
	if (f.shm >= 0)
		shmctl(f.shm, IPC_RMID, NULL);
	printf("sysv_pid_view %s child=%d status=%d\n", ok ? "PASS" : "FAIL", p,
	       st);
	return !ok;
}
