// SPDX-License-Identifier: MPL-2.0

#include <errno.h>
#include <linux/capability.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/fsuid.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int verify_chown(int fd, int keep_chown)
{
	struct __user_cap_header_struct header = {
		.version = _LINUX_CAPABILITY_VERSION_3,
	};
	struct __user_cap_data_struct caps[2];
	const unsigned chown = 1U << CAP_CHOWN;
	if (syscall(SYS_capget, &header, caps) || !(caps[0].permitted & chown))
		return 1;
	if (!keep_chown) {
		caps[0].effective &= ~chown;
		caps[0].permitted &= ~chown;
		if (syscall(SYS_capset, &header, caps))
			return 1;
	}
	if (setfsuid(1000) != 0 || syscall(SYS_capget, &header, caps) ||
	    (caps[0].effective & chown) || setfsuid(0) != 1000 ||
	    syscall(SYS_capget, &header, caps))
		return 1;
	int effective = !!(caps[0].effective & chown);
	int ret = fchown(fd, 1000, (gid_t)-1);
	int error = ret < 0 ? errno : 0;
	printf("FSUID_CHOWN permitted=%d effective=%d ret=%d errno=%d\n",
	       keep_chown, effective, ret, error);
	fflush(stdout);
	return !(effective == keep_chown &&
		 (keep_chown ? ret == 0 : (ret < 0 && error == EPERM)));
}

int main(void)
{
	if (geteuid() != 0) {
		puts("FSUID_CHOWN requires root");
		return 1;
	}
	char target[] = "/tmp/fsuid-chown.XXXXXX";
	int fd = mkstemp(target);
	if (fd < 0 || unlink(target))
		return 1;
	pid_t child = fork();
	if (child == 0)
		_exit(verify_chown(fd, 0));
	int status;
	if (child < 0 || waitpid(child, &status, 0) != child ||
	    !WIFEXITED(status) || WEXITSTATUS(status) != 0)
		return 1;
	int result = verify_chown(fd, 1);
	close(fd);
	return result;
}
