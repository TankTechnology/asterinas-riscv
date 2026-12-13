// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/fanotify.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

static void check_mount(void)
{
	assert(!mkdir("tree", 0700));
	assert(!mount("tmpfs", "tree", "tmpfs", 0, "size=1m"));
	int fd = syscall(SYS_open_tree, AT_FDCWD, "tree", OPEN_TREE_CLOEXEC);
	assert(fd >= 0 && (fcntl(fd, F_GETFD) & FD_CLOEXEC));
	close(fd);
	fd = syscall(SYS_open_tree, AT_FDCWD, "tree", OPEN_TREE_CLONE);
	assert(fd >= 0);
	close(fd);
	fd = syscall(SYS_fspick, AT_FDCWD, "tree", FSPICK_CLOEXEC);
	assert(fd >= 0 && (fcntl(fd, F_GETFD) & FD_CLOEXEC));
	close(fd);
	struct mount_attr attr = { .attr_set = MOUNT_ATTR_RDONLY };
	assert(!syscall(SYS_mount_setattr, AT_FDCWD, "tree", 0, &attr,
			sizeof(attr)));
	assert(creat("tree/data", 0600) == -1 && errno == EROFS);
	assert(!umount("tree"));
	assert(!rmdir("tree"));
	puts("MOUNT_API_PASS");
}

static void check_handles(void)
{
	assert(!mkdir("cg", 0700));
	assert(!mount("none", "cg", "cgroup2", 0, NULL));
	int fd = open("cg", O_RDONLY | O_DIRECTORY);
	assert(fd >= 0);
	struct {
		struct file_handle h;
		unsigned char data[8];
	} buf = { 0 };
	int id;
	assert(name_to_handle_at(fd, "", &buf.h, &id, AT_EMPTY_PATH) == -1 &&
	       errno == EOVERFLOW && buf.h.handle_bytes == 8);
	assert(!name_to_handle_at(fd, "", &buf.h, &id, AT_EMPTY_PATH));
	int next = open_by_handle_at(fd, &buf.h, O_RDONLY | O_CLOEXEC);
	assert(next >= 0);
	struct stat a, b;
	assert(!fstat(fd, &a) && !fstat(next, &b) && a.st_ino == b.st_ino);
	close(next);
	// The original root handle may already start with 1.
	memset(buf.data, 0xff, sizeof(buf.data));
	assert(open_by_handle_at(fd, &buf.h, O_RDONLY) == -1 && errno == ESTALE);
	close(fd);
	assert(!umount("cg"));
	assert(!rmdir("cg"));
	puts("CGROUP_HANDLE_PASS");
}

static void check_fanotify(void)
{
	int file = creat("watched", 0600);
	assert(file >= 0);
	close(file);
	int fd = fanotify_init(FAN_NONBLOCK | FAN_CLOEXEC, O_RDONLY);
	assert(fd >= 0);
	assert(!fanotify_mark(fd, FAN_MARK_ADD, FAN_OPEN | FAN_MODIFY,
			      AT_FDCWD, "watched"));
	assert(!fanotify_mark(fd, FAN_MARK_REMOVE, FAN_MODIFY, AT_FDCWD,
			      "watched"));
	file = open("watched", O_RDONLY);
	assert(file >= 0);
	close(file);
	struct fanotify_event_metadata event;
	assert(read(fd, &event, sizeof(event)) == sizeof(event));
	assert(event.mask == FAN_OPEN && event.vers == FANOTIFY_METADATA_VERSION);
	assert(!fanotify_mark(fd, FAN_MARK_FLUSH, 0, AT_FDCWD, NULL));
	close(fd);
	unlink("watched");
	puts("FANOTIFY_PASS");
}

int main(void)
{
	check_fanotify();
	check_mount();
	check_handles();
	return 0;
}
