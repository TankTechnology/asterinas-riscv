// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(x)                                                       \
	do {                                                           \
		if (!(x)) {                                            \
			fprintf(stderr, "FAIL line %d: %s errno=%d\n", \
				__LINE__, #x, errno);                  \
			exit(1);                                       \
		}                                                      \
	} while (0)
enum { BE = 2 << 13, IDLE = 3 << 13, INVALID = 7 << 13, IO_TYPE = 5 };
static long priority(int tid)
{
	return syscall(SYS_ioprio_get, 1, tid);
}
static long setprio(int tid, int prio)
{
	return syscall(SYS_ioprio_set, 1, tid, prio);
}
static int tid(void)
{
	return syscall(SYS_gettid);
}
static long compare(int a, int b)
{
	return syscall(SYS_kcmp, a, b, IO_TYPE, 0, 0);
}
struct channel {
	int go[2], out[2];
};

static void send_int(int d, int v)
{
	CHECK(write(d, &v, sizeof(v)) == sizeof(v));
}
static int get_int(int d)
{
	int v;
	CHECK(read(d, &v, sizeof(v)) == sizeof(v));
	return v;
}
static int observer(void *arg)
{
	struct channel *c = arg;
	send_int(c->out[1], tid());
	send_int(c->out[1], priority(0));
	for (;;) {
		int cmd = get_int(c->go[0]);
		if (cmd == -1)
			return 0;
		if (cmd >= 0)
			CHECK(setprio(0, cmd) == 0);
		send_int(c->out[1], priority(0));
	}
}
static int process_observer(void *arg)
{
	struct channel *c = arg;
	close(c->go[1]);
	close(c->out[0]);
	return observer(c);
}

static void *thread_observer(void *arg)
{
	observer(arg);
	return NULL;
}

// START -1 means a genuinely unallocated io_context in a new ordinary child.
static void run_case(int start, int flags, int is_thread, const char *label)
{
	if (start >= 0)
		CHECK(setprio(0, start) == 0);
	int initial = start < 0 ? 0 : start;
	CHECK(priority(0) == initial);
	struct channel c;
	CHECK(pipe(c.go) == 0 && pipe(c.out) == 0);
	size_t stack_size = 1 << 20;
	void *stack = malloc(stack_size);
	CHECK(stack);
	pthread_t thread;
	pid_t pid = 0;
	if (is_thread)
		CHECK(pthread_create(&thread, NULL, thread_observer, &c) == 0);
	else {
		pid = clone(process_observer, (char *)stack + stack_size,
			    flags | SIGCHLD, &c);
		CHECK(pid > 0);
	}
	int peer = get_int(c.out[0]), v = get_int(c.out[0]);
	CHECK(peer != tid() && v == initial);
	int shared = (flags & CLONE_IO) && start >= 0;
	int initially_equal = start < 0 || shared;
	long before = compare(tid(), peer);
	CHECK(before >= 0 && (before == 0) == initially_equal);
	CHECK(setprio(0, BE | 3) == 0);
	send_int(c.go[1], -2);
	int after_parent = get_int(c.out[0]);
	CHECK(after_parent == (shared ? (BE | 3) : initial));
	long after = compare(tid(), peer);
	CHECK(after >= 0 && (after == 0) == shared);
	CHECK(setprio(peer, IDLE) == 0);
	CHECK(priority(peer) == IDLE &&
	      priority(0) == (shared ? IDLE : (BE | 3)));
	send_int(c.go[1], BE | 7);
	CHECK(get_int(c.out[0]) == (BE | 7));
	CHECK(priority(0) == (shared ? (BE | 7) : (BE | 3)));
	send_int(c.go[1], -1);
	if (is_thread)
		CHECK(pthread_join(thread, NULL) == 0);
	else {
		int s;
		CHECK(waitpid(pid, &s, 0) == pid && WIFEXITED(s) &&
		      !WEXITSTATUS(s));
	}
	close(c.go[0]);
	close(c.go[1]);
	close(c.out[0]);
	close(c.out[1]);
	free(stack);
	printf("PASS %s initial_equal=%d after_parent_equal=%d remote_after_parent=%d shared=%d\n",
	       label, before == 0, after == 0, after_parent, shared);
}
static void fresh(int start, int flags, int thread, const char *label)
{
	// Fork discards a materialized CLASS_NONE context, giving the worker an empty slot.
	CHECK(setprio(0, 0) == 0);
	pid_t pid = fork();
	CHECK(pid >= 0);
	if (!pid) {
		run_case(start, flags, thread, label);
		fflush(NULL);
		_exit(0);
	}
	int s;
	CHECK(waitpid(pid, &s, 0) == pid && WIFEXITED(s) && !WEXITSTATUS(s));
}
static int group_observer(void *arg)
{
	struct channel *c = arg;
	send_int(c->out[1], getpid());
	int rc = observer(c);
	send_int(c->out[1], 1);
	return rc;
}

static void shared_thread(void)
{
	// This additional real thread explicitly opts into CLONE_IO, unlike pthread_create().
	CHECK(setprio(0, BE | 2) == 0);
	struct channel c;
	CHECK(pipe(c.go) == 0 && pipe(c.out) == 0);
	static _Alignas(16) unsigned char stack[1 << 20];
	int flags = CLONE_VM | CLONE_SIGHAND | CLONE_THREAD | CLONE_FILES |
		    CLONE_IO;
	int child = clone(group_observer, stack + sizeof(stack), flags, &c);
	CHECK(child > 0);
	CHECK(get_int(c.out[0]) == getpid() && get_int(c.out[0]) == child &&
	      get_int(c.out[0]) == (BE | 2));
	CHECK(compare(tid(), child) == 0);
	CHECK(setprio(child, BE | 1) == 0 && priority(0) == (BE | 1));
	send_int(c.go[1], BE | 5);
	CHECK(get_int(c.out[0]) == (BE | 5) && priority(0) == (BE | 5));
	send_int(c.go[1], -1);
	CHECK(get_int(c.out[0]) == 1);
	close(c.go[0]);
	close(c.go[1]);
	close(c.out[0]);
	close(c.out[1]);
	puts("PASS explicit CLONE_IO thread has same TGID, distinct TID, shared updates");
}

static void permissions(void)
{
	if (geteuid() != 0) {
		puts("SKIP foreign UID check requires root");
		return;
	}
	int parent = tid();
	CHECK(setprio(0, BE | 3) == 0);
	pid_t child = fork();
	CHECK(child >= 0);
	if (child == 0) {
		CHECK(setresuid(65534, 65534, 65534) == 0);
		CHECK(setprio(0, BE | 4) == 0 && priority(0) == (BE | 4));
		CHECK(setprio(parent, BE | 6) == -1 && errno == EPERM);
		CHECK(setprio(0, 1 << 13) == -1 && errno == EPERM &&
		      priority(0) == (BE | 4));
		_exit(0);
	}
	int s;
	CHECK(waitpid(child, &s, 0) == child && WIFEXITED(s) &&
	      !WEXITSTATUS(s));
	CHECK(priority(0) == (BE | 3));
	puts("PASS unprivileged own best-effort, foreign owner and realtime denial");
}

int main(void)
{
	setvbuf(stdout, NULL, _IONBF, 0);
	fresh(-1, 0, 0, "empty-fork");
	fresh(-1, CLONE_IO, 0, "empty-clone-io");
	fresh(0, 0, 0, "explicit-none-fork");
	fresh(0, CLONE_IO, 0, "explicit-none-clone-io");
	fresh(BE | 6, 0, 0, "prioritized-fork");
	fresh(BE | 6, CLONE_IO, 0, "prioritized-clone-io");
	fresh(BE | 6, 0, 1, "pthread-tid-independent");
	CHECK(setprio(0, BE | 0x10 | 5) == 0 && priority(0) == (BE | 0x10 | 5));
	CHECK(setprio(0, INVALID) < 0 && errno == EINVAL &&
	      priority(0) == (BE | 0x10 | 5));
	CHECK(setprio(0, 4) < 0 && errno == EINVAL &&
	      priority(0) == (BE | 0x10 | 5));
	puts("PASS valid hint preserved and invalid requests leave context unchanged");
	permissions();
	shared_thread();
	return 0;
}
