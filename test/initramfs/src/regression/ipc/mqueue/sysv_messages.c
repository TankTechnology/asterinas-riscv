// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <sched.h>
#include <stdio.h>
#include <string.h>
#include <sys/msg.h>
#include <sys/wait.h>
#include <unistd.h>

struct message {
	long kind;
	char data[8];
};

int main(void)
{
	const key_t key = 0x5a31;
	struct message sent = { .kind = 5, .data = "five" };
	struct message received;
	struct msqid_ds status;
	assert(unshare(CLONE_NEWIPC) == 0);
	int queue = msgget(key, IPC_CREAT | IPC_EXCL | 0600);
	assert(queue >= 0);
	assert(msgget(key, 0600) == queue);
	assert(msgget(key, IPC_CREAT | IPC_EXCL | 0600) == -1 &&
	       errno == EEXIST);
	assert(msgsnd(queue, &sent, 4, 0) == 0);
	sent.kind = 2;
	memcpy(sent.data, "two", 3);
	assert(msgsnd(queue, &sent, 3, 0) == 0);
	assert(msgctl(queue, IPC_STAT, &status) == 0 &&
	       status.msg_qnum == 2 && status.msg_lspid == getpid());
	assert(msgrcv(queue, &received, 2, -5, IPC_NOWAIT) == -1 &&
	       errno == E2BIG);
	assert(msgrcv(queue, &received, 2, -5, IPC_NOWAIT | MSG_NOERROR) ==
		       2 &&
	       received.kind == 2 && !memcmp(received.data, "tw", 2));
	assert(msgrcv(queue, &received, sizeof(received.data), 0, IPC_NOWAIT) ==
		       4 &&
	       received.kind == 5 && !memcmp(received.data, "five", 4));
	assert(msgrcv(queue, &received, sizeof(received.data), 0, IPC_NOWAIT) ==
		       -1 &&
	       errno == ENOMSG);

	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		if (unshare(CLONE_NEWIPC) || msgget(key, 0600) != -1 ||
		    errno != ENOENT)
			_exit(1);
		_exit(0);
	}
	int child_status;
	assert(waitpid(child, &child_status, 0) == child &&
	       WIFEXITED(child_status) && WEXITSTATUS(child_status) == 0);
	assert(msgctl(queue, IPC_RMID, NULL) == 0);
	assert(msgctl(queue, IPC_STAT, &status) == -1 && errno == EINVAL);
	puts("SYSV_MESSAGES_PASS");
	return 0;
}
