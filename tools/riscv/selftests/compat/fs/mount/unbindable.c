// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static const char *src = "/tmp/unbindable-test/src";
static const char *dst = "/tmp/unbindable-test/dst";
static const char *src_child = "/tmp/unbindable-test/src/child";

static bool mountinfo_has_unbindable(const char *path)
{
	FILE *mountinfo = fopen("/proc/self/mountinfo", "r");
	char *line = NULL;
	size_t size = 0;
	bool found = false;

	assert(mountinfo);
	while (getline(&line, &size, mountinfo) >= 0) {
		char mountpoint[256];
		int optional = 0;

		if (sscanf(line, "%*s %*s %*s %*s %255s %*s %n", mountpoint,
			   &optional) != 1 ||
		    strcmp(mountpoint, path) != 0)
			continue;
		char *separator = strstr(line + optional, " - ");
		char *flag = strstr(line + optional, "unbindable ");
		found = separator && flag && flag < separator;
		break;
	}
	free(line);
	assert(fclose(mountinfo) == 0);
	return found;
}

static void clone_and_check(bool new_user_ns)
{
	pid_t child = fork();
	assert(child >= 0);
	if (child == 0) {
		assert(unshare(CLONE_NEWNS | (new_user_ns ? CLONE_NEWUSER : 0))
		       == 0);
		assert(mountinfo_has_unbindable(src_child));
		assert(mount(src_child, dst, NULL, MS_BIND, NULL) == -1);
		assert(errno == EINVAL);
		for (int recursive = 0; recursive <= 1; recursive++) {
			int flags = MS_BIND | (recursive ? MS_REC : 0);

			if (new_user_ns) {
				/* The locked child cannot be exposed or pruned. */
				assert(mount(src, dst, NULL, flags, NULL) == -1);
				assert(errno == (recursive ? EPERM : EINVAL));
				continue;
			}
			assert(mount(src, dst, NULL, flags, NULL) == 0);
			assert(access("/tmp/unbindable-test/dst/child/underlay", F_OK) == 0);
			assert(access("/tmp/unbindable-test/dst/child/overlay", F_OK) == -1);
			assert(errno == ENOENT);
			assert(umount(dst) == 0);
		}
		assert(mountinfo_has_unbindable(src_child));
		assert(access("/tmp/unbindable-test/src/child/overlay", F_OK) == 0);
		_exit(0);
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static void check_unprivileged(void)
{
	pid_t child = fork();
	assert(child >= 0);
	if (child == 0) {
		assert(setgid(65534) == 0 && setuid(65534) == 0);
		errno = 0;
		assert(mount(NULL, src_child, NULL, MS_PRIVATE, NULL) == -1);
		assert(errno == EPERM);
		struct mount_attr attr = { .propagation = MS_PRIVATE };
		errno = 0;
		assert(syscall(SYS_mount_setattr, AT_FDCWD, src_child, 0, &attr,
			       sizeof(attr)) == -1);
		assert(errno == EPERM);
		errno = 0;
		assert(mount(src, dst, NULL, MS_BIND | MS_REC, NULL) == -1);
		assert(errno == EPERM);
		_exit(0);
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

int main(void)
{
	assert(unshare(CLONE_NEWNS) == 0);
	assert(mkdir("/tmp/unbindable-test", 0755) == 0);
	assert(mkdir(src, 0755) == 0);
	assert(mkdir(dst, 0755) == 0);
	assert(mount("tmpfs", src, "tmpfs", 0, NULL) == 0);
	assert(mkdir(src_child, 0755) == 0);
	int fd = open("/tmp/unbindable-test/src/child/underlay",
		      O_CREAT | O_WRONLY | O_EXCL, 0600);
	assert(fd >= 0 && close(fd) == 0);
	assert(mount("tmpfs", src_child, "tmpfs", 0, NULL) == 0);
	fd = open("/tmp/unbindable-test/src/child/overlay",
		  O_CREAT | O_WRONLY | O_EXCL, 0600);
	assert(fd >= 0 && close(fd) == 0);
	assert(mount(NULL, src_child, NULL, MS_UNBINDABLE, NULL) == 0);
	assert(mountinfo_has_unbindable(src_child));
	errno = 0;
	assert(mount(src_child, dst, NULL, MS_BIND, NULL) == -1 && errno == EINVAL);
	assert(mount(src, dst, NULL, MS_BIND | MS_REC, NULL) == 0);
	assert(access("/tmp/unbindable-test/dst/child/underlay", F_OK) == 0);
	assert(access("/tmp/unbindable-test/dst/child/overlay", F_OK) == -1 &&
	       errno == ENOENT);
	assert(access("/tmp/unbindable-test/src/child/overlay", F_OK) == 0);
	assert(umount(dst) == 0);
	clone_and_check(false);
	clone_and_check(true);
	check_unprivileged();
	assert(mountinfo_has_unbindable(src_child));
	assert(mount(NULL, src_child, NULL, MS_PRIVATE, NULL) == 0);
	assert(!mountinfo_has_unbindable(src_child));
	assert(mount(src_child, dst, NULL, MS_BIND, NULL) == 0);
	assert(umount(dst) == 0);
	assert(umount(src_child) == 0);
	assert(umount(src) == 0);
	assert(rmdir(dst) == 0 && rmdir(src) == 0);
	assert(rmdir("/tmp/unbindable-test") == 0);
	puts("MOUNT_UNBINDABLE_REGRESSION_PASS");
	return 0;
}
