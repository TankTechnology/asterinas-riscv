// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

static ssize_t send_fd(int sender, int fd)
{
	char payload = 'x';
	struct iovec iov = { .iov_base = &payload, .iov_len = 1 };
	char control[CMSG_SPACE(sizeof(int))] = {};
	struct msghdr msg = {
		.msg_iov = &iov,
		.msg_iovlen = 1,
		.msg_control = control,
		.msg_controllen = sizeof(control),
	};
	struct cmsghdr *cmsg = CMSG_FIRSTHDR(&msg);

	cmsg->cmsg_level = SOL_SOCKET;
	cmsg->cmsg_type = SCM_RIGHTS;
	cmsg->cmsg_len = CMSG_LEN(sizeof(int));
	memcpy(CMSG_DATA(cmsg), &fd, sizeof(fd));
	return sendmsg(sender, &msg, MSG_NOSIGNAL | MSG_DONTWAIT);
}

static int pending_connection(int type, int *client)
{
	struct sockaddr_un addr = { .sun_family = AF_UNIX };
	int listener = socket(AF_UNIX, type, 0);

	assert(listener >= 0);
	snprintf(addr.sun_path + 1, sizeof(addr.sun_path) - 1,
		 "rights-close-%d-%d", getpid(), type);
	assert(bind(listener, (struct sockaddr *)&addr, sizeof(addr)) == 0);
	assert(listen(listener, 1) == 0);
	*client = socket(AF_UNIX, type, 0);
	assert(*client >= 0);
	assert(connect(*client, (struct sockaddr *)&addr, sizeof(addr)) == 0);
	return listener;
}

/* A pipe with no remaining writers reports EOF. Keep the sending socket
 * open throughout the check so it cannot hide a stale queue reference. */
static int check_close(int type, int pending, int sender_first)
{
	int pair[2], pipefd[2];
	char byte;

	if (pending)
		pair[1] = pending_connection(type, &pair[0]);
	else
		assert(socketpair(AF_UNIX, type, 0, pair) == 0);
	assert(pipe2(pipefd, O_NONBLOCK) == 0);
	int receiver = dup(pair[1]);
	assert(receiver >= 0);
	assert(send_fd(pair[0], pipefd[1]) == 1);
	assert(send_fd(pair[0], pipefd[1]) == 1);
	assert(close(pipefd[1]) == 0);
	assert(close(pair[1]) == 0);
	if (sender_first)
		assert(close(pair[0]) == 0);
	assert(read(pipefd[0], &byte, 1) == -1 && errno == EAGAIN);
	assert(close(receiver) == 0);
	struct pollfd pfd = { .fd = pipefd[0], .events = POLLIN };
	int ready = poll(&pfd, 1, 100);
	int released = ready == 1 && (pfd.revents & POLLHUP) &&
		       read(pipefd[0], &byte, 1) == 0;
	printf("RIGHTS_CLOSE type=%d pending=%d sender_first=%d released=%d\n",
	       type, pending, sender_first, released);
	if (!sender_first)
		assert(close(pair[0]) == 0);
	assert(read(pipefd[0], &byte, 1) == 0);
	assert(close(pipefd[0]) == 0);
	return released;
}

struct race {
	pthread_barrier_t barrier;
	int sender;
	int writer;
};

static void *send_concurrently(void *arg)
{
	struct race *race = arg;

	pthread_barrier_wait(&race->barrier);
	ssize_t sent = send_fd(race->sender, race->writer);
	assert(sent == 1 || (sent == -1 && (errno == EPIPE || errno == ECONNRESET)));
	return NULL;
}

static void race_close(int type)
{
	int pair[2], pipefd[2];
	struct race race;
	pthread_t thread;
	char byte;

	assert(socketpair(AF_UNIX, type, 0, pair) == 0);
	assert(pipe2(pipefd, O_NONBLOCK) == 0);
	race.sender = pair[0];
	race.writer = pipefd[1];
	assert(pthread_barrier_init(&race.barrier, NULL, 2) == 0);
	assert(pthread_create(&thread, NULL, send_concurrently, &race) == 0);
	pthread_barrier_wait(&race.barrier);
	assert(close(pair[1]) == 0);
	assert(pthread_join(thread, NULL) == 0);
	assert(pthread_barrier_destroy(&race.barrier) == 0);
	assert(close(pipefd[1]) == 0);
	assert(read(pipefd[0], &byte, 1) == 0);
	assert(close(pair[0]) == 0);
	assert(close(pipefd[0]) == 0);
}

int main(void)
{
	int types[] = { SOCK_STREAM, SOCK_SEQPACKET, SOCK_DGRAM };
	int passed = 0;

	for (int i = 0; i < 3; i++) {
		for (int pending = 0; pending <= (types[i] != SOCK_DGRAM); pending++) {
			passed += check_close(types[i], pending, 0);
			passed += check_close(types[i], pending, 1);
		}
	}
	printf("RIGHTS_CLOSE_TOTAL passed=%d total=10\n", passed);
	if (passed != 10)
		return 1;
	for (int i = 0; i < 16; i++) {
		race_close(SOCK_STREAM);
		race_close(SOCK_SEQPACKET);
	}
	puts("RIGHTS_CLOSE_RACE_PASS rounds=32");
	return 0;
}
