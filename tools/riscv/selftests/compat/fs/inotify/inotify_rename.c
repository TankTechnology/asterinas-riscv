// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/inotify.h>
#include <unistd.h>

static const struct inotify_event *next_event(const char *buffer, size_t count,
					     size_t *offset)
{
	assert(count - *offset >= sizeof(struct inotify_event));
	const struct inotify_event *event =
		(const struct inotify_event *)(buffer + *offset);
	assert(count - *offset - sizeof(*event) >= event->len);
	*offset += sizeof(*event) + event->len;
	return event;
}

int main(void)
{
	char temp[] = "/tmp/inotify-rename-XXXXXX";
	char file[sizeof(temp) + sizeof("/old")];
	_Alignas(struct inotify_event) char buffer[1024];
	assert(mkdtemp(temp) != NULL);
	assert(snprintf(file, sizeof(file), "%s/old", temp) > 0);

	int dirfd = open(temp, O_RDONLY | O_DIRECTORY);
	assert(dirfd >= 0);
	int fd = openat(dirfd, "old", O_CREAT | O_EXCL | O_WRONLY, 0600);
	assert(fd >= 0 && close(fd) == 0);

	int queue = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
	assert(queue >= 0);
	int parent = inotify_add_watch(queue, temp, IN_MOVED_FROM | IN_MOVED_TO);
	int watched = inotify_add_watch(queue, file, IN_MOVE_SELF);
	assert(parent >= 0 && watched >= 0);
	assert(renameat(dirfd, "old", dirfd, "new") == 0);

	ssize_t count = read(queue, buffer, sizeof(buffer));
	assert(count > 0);
	size_t offset = 0;
	const struct inotify_event *from = next_event(buffer, count, &offset);
	const struct inotify_event *to = next_event(buffer, count, &offset);
	const struct inotify_event *self = next_event(buffer, count, &offset);
	assert(from->wd == parent && from->mask == IN_MOVED_FROM &&
	       from->len > 0 && strcmp(from->name, "old") == 0);
	assert(to->wd == parent && to->mask == IN_MOVED_TO &&
	       to->len > 0 && strcmp(to->name, "new") == 0);
	assert(from->cookie != 0 && from->cookie == to->cookie);
	assert(self->wd == watched && self->mask == IN_MOVE_SELF &&
	       self->cookie == 0 && self->len == 0);
	assert(offset == (size_t)count);

	/* Only one unread self notification is kept for consecutive identical moves. */
	assert(inotify_rm_watch(queue, parent) == 0);
	assert(read(queue, buffer, sizeof(buffer)) == sizeof(struct inotify_event));
	assert(renameat(dirfd, "new", dirfd, "moved") == 0);
	assert(renameat(dirfd, "moved", dirfd, "new") == 0);
	assert(read(queue, buffer, sizeof(buffer)) == sizeof(struct inotify_event));
	offset = 0;
	self = next_event(buffer, sizeof(struct inotify_event), &offset);
	assert(self->wd == watched && self->mask == IN_MOVE_SELF &&
	       self->cookie == 0 && self->len == 0);

	assert(close(queue) == 0);
	assert(unlinkat(dirfd, "new", 0) == 0 && close(dirfd) == 0);
	assert(rmdir(temp) == 0);
	puts("INOTIFY_RENAME_PASS");
	return 0;
}
