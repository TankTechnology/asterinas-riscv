// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <unistd.h>

static void expect_absent(int dir, const char *name)
{
	assert(openat(dir, name, O_RDONLY) == -1 && errno == ENOENT);
}

int main(void)
{
	char group[] = "/sys/fs/cgroup/cgroup-removal.XXXXXX";
	char alias[] = "/tmp/cgroup-mirror.XXXXXX";
	assert(mkdtemp(group));
	assert(mkdtemp(alias));
	assert(mount("none", alias, "cgroup2", 0, NULL) == 0);
	int root = open(alias, O_DIRECTORY | O_RDONLY);
	assert(root >= 0);
	int parent =
		openat(root, strrchr(group, '/') + 1, O_DIRECTORY | O_RDONLY);
	assert(parent >= 0);

	for (int i = 0; i < 8; ++i) {
		assert(mkdirat(parent, "scope", 0755) == 0);
		assert(rmdir(group) == -1 && errno == EBUSY);
		int dir = openat(parent, "scope", O_DIRECTORY | O_RDONLY);
		assert(dir >= 0);
		int events = openat(dir, "cgroup.events", O_RDONLY);
		int procs = openat(dir, "cgroup.procs", O_RDONLY);
		assert(events >= 0 && procs >= 0);
		char buf[128];
		assert(read(events, buf, sizeof(buf)) > 0);
		struct pollfd fd = { .fd = events, .events = POLLPRI };
		assert(poll(&fd, 1, 0) == 0);

		/* Delete through a different mount from the cached lookup. */
		int original = open(group, O_DIRECTORY | O_RDONLY);
		assert(original >= 0);
		assert(unlinkat(original, "scope", AT_REMOVEDIR) == 0);
		assert(poll(&fd, 1, 1000) == 1);
		assert((fd.revents & (POLLPRI | POLLERR)) ==
		       (POLLPRI | POLLERR));
		assert(pread(events, buf, sizeof(buf), 0) == -1 &&
		       errno == ENODEV);
		assert(read(procs, buf, sizeof(buf)) == -1 && errno == ENODEV);
		expect_absent(dir, "cgroup.events");
		expect_absent(parent, "scope");
		assert(mkdirat(dir, "detached", 0755) == -1 && errno == ENOENT);

		assert(mkdirat(original, "scope", 0755) == 0);
		int fresh = openat(parent, "scope/cgroup.events", O_RDONLY);
		assert(fresh >= 0 && read(fresh, buf, sizeof(buf)) > 0);
		expect_absent(dir, "cgroup.events");
		assert(close(fresh) == 0);
		assert(unlinkat(parent, "scope", AT_REMOVEDIR) == 0);
		assert(close(original) == 0);
		assert(close(procs) == 0);
		assert(close(events) == 0);
		assert(close(dir) == 0);
	}
	assert(close(parent) == 0 && close(root) == 0);
	assert(rmdir(group) == 0);
	assert(umount(alias) == 0 && rmdir(alias) == 0);
	puts("CGROUP_REMOVAL_PASS cycles=8 mounts=2");
}
