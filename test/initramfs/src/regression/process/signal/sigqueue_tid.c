// SPDX-License-Identifier: MPL-2.0

// LTP rt_sigqueueinfo01 targets a nonleader TID. Group-directed delivery must
// still reach another eligible thread, and reserved si_code checks use the TID.
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int signum;
static sigset_t signals;

static void transfer(int fd, void *data, size_t size, int writing)
{
	char *p = data;
	while (size) {
		ssize_t n = writing ? write(fd, p, size) : read(fd, p, size);
		if (n < 0 && errno == EINTR)
			continue;
		assert(n > 0);
		p += n;
		size -= n;
	}
}

static siginfo_t info(int code)
{
	siginfo_t result = { 0 };
	result.si_signo = SIGUSR2; // The syscall argument overrides this field.
	result.si_code = code;
	result.si_pid = getpid();
	result.si_uid = getuid();
	result.si_value.sival_int = 777;
	return result;
}

static siginfo_t receive(void)
{
	struct timespec deadline = { .tv_sec = 1 };
	siginfo_t result;
	// glibc normalizes SI_TKILL to SI_USER; inspect the kernel's raw siginfo.
	assert(syscall(SYS_rt_sigtimedwait, &signals, &result, &deadline,
		       sizeof(uint64_t)) == signum);
	assert(result.si_signo == signum);
	return result;
}

static void empty(void)
{
	struct timespec deadline = { 0 };
	assert(syscall(SYS_rt_sigtimedwait, &signals, NULL, &deadline,
		       sizeof(uint64_t)) == -1 &&
	       errno == EAGAIN);
}

struct worker {
	pthread_t handle;
	pid_t tid;
	int ready[2];
	int release[2];
};

static void *work(void *opaque)
{
	struct worker *w = opaque;
	pid_t tid = syscall(SYS_gettid);
	transfer(w->ready[1], &tid, sizeof(tid), 1);
	char command;
	transfer(w->release[0], &command, 1, 0);
	if (command == 'w') {
		siginfo_t result = receive();
		transfer(w->ready[1], &result, sizeof(result), 1);
	}
	return NULL;
}

static void start(struct worker *w)
{
	assert(!pipe(w->ready) && !pipe(w->release));
	assert(!pthread_create(&w->handle, NULL, work, w));
	transfer(w->ready[0], &w->tid, sizeof(w->tid), 0);
	assert(w->tid != getpid());
}

static void finish(struct worker *w, int consume)
{
	char command = consume ? 'w' : 'x';
	transfer(w->release[1], &command, 1, 1);
	if (consume) {
		siginfo_t result;
		transfer(w->ready[0], &result, sizeof(result), 0);
		assert(result.si_code == SI_QUEUE &&
		       result.si_value.sival_int == 777);
	}
	assert(!pthread_join(w->handle, NULL));
	for (int i = 0; i < 2; i++)
		assert(!close(w->ready[i]) && !close(w->release[i]));
}

static void *self_sender(void *unused)
{
	(void)unused;
	siginfo_t value = info(SI_KERNEL);
	long ret = syscall(SYS_rt_sigqueueinfo, syscall(SYS_gettid), signum,
			   &value);
	return (void *)(intptr_t)(ret < 0 ? errno : 0);
}

static void remote(int permission_test)
{
	int response[2], release[2];
	assert(!pipe(response) && !pipe(release));
	pid_t sender = getpid();
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		assert(!close(response[0]) && !close(release[1]));
		struct worker w;
		start(&w);
		transfer(response[1], &w.tid, sizeof(w.tid), 1);
		char command;
		transfer(release[0], &command, 1, 0);
		if (!permission_test) {
			siginfo_t result = receive();
			assert(result.si_code == SI_QUEUE &&
			       result.si_pid == sender &&
			       result.si_value.sival_int == 777);
			transfer(response[1], &result, sizeof(result), 1);
		}
		finish(&w, 0);
		assert(!close(response[1]) && !close(release[0]));
		_exit(0);
	}
	assert(!close(response[1]) && !close(release[0]));
	pid_t tid;
	transfer(response[0], &tid, sizeof(tid), 0);
	if (permission_test) {
		assert(!geteuid());
		assert(!setresgid(65534, 65534, 65534));
		assert(!setresuid(65534, 65534, 65534));
	}
	siginfo_t value = info(SI_QUEUE);
	long ret = syscall(SYS_rt_sigqueueinfo, tid, signum, &value);
	if (permission_test) {
		assert(ret == -1 && errno == EPERM);
		assert(syscall(SYS_rt_sigqueueinfo, tid, 0, &value) == -1 &&
		       errno == EPERM);
	} else
		assert(ret == 0);
	char command = 'x';
	transfer(release[1], &command, 1, 1);
	if (!permission_test) {
		siginfo_t result;
		transfer(response[0], &result, sizeof(result), 0);
		assert(result.si_uid == getuid());
	}
	int status;
	assert(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	       !WEXITSTATUS(status));
	assert(!close(response[0]) && !close(release[1]));
	empty();
}

static void verify(int variant)
{
	assert(!sigemptyset(&signals) && !sigaddset(&signals, signum));
	assert(!pthread_sigmask(SIG_BLOCK, &signals, NULL));
	pid_t self = syscall(SYS_gettid);
	siginfo_t value = info(SI_QUEUE);
	if (variant <= 2 || (variant >= 8 && variant <= 10) || variant == 17 ||
	    variant == 18 || variant == 19 || variant == 23) {
		struct worker w;
		start(&w);
		if (variant == 0) {
			assert(!syscall(SYS_rt_sigqueueinfo, w.tid, signum,
					&value));
			siginfo_t result = receive();
			assert(result.si_code == SI_QUEUE &&
			       result.si_pid == getpid() &&
			       result.si_uid == getuid() &&
			       result.si_value.sival_int == 777);
		} else if (variant == 1) {
			assert(!kill(w.tid, signum));
			assert(receive().si_code == SI_USER);
		} else if (variant == 2) {
			assert(!syscall(SYS_rt_sigqueueinfo, w.tid, 0, &value));
			empty();
		} else if (variant >= 8 && variant <= 10) {
			int codes[] = { SI_USER, SI_KERNEL, SI_TKILL };
			value.si_code = codes[variant - 8];
			assert(syscall(SYS_rt_sigqueueinfo, w.tid, signum,
				       &value) == -1 &&
			       errno == EPERM);
		} else if (variant == 17) {
			assert(syscall(SYS_rt_tgsigqueueinfo, w.tid, w.tid,
				       signum, &value) == -1 &&
			       errno == ESRCH);
		} else if (variant == 18) {
			assert(!syscall(SYS_rt_tgsigqueueinfo, getpid(), w.tid,
					signum, &value));
			empty();
			finish(&w, 1);
			return;
		} else if (variant == 19) {
			pid_t exited = w.tid;
			finish(&w, 0);
			assert(syscall(SYS_rt_sigqueueinfo, exited, signum,
				       &value) == -1 &&
			       errno == ESRCH);
			return;
		} else {
			for (int i = 0; i < 4; i++) {
				value.si_value.sival_int = i;
				assert(!syscall(SYS_rt_sigqueueinfo, w.tid,
						signum, &value));
			}
			for (int i = 0; i < 4; i++)
				assert(receive().si_value.sival_int == i);
			empty();
		}
		finish(&w, 0);
	} else if (variant == 3 || variant == 4) {
		long ret = variant == 3 ?
				   syscall(SYS_rt_sigqueueinfo, self, 0, NULL) :
				   syscall(SYS_rt_tgsigqueueinfo, getpid(),
					   self, 0, NULL);
		assert(ret == -1 && errno == EFAULT);
	} else if (variant >= 5 && variant <= 7) {
		int codes[] = { SI_USER, SI_KERNEL, SI_TKILL };
		value.si_code = codes[variant - 5];
		assert(!syscall(SYS_rt_sigqueueinfo, self, signum, &value));
		assert(receive().si_code == value.si_code);
	} else if (variant == 11) {
		value.si_code = SI_KERNEL;
		assert(!syscall(SYS_rt_tgsigqueueinfo, getpid(), self, signum,
				&value));
		assert(receive().si_code == SI_KERNEL);
	} else if (variant >= 12 && variant <= 14) {
		int invalid[] = { -1, 65, 256 };
		assert(syscall(SYS_rt_sigqueueinfo, self, invalid[variant - 12],
			       &value) == -1 &&
		       errno == EINVAL);
	} else if (variant == 15 || variant == 16 || variant == 25) {
		pid_t tgid = variant == 15 ? 0 : getpid();
		pid_t tid = variant == 25 ? -1 : variant == 16 ? 0 : self;
		assert(syscall(SYS_rt_tgsigqueueinfo, tgid, tid, signum,
			       &value) == -1 &&
		       errno == EINVAL);
	} else if (variant == 20 || variant == 21) {
		remote(variant == 21);
	} else if (variant == 22) {
		pthread_t thread;
		assert(!pthread_create(&thread, NULL, self_sender, NULL));
		void *error;
		assert(!pthread_join(thread, &error) && !error);
		assert(receive().si_code == SI_KERNEL);
	} else if (variant == 24) {
		assert(syscall(SYS_rt_sigqueueinfo, 0, signum, &value) == -1 &&
		       errno == ESRCH);
	} else if (variant == 26) {
		assert(syscall(SYS_rt_tgsigqueueinfo, getpid(), self, 256,
			       &value) == -1 &&
		       errno == EINVAL);
	} else
		assert(0);
	empty();
}

int main(void)
{
	signum = SIGRTMIN + 2;
	int passed = 0;
	for (int variant = 0; variant < 27; variant++) {
		fflush(NULL);
		pid_t child = fork();
		assert(child >= 0);
		if (!child) {
			alarm(4);
			verify(variant);
			_exit(0);
		}
		int status;
		assert(waitpid(child, &status, 0) == child);
		int valid = WIFEXITED(status) && !WEXITSTATUS(status);
		passed += valid;
		printf("SIGQUEUE_TID_CASE variant=%d status=%d passed=%d\n",
		       variant, status, valid);
	}
	printf("SIGQUEUE_TID_%s cases=%d/27\n", passed == 27 ? "PASS" : "FAIL",
	       passed);
	return passed != 27;
}
