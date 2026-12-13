// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/capability.h>
#include <linux/sched.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static void wait_success(pid_t pid)
{
	int status;
	assert(waitpid(pid, &status, 0) == pid);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

/* The opener supplies the credentials, but the target follows time_for_children. */
static void time_open(void)
{
	static const char path[] = "/proc/self/timens_offsets";
	static const char text[] = "monotonic 12 0\n";
	struct __user_cap_header_struct hdr = {
		.version = _LINUX_CAPABILITY_VERSION_3
	};
	struct __user_cap_data_struct caps[2];

	assert(syscall(SYS_capget, &hdr, caps) == 0);
	int before = open(path, O_WRONLY);
	assert(before >= 0);
	assert(unshare(CLONE_NEWTIME) == 0);
	int elevated = open(path, O_WRONLY);
	assert(elevated >= 0);
	unsigned int bit = 1U << CAP_SYS_TIME;
	assert(caps[0].effective & bit);
	caps[0].effective &= ~bit;
	assert(syscall(SYS_capset, &hdr, caps) == 0);
	int limited = open(path, O_WRONLY);
	assert(limited >= 0);
	ssize_t first = write(before, text, sizeof(text) - 1);
	ssize_t second = write(elevated, text, sizeof(text) - 1);
	caps[0].effective |= bit;
	assert(syscall(SYS_capset, &hdr, caps) == 0);
	errno = 0;
	ssize_t third = write(limited, text, sizeof(text) - 1);
	int err = errno;
	printf("TIMENS_CREDENTIALS before=%zd elevated=%zd limited=%zd errno=%d\n",
	       first, second, third, err);
	assert(first == sizeof(text) - 1 && second == sizeof(text) - 1);
	assert(third == -1 && err == EPERM);
	assert(close(before) == 0 && close(elevated) == 0 &&
	       close(limited) == 0);
}

/* An empty page is reported as resident unless the caller may inspect it.
 * Modes 0 and 1 test the initial user namespace without and with CAP_FOWNER.
 * Modes 2 and 3 test a child namespace before and after mapping the owner.
 */
static void check_residency(void *addr, int mode)
{
	unsigned char vec = 0xff;
	if (mode == 0 || mode == 1) {
		struct __user_cap_header_struct hdr = {
			.version = _LINUX_CAPABILITY_VERSION_3
		};
		struct __user_cap_data_struct caps[2] = { 0 };
		if (mode)
			caps[0].permitted = caps[0].effective = 1U
								<< CAP_FOWNER;
		assert(syscall(SYS_capset, &hdr, caps) == 0);
	}
	assert(mincore(addr, 4096, &vec) == 0);
	printf("MINCORE_OWNER mode=%d bit=%d\n", mode, vec & 1);
	assert((vec & 1) == (mode == 0 || mode == 2));
}

static void check_owner(void *addr, int mode)
{
	int ready[2], go[2];
	assert(pipe(ready) == 0 && pipe(go) == 0);
	pid_t pid = fork();
	assert(pid >= 0);
	if (pid == 0) {
		char c;
		close(ready[0]);
		close(go[1]);
		if (mode >= 2)
			assert(unshare(CLONE_NEWUSER) == 0);
		assert(write(ready[1], "x", 1) == 1);
		assert(read(go[0], &c, 1) == 1);
		check_residency(addr, mode);
		_exit(0);
	}
	close(ready[1]);
	close(go[0]);
	char c;
	assert(read(ready[0], &c, 1) == 1);
	if (mode == 3) {
		char path[80];
		snprintf(path, sizeof(path), "/proc/%d/uid_map", pid);
		int fd = open(path, O_WRONLY);
		assert(fd >= 0);
		const char map[] = "0 12345 1\n";
		assert(write(fd, map, sizeof(map) - 1) == sizeof(map) - 1);
		assert(close(fd) == 0);
	}
	assert(write(go[1], "x", 1) == 1);
	close(go[1]);
	close(ready[0]);
	wait_success(pid);
}

int main(void)
{
	setbuf(stdout, NULL);
	alarm(15);
	char name[] = "/tmp/residency-XXXXXX";
	int fd = mkstemp(name);
	assert(fd >= 0 && unlink(name) == 0);
	assert(ftruncate(fd, 4096) == 0);
	assert(fchown(fd, 12345, 12345) == 0);
	assert(fchmod(fd, 0444) == 0);
	void *addr = mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, fd, 0);
	assert(addr != MAP_FAILED && close(fd) == 0);
	for (int i = 0; i < 4; i++)
		check_owner(addr, i);
	assert(munmap(addr, 4096) == 0);
	time_open();
	puts("NS_ACCESS_PASS");
	return 0;
}
