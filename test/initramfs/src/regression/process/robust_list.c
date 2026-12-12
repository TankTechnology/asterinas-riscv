// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <linux/futex.h>
#include <pthread.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

/* Public-ABI regressions for live registration, owner death, and list bounds. */
struct node {
	struct robust_list link;
	uint32_t word;
};
struct shared {
	struct robust_list_head head;
	struct node nodes[3];
	pthread_mutex_t mutex;
};

static void reap(pid_t child)
{
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static void registration(void)
{
	struct robust_list_head *original = NULL, *value = NULL;
	size_t len = 0;
	assert(syscall(SYS_get_robust_list, 0, &original, &len) == 0);
	assert(len == sizeof(*original));
	errno = 0;
	assert(syscall(SYS_set_robust_list, NULL, len - 1) == -1 &&
	       errno == EINVAL);
	/* Invalid addresses are recorded, not dereferenced during registration. */
	assert(syscall(SYS_set_robust_list, (void *)1, len) == 0);
	assert(syscall(SYS_get_robust_list, getpid(), &value, &len) == 0);
	assert(value == (void *)1);
	assert(syscall(SYS_set_robust_list, original, len) == 0);
	len = 0;
	errno = 0;
	assert(syscall(SYS_get_robust_list, 0, (void *)1, &len) == -1 &&
	       errno == EFAULT);
	assert(len == sizeof(*original));
	value = (void *)17;
	errno = 0;
	assert(syscall(SYS_get_robust_list, 0, &value, (void *)1) == -1 &&
	       errno == EFAULT);
	assert(value == (void *)17);
	errno = 0;
	assert(syscall(SYS_get_robust_list, -1, &value, &len) == -1 &&
	       errno == ESRCH);
}

static void live_list(int mode)
{
	struct shared *s = mmap(NULL, sizeof(*s), PROT_READ | PROT_WRITE,
				MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	assert(s != MAP_FAILED);
	pid_t child = fork();
	assert(child >= 0);
	if (child == 0) {
		alarm(3);
		s->head.list.next = &s->head.list;
		s->head.futex_offset = offsetof(struct node, word);
		assert(syscall(SYS_set_robust_list, &s->head,
			       sizeof(s->head)) == 0);
		uint32_t tid = syscall(SYS_gettid);
		s->nodes[0].word = tid;
		s->nodes[1].word = tid | FUTEX_WAITERS;
		s->nodes[2].word =
			12345; /* Another owner must be left alone. */
		s->head.list.next = &s->nodes[0].link;
		s->nodes[0].link.next = &s->nodes[1].link;
		s->nodes[1].link.next = &s->nodes[2].link;
		s->nodes[2].link.next = &s->head.list;
		if (mode == 1) /* An in-list pending entry is handled once. */
			s->head.list_op_pending = &s->nodes[1].link;
		if (mode == 2) { /* A pending-only acquired lock. */
			s->head.list.next = &s->head.list;
			s->head.list_op_pending = &s->nodes[0].link;
		}
		if (mode == 3) /* A malformed cycle must not hang exit. */
			s->nodes[2].link.next = &s->nodes[0].link;
		if (mode == 4) { /* The header itself is not a lock entry. */
			s->head.list.next = &s->head.list;
			s->head.futex_offset =
				(char *)&s->nodes[0].word - (char *)&s->head;
		}
		if (mode == 5) {
			assert(syscall(SYS_set_robust_list, (void *)1,
				       sizeof(s->head)) == 0);
		}
		if (mode == 6) {
			execl("/bin/true", "true", NULL);
			_exit(101);
		}
		syscall(SYS_exit, 0);
		_exit(102);
	}
	reap(child);
	if (mode == 4 || mode == 5) {
		assert((s->nodes[0].word & FUTEX_OWNER_DIED) == 0);
	} else {
		assert(s->nodes[0].word == FUTEX_OWNER_DIED);
		if (mode != 2)
			assert(s->nodes[1].word ==
			       (FUTEX_WAITERS | FUTEX_OWNER_DIED));
	}
	assert(s->nodes[2].word == 12345);
	assert(munmap(s, sizeof(*s)) == 0);
}

static void pthread_owner_death(void)
{
	struct shared *s = mmap(NULL, sizeof(*s), PROT_READ | PROT_WRITE,
				MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	assert(s != MAP_FAILED);
	pthread_mutexattr_t attr;
	assert(pthread_mutexattr_init(&attr) == 0);
	assert(pthread_mutexattr_setpshared(&attr, PTHREAD_PROCESS_SHARED) ==
	       0);
	assert(pthread_mutexattr_setrobust(&attr, PTHREAD_MUTEX_ROBUST) == 0);
	assert(pthread_mutex_init(&s->mutex, &attr) == 0);
	assert(pthread_mutexattr_destroy(&attr) == 0);
	pid_t child = fork();
	assert(child >= 0);
	if (child == 0) {
		assert(pthread_mutex_lock(&s->mutex) == 0);
		_exit(0);
	}
	reap(child);
	struct timespec deadline;
	assert(clock_gettime(CLOCK_REALTIME, &deadline) == 0);
	deadline.tv_sec += 2;
	assert(pthread_mutex_timedlock(&s->mutex, &deadline) == EOWNERDEAD);
	assert(pthread_mutex_consistent(&s->mutex) == 0);
	assert(pthread_mutex_unlock(&s->mutex) == 0);
	assert(pthread_mutex_destroy(&s->mutex) == 0);
	assert(munmap(s, sizeof(*s)) == 0);
}

static void query_permissions(void)
{
	assert(geteuid() == 0);
	pid_t parent = getpid(), child = fork();
	assert(child >= 0);
	if (child == 0) {
		struct robust_list_head *head;
		size_t len;
		assert(setgid(65534) == 0);
		assert(setuid(65534) == 0);
		errno = 0;
		assert(syscall(SYS_get_robust_list, parent, &head, &len) ==
			       -1 &&
		       errno == EPERM);
		_exit(0);
	}
	reap(child);
}

struct thread_query {
	struct robust_list_head head;
	int ready[2];
	int release[2];
};

static void *query_worker(void *arg)
{
	struct thread_query *q = arg;
	pid_t tid = syscall(SYS_gettid);
	q->head.list.next = &q->head.list;
	assert(syscall(SYS_set_robust_list, &q->head, sizeof(q->head)) == 0);
	assert(write(q->ready[1], &tid, sizeof(tid)) == sizeof(tid));
	char byte;
	assert(read(q->release[0], &byte, 1) == 1);
	return NULL;
}

static void query_other_thread(void)
{
	struct thread_query q = { 0 };
	assert(pipe(q.ready) == 0 && pipe(q.release) == 0);
	pthread_t thread;
	assert(pthread_create(&thread, NULL, query_worker, &q) == 0);
	pid_t tid;
	assert(read(q.ready[0], &tid, sizeof(tid)) == sizeof(tid));
	struct robust_list_head *head = NULL;
	size_t len = 0;
	assert(syscall(SYS_get_robust_list, tid, &head, &len) == 0);
	assert(head == &q.head && len == sizeof(q.head));
	assert(write(q.release[1], "x", 1) == 1);
	assert(pthread_join(thread, NULL) == 0);
	close(q.ready[0]);
	close(q.ready[1]);
	close(q.release[0]);
	close(q.release[1]);
}

struct join_list {
	struct robust_list_head head;
	struct node nodes[2048];
};

static void *exit_with_many_locks(void *arg)
{
	struct join_list *list = arg;
	uint32_t tid = syscall(SYS_gettid);
	list->head.futex_offset = offsetof(struct node, word);
	list->head.list.next = &list->nodes[0].link;
	for (unsigned i = 0; i < 2048; i++) {
		list->nodes[i].word = tid;
		list->nodes[i].link.next = i == 2047 ? &list->head.list :
						       &list->nodes[i + 1].link;
	}
	assert(syscall(SYS_set_robust_list, &list->head, sizeof(list->head)) ==
	       0);
	return NULL;
}

static void join_observes_completed_cleanup(void)
{
	struct join_list *list = calloc(1, sizeof(*list));
	assert(list != NULL);
	pthread_t thread;
	assert(pthread_create(&thread, NULL, exit_with_many_locks, list) == 0);
	assert(pthread_join(thread, NULL) == 0);
	for (unsigned i = 0; i < 2048; i++)
		assert(list->nodes[i].word == FUTEX_OWNER_DIED);
	free(list);
}

static void pending_unlock_wakes_waiter(void)
{
	struct shared *s = mmap(NULL, sizeof(*s), PROT_READ | PROT_WRITE,
				MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	assert(s != MAP_FAILED);
	int ready[2], start[2];
	assert(pipe(ready) == 0 && pipe(start) == 0);
	pid_t child = fork();
	assert(child >= 0);
	if (child == 0) {
		s->head.list.next = &s->head.list;
		s->head.futex_offset = offsetof(struct node, word);
		assert(syscall(SYS_set_robust_list, &s->head,
			       sizeof(s->head)) == 0);
		s->head.list_op_pending = &s->nodes[0].link;
		assert(write(ready[1], "x", 1) == 1);
		char byte;
		assert(read(start[0], &byte, 1) == 1);
		usleep(200000);
		syscall(SYS_exit, 0);
		_exit(101);
	}
	char byte;
	assert(read(ready[0], &byte, 1) == 1);
	assert(write(start[1], "x", 1) == 1);
	struct timespec timeout = { .tv_sec = 2 };
	assert(syscall(SYS_futex, &s->nodes[0].word, FUTEX_WAIT, 0, &timeout,
		       NULL, 0) == 0);
	reap(child);
	assert(s->nodes[0].word == 0);
	close(ready[0]);
	close(ready[1]);
	close(start[0]);
	close(start[1]);
	assert(munmap(s, sizeof(*s)) == 0);
}

int main(void)
{
	setbuf(stdout, NULL);
	alarm(40);
	unsigned passed = 0;
	for (int index = 0; index < 13; index++) {
		pid_t child = fork();
		assert(child >= 0);
		if (child == 0) {
			alarm(5);
			if (index == 0)
				registration();
			else if (index <= 7)
				live_list(index - 1);
			else if (index == 8)
				pthread_owner_death();
			else if (index == 9)
				query_permissions();
			else if (index == 10)
				query_other_thread();
			else if (index == 11)
				join_observes_completed_cleanup();
			else
				pending_unlock_wakes_waiter();
			_exit(0);
		}
		int status;
		assert(waitpid(child, &status, 0) == child);
		int ok = WIFEXITED(status) && WEXITSTATUS(status) == 0;
		passed += ok;
		printf("ROBUST_LIST_CASE index=%d status=%d passed=%d\n", index,
		       status, ok);
	}
	printf("ROBUST_LIST_COMPLETE passed=%u/13\n", passed);
	return passed == 13 ? 0 : 1;
}
