// SPDX-License-Identifier: MPL-2.0
// Run only in a disposable guest. This test changes system-wide policy.
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#define HARD "/proc/sys/fs/protected_hardlinks"
#define SYM "/proc/sys/fs/protected_symlinks"

static char setting(const char *path)
{
	char value;
	int fd = open(path, O_RDONLY);
	assert(fd >= 0 && read(fd, &value, 1) == 1 && close(fd) == 0);
	assert(value == '0' || value == '1');
	return value;
}

static void change(const char *path, char value)
{
	int fd = open(path, O_WRONLY);
	assert(fd >= 0);
	if (value == '2')
		assert(write(fd, &value, 1) == -1 && errno == EINVAL);
	else
		assert(write(fd, &value, 1) == 1);
	assert(close(fd) == 0);
}

static void check(int enabled)
{
	change(SYM, '0' + enabled);
	change(HARD, '0' + enabled);
	change(SYM, '2');
	assert(setting(SYM) == '0' + enabled && setting(HARD) == '0' + enabled);
	pid_t child = fork();
	if (!child) {
		assert(setuid(1001) == 0);
		assert(open(SYM, O_WRONLY) < 0 && (errno == EACCES || errno == EPERM));
		int fd = open("symlink", O_RDONLY);
		if (enabled) {
			assert(fd == -1 && errno == EACCES);
			assert(link("target", "new") == -1 && errno == EPERM);
		} else {
			assert(fd >= 0 && close(fd) == 0);
			assert(link("target", "new") == 0);
		}
		char buf[16];
		assert(readlink("symlink", buf, sizeof(buf)) == 6);
		_exit(0);
	}
	int status;
	assert(child > 0 && waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

int main(void)
{
	char dir[] = "/tmp/link-policy-XXXXXX";
	char hard = setting(HARD), sym = setting(SYM);
	assert(mkdtemp(dir) && chmod(dir, 01777) == 0 && chdir(dir) == 0);
	int fd = open("target", O_CREAT | O_EXCL | O_RDONLY, 0644);
	assert(fd >= 0 && close(fd) == 0);
	assert(symlink("target", "symlink") == 0);
	assert(lchown("symlink", 1002, 1002) == 0);
	check(1);
	check(0);
	assert(unlink("new") == 0);
	change(SYM, sym);
	change(HARD, hard);
	assert(unlink("symlink") == 0 && unlink("target") == 0);
	assert(chdir("/") == 0 && rmdir(dir) == 0);
	puts("LINK_POLICY_OK");
}
