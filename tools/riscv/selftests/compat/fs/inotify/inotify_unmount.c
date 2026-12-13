// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/inotify.h>
#include <sys/mount.h>
#include <unistd.h>

int main(void)
{
	char mountpoint[] = "/tmp/inotify-unmount-XXXXXX";
	assert(mkdtemp(mountpoint));
	assert(mount("none", mountpoint, "tmpfs", 0, NULL) == 0);

	int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
	assert(fd >= 0);
	int watch = inotify_add_watch(fd, mountpoint, IN_ATTRIB | IN_ONESHOT);
	assert(watch >= 0);
	assert(umount(mountpoint) == 0);

	struct inotify_event events[2];
	assert(read(fd, events, sizeof(events)) == (ssize_t)sizeof(events));
	assert(events[0].wd == watch && events[0].mask == IN_UNMOUNT &&
	       events[0].len == 0);
	assert(events[1].wd == watch && events[1].mask == IN_IGNORED &&
	       events[1].len == 0);
	assert(inotify_rm_watch(fd, watch) == -1 && errno == EINVAL);
	assert(read(fd, events, sizeof(events)) == -1 && errno == EAGAIN);

	assert(close(fd) == 0);
	assert(rmdir(mountpoint) == 0);
	puts("INOTIFY_UNMOUNT_PASS");
	return 0;
}
