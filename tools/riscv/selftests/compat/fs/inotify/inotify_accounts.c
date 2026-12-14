// SPDX-License-Identifier: MPL-2.0
// Changes global sysctls. Only run as root in a disposable guest.
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/inotify.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#define LIMIT "/proc/sys/fs/inotify/"
static const char *const files[] = { LIMIT "max_user_instances",
				    LIMIT "max_user_watches",
				    LIMIT "max_queued_events" };
static unsigned saved[3];

static unsigned get_limit(int index)
{
	FILE *input = fopen(files[index], "r");
	unsigned value;
	assert(input && fscanf(input, "%u", &value) == 1 && !fclose(input));
	return value;
}

static void set_limit(int index, unsigned value)
{
	int fd = open(files[index], O_WRONLY);
	char text[32];
	int len = snprintf(text, sizeof(text), "%u\n", value);
	assert(fd >= 0 && write(fd, text, len) == len && !close(fd));
	assert(get_limit(index) == value);
}

static void restore(void)
{
	for (int i = 0; i < 3; ++i)
		set_limit(i, saved[i]);
}

static void wait_ok(pid_t child)
{
	int status;
	assert(child > 0 && waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static void child_uid(uid_t uid)
{
	assert(!setgid(uid) && !setuid(uid));
	assert(open(files[0], O_WRONLY) == -1 && errno == EACCES);
}

static void check_accounts(void)
{
	set_limit(0, 1);
	set_limit(1, 1);
	int fd = inotify_init1(IN_NONBLOCK);
	assert(fd >= 0);
	// A watch added by another user still belongs to the original opener.
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		child_uid(23831);
		assert(inotify_add_watch(fd, "/", IN_OPEN) > 0);
		int own = inotify_init1(IN_NONBLOCK);
		assert(own >= 0 && inotify_add_watch(own, "/tmp", IN_OPEN) > 0);
		assert(inotify_init1(0) == -1 && errno == EMFILE);
		pid_t peer = fork();
		assert(peer >= 0);
		if (!peer) {
			assert(!close(own));
			assert(inotify_init1(0) == -1 && errno == EMFILE);
			_exit(0);
		}
		wait_ok(peer);
		assert(!close(own));
		_exit(0);
	}
	wait_ok(child);
	assert(inotify_add_watch(fd, "/tmp", IN_OPEN) == -1 && errno == ENOSPC);
	assert(!close(fd));
	puts("ACCOUNT_OWNER_PASS inherited=1 separate_uid=1 same_uid=1");
}

static void check_queue(void)
{
	set_limit(2, 1);
	int fd = inotify_init1(IN_NONBLOCK);
	assert(fd >= 0);
	set_limit(2, 0);
	int file = open("watched", O_CREAT | O_EXCL | O_RDWR, 0600);
	assert(file >= 0);
	int watch = inotify_add_watch(fd, "watched", IN_MODIFY | IN_ATTRIB);
	assert(watch > 0);
	assert(write(file, "a", 1) == 1 && !fchmod(file, 0644));
	assert(write(file, "b", 1) == 1);
	struct inotify_event e;
	assert(read(fd, &e, sizeof(e)) == sizeof(e));
	assert(e.mask == IN_MODIFY && e.wd == watch);
	assert(read(fd, &e, sizeof(e) - 1) == -1 && errno == EINVAL);
	struct pollfd p = {fd, POLLIN, 0};
	assert(poll(&p, 1, 0) == 1 && (p.revents & POLLIN));
	assert(read(fd, &e, sizeof(e)) == sizeof(e));
	assert(e.mask == IN_Q_OVERFLOW && e.wd == -1);
	assert(!poll(&p, 1, 0));
	assert(!close(fd));
	// The new queue has zero normal slots. ONESHOT still frees the watch.
	fd = inotify_init1(IN_NONBLOCK);
	assert(fd >= 0);
	assert(inotify_add_watch(fd, "watched", IN_MODIFY | IN_ONESHOT) > 0);
	assert(write(file, "c", 1) == 1);
	assert(read(fd, &e, sizeof(e)) == sizeof(e));
	assert(e.mask == IN_Q_OVERFLOW && e.wd == -1);
	assert(inotify_add_watch(fd, "/tmp", IN_OPEN) > 0);
	assert(!close(fd) && !close(file) && !unlink("watched"));
	puts("ACCOUNT_QUEUE_PASS slots=1,0 short_read=1 oneshot=1");
}

static void check_parallel(void)
{
	int start[2], report[2], finish[2];
	assert(!pipe(start) && !pipe(report) && !pipe(finish));
	pid_t children[8];
	for (int i = 0; i < 8; ++i) {
		children[i] = fork();
		assert(children[i] >= 0);
		if (!children[i]) {
			child_uid(23832);
			char c;
			assert(read(start[0], &c, 1) == 1);
			int fd = inotify_init1(IN_NONBLOCK);
			assert(fd >= 0 || errno == EMFILE);
			c = fd >= 0;
			assert(write(report[1], &c, 1) == 1);
			assert(read(finish[0], &c, 1) == 1);
			_exit(0);
		}
	}
	assert(write(start[1], "12345678", 8) == 8);
	int successes = 0;
	for (int i = 0; i < 8; ++i) {
		char c;
		assert(read(report[0], &c, 1) == 1);
		successes += c;
	}
	assert(write(finish[1], "12345678", 8) == 8);
	for (int i = 0; i < 8; ++i)
		wait_ok(children[i]);
	assert(successes == 1);
	puts("ACCOUNT_PARALLEL_PASS admitted=1 denied=7");
}

int main(void)
{
	assert(!getuid());
	for (int i = 0; i < 3; ++i)
		saved[i] = get_limit(i);
	char dir[] = "/tmp/notify-accounts.XXXXXX";
	assert(mkdtemp(dir) && !chdir(dir));
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		for (int i = 0; i < 3; ++i) {
			int fd = open(files[i], O_WRONLY);
			assert(fd >= 0);
			assert(write(fd, "-1\n", 3) == -1 && errno == EINVAL);
			assert(!close(fd) && get_limit(i) == saved[i]);
		}
		check_accounts();
		check_queue();
		check_parallel();
		_exit(0);
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	restore();
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
	assert(!chdir("/") && !rmdir(dir));
	puts("INOTIFY_ACCOUNTS_PASS restored=3");
}
