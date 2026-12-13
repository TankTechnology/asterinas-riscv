// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE

#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/msg.h>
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

struct packet {
	long type;
	char data[8];
};

static int active_queue = -1;
static pid_t owner;

static void cleanup(void)
{
	if (getpid() == owner && active_queue >= 0)
		msgctl(active_queue, IPC_RMID, NULL);
}

static int create_queue(unsigned int mode)
{
	CHECK(active_queue == -1);
	active_queue = msgget(IPC_PRIVATE, IPC_CREAT | mode);
	CHECK(active_queue >= 0);
	return active_queue;
}

static void remove_queue(void)
{
	CHECK(active_queue >= 0 && msgctl(active_queue, IPC_RMID, NULL) == 0);
	active_queue = -1;
}

static void send_packet(int queue, long type, char payload)
{
	struct packet packet = { .type = type };
	memset(packet.data, payload, sizeof(packet.data));
	CHECK(msgsnd(queue, &packet, sizeof(packet.data), IPC_NOWAIT) == 0);
}

static void selection_and_metadata(void)
{
	int queue = create_queue(0600);
	send_packet(queue, 7, 'a');
	send_packet(queue, 2, 'b');
	send_packet(queue, 2, 'c');

	struct msqid_ds status;
	CHECK(msgctl(queue, IPC_STAT, &status) == 0);
	CHECK(status.msg_perm.uid == geteuid() && status.msg_qnum == 3);
	CHECK(status.msg_lspid == getpid() && status.msg_stime != 0);

	struct packet packet;
	CHECK(msgrcv(queue, &packet, 3, -7, IPC_NOWAIT) == -1 && errno == E2BIG);
	CHECK(msgrcv(queue, &packet, 3, -7, IPC_NOWAIT | MSG_NOERROR) == 3);
	CHECK(packet.type == 2 && memcmp(packet.data, "bbb", 3) == 0);
	CHECK(msgrcv(queue, &packet, sizeof(packet.data), 0, IPC_NOWAIT | MSG_COPY) == 8);
	CHECK(packet.type == 7 && packet.data[0] == 'a');
	CHECK(msgrcv(queue, &packet, sizeof(packet.data), 7, IPC_NOWAIT | MSG_EXCEPT) == 8);
	CHECK(packet.type == 2 && packet.data[0] == 'c');
	CHECK(msgrcv(queue, &packet, sizeof(packet.data), 0, IPC_NOWAIT) == 8);
	CHECK(packet.type == 7 && packet.data[0] == 'a');
	CHECK(msgrcv(queue, &packet, sizeof(packet.data), 0, IPC_NOWAIT) == -1 && errno == ENOMSG);
	CHECK(msgctl(queue, IPC_STAT, &status) == 0 && status.msg_qnum == 0);
	CHECK(status.msg_lrpid == getpid() && status.msg_rtime != 0);
	remove_queue();
	CHECK(msgctl(queue, IPC_STAT, &status) == -1 && errno == EINVAL);
}

static void assert_child_ok(pid_t child)
{
	int status;
	CHECK(waitpid(child, &status, 0) == child);
	CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static void blocking_sender(void)
{
	int queue = create_queue(0600);
	struct msqid_ds status;
	CHECK(msgctl(queue, IPC_STAT, &status) == 0);
	status.msg_qbytes = 8;
	CHECK(msgctl(queue, IPC_SET, &status) == 0);
	send_packet(queue, 1, 'a');
	struct packet packet = { .type = 3 };
	CHECK(msgsnd(queue, &packet, 8, IPC_NOWAIT) == -1 && errno == EAGAIN);
	pid_t child = fork();
	CHECK(child >= 0);
	if (child == 0) {
		alarm(4);
		_exit(msgsnd(queue, &packet, 8, 0) != 0);
	}
	CHECK(msgrcv(queue, &packet, 8, 0, 0) == 8 && packet.type == 1);
	assert_child_ok(child);
	CHECK(msgrcv(queue, &packet, 8, 0, 0) == 8 && packet.type == 3);
	remove_queue();
}

static void removed_receiver(void)
{
	int queue = create_queue(0600);
	int barrier[2];
	CHECK(pipe(barrier) == 0);
	pid_t child = fork();
	CHECK(child >= 0);
	if (child == 0) {
		alarm(5);
		close(barrier[0]);
		CHECK(write(barrier[1], "x", 1) == 1);
		struct packet packet;
		_exit(!(msgrcv(queue, &packet, 8, 0, 0) == -1 && errno == EIDRM));
	}
	close(barrier[1]);
	char byte;
	CHECK(read(barrier[0], &byte, 1) == 1 && byte == 'x');
	close(barrier[0]);
	usleep(100000);
	remove_queue();
	assert_child_ok(child);
}

static void caught_alarm(int signal)
{
	(void)signal;
}

static void permission_and_interruption(void)
{
	int queue = create_queue(0400);
	struct packet packet = { .type = 1 };
	if (geteuid() != 0)
		CHECK(msgsnd(queue, &packet, 8, IPC_NOWAIT) == -1 && errno == EACCES);
	remove_queue();

	queue = create_queue(0600);
	struct sigaction action = { .sa_handler = caught_alarm, .sa_flags = SA_RESTART };
	CHECK(sigemptyset(&action.sa_mask) == 0 && sigaction(SIGALRM, &action, NULL) == 0);
	alarm(1);
	CHECK(msgrcv(queue, &packet, 8, 0, 0) == -1 && errno == EINTR);
	remove_queue();
}

int main(void)
{
	owner = getpid();
	CHECK(atexit(cleanup) == 0);
	alarm(13);
	selection_and_metadata();
	blocking_sender();
	removed_receiver();
	permission_and_interruption();
	puts("SYSV_MESSAGE_COMPAT_PASS cases=4");
	return 0;
}
