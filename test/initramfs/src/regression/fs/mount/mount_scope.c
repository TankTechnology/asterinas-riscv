// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <linux/capability.h>
#include <sched.h>
#include <stdio.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define SRC "/tmp/scope_source"
#define DST "/tmp/scope_target"
#define CHILD SRC "/child"

static void touch(const char *path, mode_t mode)
{
	int fd = open(path, O_WRONLY | O_CREAT | O_EXCL, mode);
	assert(fd >= 0 && close(fd) == 0);
}

static void run(void (*test)(void))
{
	pid_t pid = fork();
	assert(pid >= 0);
	if (!pid) {
		test();
		_exit(0);
	}
	int status;
	assert(waitpid(pid, &status, 0) == pid);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
	assert(access(DST "/marker", F_OK) == -1 && errno == ENOENT);
	assert(access(DST "/child", F_OK) == -1 && errno == ENOENT);
	assert(access(CHILD "/upper", F_OK) == 0);
}

static void without_mount_namespace(void)
{
	assert(unshare(CLONE_NEWUSER) == 0);
	assert(mount(SRC "/leaf", DST, NULL, MS_BIND, NULL) == -1);
	assert(errno == EPERM);
}

static void nested(void)
{
	assert(unshare(CLONE_NEWUSER | CLONE_NEWNS) == 0);
	assert(mount(SRC "/leaf", DST, NULL, MS_BIND, NULL) == 0);
	assert(access(DST "/marker", F_OK) == 0);
	assert(umount(DST) == 0);
	assert(mount(CHILD, DST, NULL, MS_BIND, NULL) == 0);
	assert(access(DST "/upper", F_OK) == 0);
	assert(umount(DST) == 0);

	// A shallow bind would reveal the lower file hidden at CHILD.
	assert(mount(SRC, DST, NULL, MS_BIND, NULL) == -1 && errno == EINVAL);
	assert(access(DST "/child/lower", F_OK) == -1 && errno == ENOENT);
	assert(mount(SRC, DST, NULL, MS_BIND | MS_REC, NULL) == 0);
	assert(umount2(DST "/child", MNT_DETACH) == -1);
	assert(errno == EINVAL || errno == EPERM);
	assert(access(DST "/child/lower", F_OK) == -1 && errno == ENOENT);
	assert(access(DST "/child/upper", F_OK) == 0);
	assert(umount2(DST, MNT_DETACH) == 0);
	assert(umount2(CHILD, MNT_DETACH) == -1);
	assert(errno == EPERM || errno == EINVAL);

	struct __user_cap_header_struct hdr = {
		.version = _LINUX_CAPABILITY_VERSION_3,
	};
	struct __user_cap_data_struct caps[2] = { 0 };
	assert(syscall(SYS_capset, &hdr, caps) == 0);
	assert(mount(SRC "/leaf", DST, NULL, MS_BIND, NULL) == -1);
	assert(errno == EPERM);
}

static void unbindable(void)
{
	assert(unshare(CLONE_NEWUSER | CLONE_NEWNS) == 0);
	assert(mount(CHILD, DST, NULL, MS_BIND, NULL) == -1 && errno == EINVAL);
	assert(mount(SRC, DST, NULL, MS_BIND, NULL) == -1 && errno == EINVAL);
	assert(mount(SRC, DST, NULL, MS_BIND | MS_REC, NULL) == -1);
	assert(errno == EPERM);
	assert(access(DST "/child/lower", F_OK) == -1 && errno == ENOENT);
}

static void real_nonroot(void)
{
	gid_t group = 1010;
	assert(setgroups(1, &group) == 0);
	assert(setresgid(1001, 0, 0) == 0 && setresuid(1001, 0, 0) == 0);
	assert(access(SRC "/group", R_OK) == 0);
	assert(access(SRC "/owner", R_OK) == -1 && errno == EACCES);
	assert(access(SRC "/locked/missing", F_OK) == -1 && errno == EACCES);
	assert(faccessat(AT_FDCWD, SRC "/owner", R_OK, AT_EACCESS) == 0);
	int fd = open(SRC "/owner", O_RDONLY);
	assert(fd >= 0 && close(fd) == 0);
}

static void real_root(void)
{
	assert(setresuid(0, 1001, 0) == 0);
	assert(access(SRC "/owner", R_OK) == 0);
	assert(faccessat(AT_FDCWD, SRC "/owner", R_OK, AT_EACCESS) == -1);
	assert(errno == EACCES);
}

static void readonly(void)
{
	assert(mount(SRC, DST, NULL, MS_BIND, NULL) == 0);
	assert(mount(NULL, DST, NULL, MS_BIND | MS_REMOUNT | MS_RDONLY, NULL) == 0);
	int fd = open(DST "/owner", O_PATH);
	assert(fd >= 0);
	assert(syscall(SYS_faccessat2, fd, "", W_OK, AT_EMPTY_PATH) == -1);
	assert(errno == EROFS && close(fd) == 0);
	assert(access(DST, W_OK) == -1 && errno == EROFS);
	assert(access(SRC, W_OK) == 0);
	assert(umount(DST) == 0);

	assert(mount(NULL, SRC, NULL, MS_REMOUNT | MS_RDONLY, NULL) == 0);
	assert(access(SRC "/owner", W_OK) == -1 && errno == EROFS);
	assert(access(SRC "/owner", R_OK) == 0);
	assert(access(SRC "/fifo", W_OK) == 0);
	assert(mount(NULL, SRC, NULL, MS_REMOUNT, NULL) == 0);
	assert(access(SRC "/owner", W_OK) == 0);
}

int main(void)
{
	assert(unshare(CLONE_NEWNS) == 0);
	assert(mount(NULL, "/", NULL, MS_PRIVATE | MS_REC, NULL) == 0);
	assert(mkdir(SRC, 0755) == 0 && mkdir(DST, 0755) == 0);
	assert(mount("tmpfs", SRC, "tmpfs", 0, NULL) == 0);
	assert(mkdir(SRC "/leaf", 0755) == 0 && mkdir(CHILD, 0755) == 0);
	touch(SRC "/leaf/marker", 0644);
	touch(CHILD "/lower", 0644);
	assert(mount("tmpfs", CHILD, "tmpfs", 0, NULL) == 0);
	touch(CHILD "/upper", 0644);
	touch(SRC "/owner", 0600);
	touch(SRC "/group", 0040);
	assert(chown(SRC "/group", 0, 1010) == 0);
	assert(mkdir(SRC "/locked", 0700) == 0 && mkfifo(SRC "/fifo", 0666) == 0);
	run(real_nonroot);
	run(real_root);
	puts("ACCESS_IDENTITIES_PASS");
	readonly();
	puts("READONLY_ACCESS_PASS");
	run(without_mount_namespace);
	run(nested);
	puts("NESTED_PRIVATE_BIND_PASS");
	assert(mount(NULL, CHILD, NULL, MS_UNBINDABLE, NULL) == 0);
	run(unbindable);
	puts("NESTED_COVERED_BIND_PASS");
	assert(umount(CHILD) == 0 && umount(SRC) == 0);
	assert(rmdir(SRC) == 0 && rmdir(DST) == 0);
	return 0;
}
