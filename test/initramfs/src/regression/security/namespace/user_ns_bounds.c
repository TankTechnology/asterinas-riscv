// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static void write_map(const char *path, const char *text, int error)
{
	int fd = open(path, O_WRONLY);
	assert(fd >= 0);
	ssize_t ret = write(fd, text, strlen(text));
	if (error)
		assert(ret == -1 && errno == error);
	else
		assert(ret == (ssize_t)strlen(text));
	assert(close(fd) == 0);
}

static void exercise(const char *file)
{
	assert(setgroups(0, NULL) == 0);
	assert(setgid(1001) == 0 && setuid(1001) == 0);
	assert(open(file, O_RDONLY) == -1 && errno == EACCES);
	assert(unshare(CLONE_NEWUSER) == 0);
	assert(getuid() == 65534 && getgid() == 65534);
	write_map("/proc/self/uid_map", "0 0 1\n", EPERM);
	write_map("/proc/self/uid_map", "0 1001 1\n", 0);
	write_map("/proc/self/uid_map", "1 1001 1\n", EPERM);
	write_map("/proc/self/gid_map", "0 1001 1\n", EPERM);
	write_map("/proc/self/setgroups", "deny\n", 0);
	write_map("/proc/self/gid_map", "0 1001 1\n", 0);
	assert(getuid() == 0 && getgid() == 0);
	assert(setgroups(0, NULL) == -1 && errno == EPERM);
	assert(setuid(1001) == -1 && errno == EINVAL);
	struct stat st;
	assert(stat(file, &st) == 0);
	assert(st.st_uid == 65534 && st.st_gid == 65534);
	assert(open(file, O_RDONLY) == -1 && errno == EACCES);
	assert(chmod(file, 0644) == -1 && errno == EPERM);
#ifdef __asterinas__
	// A null timespec cannot change the clock, even on a permissions regression.
	assert(syscall(SYS_clock_settime, CLOCK_REALTIME, NULL) == -1 &&
	       errno == EPERM);
#endif
	assert(unshare(CLONE_NEWUSER) == 0);
	assert(getuid() == 65534);
	write_map("/proc/self/uid_map", "7 0 1\n", 0);
	write_map("/proc/self/gid_map", "8 0 1\n", 0);
	assert(getuid() == 7 && getgid() == 8);
	assert(setgroups(0, NULL) == -1 && errno == EPERM);
}

static void check_user_ns_chroot(void)
{
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		assert(setgroups(0, NULL) == 0);
		assert(setgid(1001) == 0 && setuid(1001) == 0);
		assert(chroot("/proc/self/fdinfo/") == -1 && errno == EPERM);
		assert(unshare(CLONE_NEWUSER) == 0);
		write_map("/proc/self/uid_map", "0 1001 1\n", 0);
		// The sandbox can narrow its own view, not its parent's.
		assert(chroot("/proc/self/fdinfo/") == 0);
		assert(chdir("/") == 0);
		assert(access("/proc/self", F_OK) == -1 && errno == ENOENT);
		assert(unshare(CLONE_NEWUSER) == -1 && errno == EPERM);
		_exit(0);
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
	assert(access("/proc/self/fdinfo/", F_OK) == 0);
	puts("USER_NS_CHROOT_PASS");
}

static void check_chroot(void)
{
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		assert(chroot("/tmp") == 0);
		assert(unshare(CLONE_NEWUSER) == -1 && errno == EPERM);
		_exit(0);
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static void check_exec(const char *file, int map_root)
{
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		assert(setgroups(0, NULL) == 0);
		assert(setgid(1001) == 0 && setuid(1001) == 0);
		assert(unshare(CLONE_NEWUSER) == 0);
		write_map("/proc/self/uid_map", map_root ? "0 1001 1\n" : "7 1001 1\n", 0);
		execl("/proc/self/exe", "user_ns_bounds", map_root ? "root" : "user", file, NULL);
		_exit(127);
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
	assert(access("/proc/self/fdinfo/", F_OK) == 0);
}

int main(int argc, char **argv)
{
	if (argc == 3) {
		int root = strcmp(argv[1], "root") == 0;
		assert(getuid() == (root ? 0U : 7U));
		assert(open(argv[2], O_RDONLY) == -1 && errno == EACCES);
		assert(chmod(argv[2], 0644) == -1 && errno == EPERM);
		if (root)
			assert(chroot("/proc/self/fdinfo/") == 0);
		else
			assert(chroot("/proc/self/fdinfo/") == -1 && errno == EPERM);
		return 0;
	}
	check_chroot();
	check_user_ns_chroot();
	char file[] = "/tmp/user-ns-XXXXXX";
	int fd = mkstemp(file);
	assert(fd >= 0 && close(fd) == 0);
	check_exec(file, 0);
	check_exec(file, 1);
	puts("USER_NS_EXEC_PASS");
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		exercise(file);
		_exit(0);
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	struct stat st;
	assert(stat(file, &st) == 0 && unlink(file) == 0);
	assert(st.st_uid == 0 && (st.st_mode & 0777) == 0600);
	assert(getuid() == 0 && getgid() == 0);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
	puts("USER_NS_BOUNDS_PASS");
}
