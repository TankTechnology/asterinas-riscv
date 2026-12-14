// SPDX-License-Identifier: MPL-2.0
// Destructive to global limits. Run only as root in an isolated RAM guest.
#define _GNU_SOURCE
#include <assert.h>
#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#define MAX "/proc/sys/fs/file-max"
#define NR "/proc/sys/fs/file-nr"
#define PATTERN "/proc/sys/kernel/core_pattern"
static int stats_fd;
static unsigned long ceiling;

static unsigned long count(void)
{
	char text[128];
	unsigned long n, unused;
	ssize_t r = pread(stats_fd, text, sizeof(text) - 1, 0);
	assert(r > 0);
	text[r] = 0;
	assert(sscanf(text, "%lu %lu %lu", &n, &unused, &ceiling) == 3);
	assert(!unused);
	return n;
}

static void set(int fd, unsigned long n)
{
	char buf[32];
	int len = snprintf(buf, sizeof(buf), "%lu\n", n);
	assert(pwrite(fd, buf, len, 0) == len);
}

static void accounting(void)
{
	int ctl = open(MAX, O_RDWR);
	stats_fd = open(NR, O_RDONLY);
	assert(stats_fd >= 0 && ctl >= 0);
	unsigned long base = count(), original = ceiling;
	int fd = open("/dev/null", O_RDONLY);
	assert(fd >= 0 && count() == base + 1);
	set(ctl, base + 1);
	assert(count() == base + 1 && ceiling == base + 1);
	assert(open("/dev/null", O_RDONLY) < 0 && errno == ENFILE);
	int copy = dup(fd);
	assert(copy >= 0 && count() == base + 1);
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		assert(count() == base + 1);
		assert(!setgid(65534) && !setuid(65534));
		assert(pwrite(ctl, "90", 2, 0) < 0 && errno == EPERM);
		_exit(0);
	}
	int status;
	assert(waitpid(child, &status, 0) == child && !status);
	assert(!close(fd) && count() == base + 1);
	assert(!close(copy) && count() == base);
	set(ctl, original);
	assert(count() == base && ceiling == original);
	child = fork();
	assert(child >= 0);
	if (!child) {
		struct rlimit limit = { 2, 2 };
		assert(!setrlimit(RLIMIT_NOFILE, &limit));
		assert(open("/dev/null", O_RDONLY) < 0 && errno == EMFILE);
		_exit(0);
	}
	assert(waitpid(child, &status, 0) == child && !status);
	pid_t kids[4];
	for (int i = 0; i < 4; i++) {
		kids[i] = fork();
		assert(kids[i] >= 0);
		if (!kids[i]) {
			for (int j = 0; j < 16; j++) {
				int f = open("/dev/null", O_RDONLY);
				assert(f >= 0 && !close(f));
			}
			_exit(0);
		}
	}
	for (int i = 0; i < 4; i++)
		assert(waitpid(kids[i], &status, 0) == kids[i] && !status);
	assert(count() == base);
	assert(!close(stats_fd) && !close(ctl));
	puts("FILE_ACCOUNT_PASS fork dup reclaim parallel enfile emfile denied");
}

static void crash(int enabled, int limit, int expect)
{
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		struct rlimit r = { limit, limit };
		assert(!setrlimit(RLIMIT_CORE, &r));
		assert(!prctl(PR_SET_DUMPABLE, enabled, 0, 0, 0));
		assert(prctl(PR_GET_DUMPABLE, 0, 0, 0, 0) == enabled);
		abort();
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFSIGNALED(status) && WTERMSIG(status) == SIGABRT);
	assert(!!WCOREDUMP(status) == expect);
}

int main(void)
{
	// Do not lower a live system's global file limit by accident.
	char cmdline[4096];
	FILE *cmd = fopen("/proc/cmdline", "r");
	if (!cmd || !fgets(cmdline, sizeof(cmdline), cmd) ||
	    !strstr(cmdline, "megrez.ram_closeout=") || strstr(cmdline, "mmc_write")) {
		fputs("requires a disposable RAM closeout guest\n", stderr);
		return 77;
	}
	fclose(cmd);
	struct rlimit off = { 0, RLIM_INFINITY };
	assert(!setrlimit(RLIMIT_CORE, &off));
	accounting();
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		assert(!prctl(PR_SET_DUMPABLE, 1, 0, 0, 0));
		assert(!setgid(65534));
		assert(!prctl(PR_GET_DUMPABLE, 0, 0, 0, 0));
		assert(!prctl(PR_SET_DUMPABLE, 1, 0, 0, 0));
		assert(!setuid(65534));
		assert(!prctl(PR_GET_DUMPABLE, 0, 0, 0, 0));
		_exit(0);
	}
	int status;
	assert(waitpid(child, &status, 0) == child && !status);
	char tmp[] = "/tmp/core.XXXXXX", orig[128];
	assert(mkdtemp(tmp) && !chdir(tmp));
	int ctl = open(PATTERN, O_RDWR);
	assert(ctl >= 0);
	ssize_t n = read(ctl, orig, sizeof(orig));
	assert(n > 0);
	assert(pwrite(ctl, "dump", 4, 0) == 4);
	assert(pwrite(ctl, "../bad", 6, 0) < 0 && errno == EINVAL);
	crash(0, 4096, 0);
	crash(1, 16, 0);
	assert(access("dump", F_OK) < 0);
	crash(1, 4096, 1);
	int fd = open("dump", O_RDONLY);
	struct stat st;
	Elf64_Ehdr eh;
	Elf64_Phdr ph;
	assert(fd >= 0 && !fstat(fd, &st) && !(st.st_mode & 077));
	assert(read(fd, &eh, sizeof(eh)) == sizeof(eh));
	assert(!memcmp(eh.e_ident, ELFMAG, SELFMAG) && eh.e_type == ET_CORE);
	assert(eh.e_machine == EM_RISCV && eh.e_phnum == 1);
	assert(pread(fd, &ph, sizeof(ph), eh.e_phoff) == sizeof(ph));
	assert(ph.p_type == PT_NOTE && st.st_size >= 0);
	assert(ph.p_offset + ph.p_filesz == (Elf64_Xword)st.st_size);
	crash(1, 4096, 0);
	assert(!close(fd) && !unlink("dump"));
	assert(pwrite(ctl, orig, n, 0) == n && !close(ctl));
	assert(!chdir("/") && !rmdir(tmp));
	puts("CORE_ELF_PASS limits dumpable pattern exclusive rv64");
}
