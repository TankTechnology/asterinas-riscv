// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#include "../common/test.h"

#define CGROUP_ROOT "/sys/fs/cgroup"
#define DELEGATE_ID 65534

static char mount_dir[] = "/tmp/aster-cgroup-mount.XXXXXX";
static char directory[] = CGROUP_ROOT "/aster-delegate.XXXXXX";
static pid_t parent_pid, outsider;
static int mounted;

static void make_path(char path[PATH_MAX], const char *directory,
		      const char *name)
{
	int length = snprintf(path, PATH_MAX, "%s/%s", directory, name);
	if (length < 0 || length >= PATH_MAX)
		abort();
}

static int move_to(int fd, pid_t pid)
{
	char value[32];
	int length = snprintf(value, sizeof(value), "%d", pid);
	ssize_t written = write(fd, value, length);
	if (written < 0)
		return -1;
	if (written != length)
		abort();
	return 0;
}

static void expect_access(const char *path, uid_t uid, gid_t gid, mode_t mode)
{
	struct stat st;
	CHECK(stat(path, &st));
	CHECK_WITH(st.st_uid, _ret == uid);
	CHECK_WITH(st.st_gid, _ret == gid);
	CHECK_WITH(st.st_mode & 0777, _ret == mode);
}

static void cleanup(void)
{
	char path[PATH_MAX];
	if (getpid() != parent_pid)
		return;
	if (outsider > 0) {
		kill(outsider, SIGKILL);
		waitpid(outsider, NULL, 0);
	}
	if (mounted)
		umount(mount_dir);
	rmdir(mount_dir);
	make_path(path, directory, "first");
	rmdir(path);
	make_path(path, directory, "second");
	rmdir(path);
	rmdir(directory);
}

static void run_delegate(const char *directory, const char *procs,
			 const char *subtree, pid_t outsider)
{
	char first[PATH_MAX], second[PATH_MAX], first_procs[PATH_MAX];
	char second_procs[PATH_MAX];
	int fd;

	CHECK(setegid(DELEGATE_ID));
	CHECK(seteuid(DELEGATE_ID));
	expect_access(procs, DELEGATE_ID, DELEGATE_ID, 0640);
	fd = CHECK(open(subtree, O_WRONLY | O_CLOEXEC));
	CHECK(close(fd));
	make_path(first, directory, "first");
	make_path(second, directory, "second");
	CHECK(mkdir(first, 0700));
	CHECK(mkdir(second, 0700));
	make_path(first_procs, first, "cgroup.procs");
	make_path(second_procs, second, "cgroup.procs");
	fd = CHECK(open(first_procs, O_WRONLY | O_CLOEXEC));
	CHECK_WITH(move_to(fd, outsider), _ret == -1 && errno == EACCES);
	/* Regaining root after open cannot expand this file's authority. */
	CHECK(seteuid(0));
	CHECK_WITH(move_to(fd, outsider), _ret == -1 && errno == EACCES);
	CHECK(seteuid(DELEGATE_ID));
	CHECK(move_to(fd, 0));
	CHECK(close(fd));
	fd = CHECK(open(second_procs, O_WRONLY | O_CLOEXEC));
	CHECK(move_to(fd, 0));
	CHECK(close(fd));
	fd = CHECK(open(procs, O_WRONLY | O_CLOEXEC));
	CHECK(move_to(fd, 0));
	CHECK(close(fd));
	CHECK(rmdir(first));
	CHECK(rmdir(second));
	_exit(0);
}

FN_TEST(cgroup_delegation)
{
	char procs[PATH_MAX], subtree[PATH_MAX], mirror[PATH_MAX];
	char mirror_procs[PATH_MAX];
	pid_t delegate;
	int fd, status;

	parent_pid = getpid();
	CHECK(atexit(cleanup));
	CHECK_WITH(mkdtemp(directory), _ret != NULL);
	CHECK_WITH(mkdtemp(mount_dir), _ret != NULL);
	make_path(procs, directory, "cgroup.procs");
	make_path(subtree, directory, "cgroup.subtree_control");
	CHECK(chown(directory, DELEGATE_ID, DELEGATE_ID));
	CHECK(chown(procs, DELEGATE_ID, DELEGATE_ID));
	CHECK(chown(subtree, DELEGATE_ID, DELEGATE_ID));
	CHECK(chmod(procs, 0640));
	CHECK(mount("cgroup2", mount_dir, "cgroup2", 0, NULL));
	mounted = 1;
	make_path(mirror, mount_dir, strrchr(directory, '/') + 1);
	make_path(mirror_procs, mirror, "cgroup.procs");
	expect_access(mirror, DELEGATE_ID, DELEGATE_ID, 0700);
	expect_access(mirror_procs, DELEGATE_ID, DELEGATE_ID, 0640);

	outsider = CHECK(fork());
	if (outsider == 0) {
		pause();
		_exit(1);
	}
	delegate = CHECK(fork());
	if (delegate == 0) {
		fd = CHECK(open(procs, O_WRONLY | O_CLOEXEC));
		CHECK(move_to(fd, 0));
		CHECK(close(fd));
		run_delegate(directory, procs, subtree, outsider);
	}
	CHECK(waitpid(delegate, &status, 0));
	CHECK_WITH(status, WIFEXITED(_ret) && WEXITSTATUS(_ret) == 0);
	CHECK(kill(outsider, SIGKILL));
	CHECK(waitpid(outsider, &status, 0));
	outsider = 0;
	CHECK(umount(mount_dir));
	mounted = 0;
	CHECK(rmdir(mount_dir));
	CHECK(rmdir(directory));
	TEST_RES(status, WIFSIGNALED(_ret) && WTERMSIG(_ret) == SIGKILL);
}

END_TEST()
