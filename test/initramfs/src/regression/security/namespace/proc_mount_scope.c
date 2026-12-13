// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <linux/capability.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static char target[] = "/tmp/proc-mount-scope-XXXXXX";

static void expect_denied(void)
{
	assert(mount("proc", target, "proc", 0, NULL) == -1);
	assert(errno == EPERM);
}

static int probe(void *arg)
{
	const int flags = *(int *)arg;

	if (!(flags & CLONE_NEWPID) || !(flags & CLONE_NEWNS)) {
		expect_denied();
		return 0;
	}

	/* Never detach the inherited view, even after mounting a new one. */
	assert(mount("proc", target, "proc", 0, NULL) == 0);
	assert(umount("/proc") == -1 && (errno == EINVAL || errno == EPERM));
	assert(access("/proc/self/status", R_OK) == 0);
	assert(umount(target) == 0);

	struct __user_cap_header_struct header = {
		.version = _LINUX_CAPABILITY_VERSION_3,
	};
	struct __user_cap_data_struct caps[2] = { 0 };
	assert(syscall(SYS_capset, &header, caps) == 0);
	expect_denied();
	return 0;
}

int main(void)
{
	static _Alignas(16) char stack[1024 * 1024];
	int cases[] = { CLONE_NEWNS, CLONE_NEWPID, CLONE_NEWNS | CLONE_NEWPID };
	char path[128];
	char self[32] = { 0 };

	assert(mkdtemp(target));
	snprintf(path, sizeof(path), "%s/self", target);
	for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
		int status;
		pid_t child = clone(probe, stack + sizeof(stack),
				    CLONE_NEWUSER | cases[i] | SIGCHLD, &cases[i]);
		assert(child > 0);
		assert(waitpid(child, &status, 0) == child);
		assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
		assert(access(path, F_OK) == -1 && errno == ENOENT);
		assert(readlink("/proc/self", self, sizeof(self) - 1) > 0);
		assert(atoi(self) == getpid());
	}
	assert(rmdir(target) == 0);
	puts("PROC_MOUNT_SCOPE_PASS");
	return 0;
}
