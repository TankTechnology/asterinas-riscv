// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/inotify.h>
#include <unistd.h>

static void expect_events(int fd, int wd, const unsigned *events, size_t count)
{
	char data[1024]
		__attribute__((aligned(__alignof__(struct inotify_event))));
	struct pollfd pollfd = { .fd = fd, .events = POLLIN };
	while (count) {
		assert(poll(&pollfd, 1, 1000) == 1);
		ssize_t n = read(fd, data, sizeof(data));
		assert(n > 0);
		for (ssize_t pos = 0; pos < n;) {
			struct inotify_event *ev =
				(struct inotify_event *)(data + pos);
			assert(count && ev->wd == wd && ev->mask == *events);
			pos += sizeof(*ev) + ev->len;
			events++;
			count--;
		}
	}
	assert(read(fd, data, sizeof(data)) == -1 && errno == EAGAIN);
}

int main(void)
{
	char dir[] = "/tmp/event-case-XXXXXX", link[64];
	setbuf(stdout, NULL);
	assert(mkdtemp(dir) && chdir(dir) == 0);
	int plain = inotify_init1(IN_NONBLOCK);
	int excl = inotify_init1(IN_NONBLOCK);
	int self = inotify_init1(IN_NONBLOCK);
	assert(plain >= 0 && excl >= 0 && self >= 0);
	int p = inotify_add_watch(plain, ".", IN_MODIFY | IN_CLOSE_WRITE);
	int e = inotify_add_watch(excl, ".",
				  IN_MODIFY | IN_CLOSE_WRITE | IN_EXCL_UNLINK);
	assert(p >= 0 && e >= 0);
	int fd = open("a", O_CREAT | O_EXCL | O_RDWR, 0600);
	assert(fd >= 0 && unlink("a") == 0);
	int alias = dup(fd);
	assert(alias >= 0);
	snprintf(link, sizeof(link), "/proc/self/fd/%d", alias);
	int s = inotify_add_watch(self, link,
				  IN_DELETE_SELF | IN_CLOSE_WRITE | IN_MODIFY);
	assert(s >= 0 && close(fd) == 0);
	expect_events(self, s, NULL, 0);
	assert(write(alias, "x", 1) == 1 && close(alias) == 0);
	const unsigned child[] = { IN_MODIFY, IN_CLOSE_WRITE };
	const unsigned inode[] = { IN_MODIFY, IN_CLOSE_WRITE, IN_DELETE_SELF,
				   IN_IGNORED };
	expect_events(plain, p, child, 2);
	expect_events(excl, e, NULL, 0);
	expect_events(self, s, inode, 4);
	puts("UNLINK_LAST_CLOSE_PASS");

	fd = open("a", O_CREAT | O_EXCL | O_RDWR, 0600);
	int replacement = open("b", O_CREAT | O_EXCL | O_RDONLY, 0600);
	assert(fd >= 0 && replacement >= 0 && close(replacement) == 0);
	assert(rename("b", "a") == 0);
	assert(write(fd, "y", 1) == 1 && close(fd) == 0);
	expect_events(plain, p, child, 2);
	expect_events(excl, e, NULL, 0);
	assert(unlink("a") == 0);
	assert(close(plain) == 0 && close(excl) == 0 && close(self) == 0);
	assert(chdir("/") == 0 && rmdir(dir) == 0);
	puts("RENAME_EXCL_UNLINK_PASS");
	return 0;
}
