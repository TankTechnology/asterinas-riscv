// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <grp.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static char sandbox[PATH_MAX];
static volatile sig_atomic_t delivered;
static void handler(int sig)
{
	(void)sig;
	delivered++;
}
static void info_handler(int sig, siginfo_t *info, void *ctx)
{
	(void)sig;
	(void)info;
	(void)ctx;
	delivered++;
}
static void same_inode(const char *a, const char *b)
{
	struct stat x, y;
	assert(stat(a, &x) == 0 && stat(b, &y) == 0);
	assert(x.st_ino == y.st_ino && x.st_dev == y.st_dev);
}
static void link_equals(const char *path, const char *expected)
{
	char buf[PATH_MAX];
	ssize_t n = readlink(path, buf, sizeof(buf) - 1);
	assert(n >= 0);
	buf[n] = 0;
	assert(!strcmp(buf, expected));
}
static void cwd_root(void)
{
	assert(chdir(sandbox) == 0);
	link_equals("/proc/self/cwd", sandbox);
	same_inode(".", "/proc/self/cwd");
	assert(chdir("/proc/self/cwd") == 0);
	assert(chroot("/proc/self/root") == 0);
	same_inode("/", "/proc/self/root");
	char p[PATH_MAX];
	snprintf(p, sizeof(p), "/proc/self/task/%d/cwd", getpid());
	same_inode(".", p);
	int fd = open("/proc/self/cwd", O_DIRECTORY | O_RDONLY);
	assert(fd >= 0);
	assert(chdir("/") == 0 && fchdir(fd) == 0);
	close(fd);
	same_inode(".", "/proc/self/cwd");
}
static void cwd_rename(void)
{
	assert(chdir(sandbox) == 0 && mkdir("before", 0700) == 0);
	assert(chdir("before") == 0);
	char old[PATH_MAX + 32], next[PATH_MAX + 32];
	snprintf(old, sizeof(old), "%s/before", sandbox);
	snprintf(next, sizeof(next), "%s/after", sandbox);
	assert(rename(old, next) == 0);
	link_equals("/proc/self/cwd", next);
	same_inode(".", "/proc/self/cwd");
	assert(chdir(sandbox) == 0 && rmdir("after") == 0);
}
static void denied_readlink(const char *path)
{
	char buf[PATH_MAX];
	errno = 0;
	assert(readlink(path, buf, sizeof(buf)) == -1 && errno == EACCES);
}
static void alien_links(void)
{
	pid_t parent = getpid(), child = fork();
	assert(child >= 0);
	if (!child) {
		assert(setgroups(0, NULL) == 0);
		assert(setgid(1001) == 0);
		assert(setuid(1001) == 0);
		char path[80];
		snprintf(path, sizeof(path), "/proc/%d/cwd", parent);
		denied_readlink(path);
		snprintf(path, sizeof(path), "/proc/%d/root", parent);
		denied_readlink(path);
		snprintf(path, sizeof(path), "/proc/%d/smaps", parent);
		errno = 0;
		assert(open(path, O_RDONLY) == -1 && errno == EACCES);
		same_inode("/", "/proc/self/root");
		_exit(0);
	}
	int status;
	assert(waitpid(child, &status, 0) == child && status == 0);
}
static void proc_exit(void)
{
	int pipefd[2];
	assert(pipe(pipefd) == 0);
	pid_t pid = fork();
	assert(pid >= 0);
	if (!pid) {
		close(pipefd[1]);
		char c;
		assert(read(pipefd[0], &c, 1) == 1);
		_exit(0);
	}
	close(pipefd[0]);
	char path[80];
	snprintf(path, sizeof(path), "/proc/%d", pid);
	int dir = open(path, O_RDONLY | O_DIRECTORY);
	assert(dir >= 0);
	assert(write(pipefd[1], "x", 1) == 1);
	close(pipefd[1]);
	siginfo_t info;
	assert(waitid(P_PID, pid, &info, WEXITED | WNOWAIT) == 0);
	const char *names[] = { "cwd", "root" };
	char buffer[PATH_MAX];
	for (unsigned i = 0; i < 2; i++) {
		errno = 0;
		assert(readlinkat(dir, names[i], buffer, sizeof(buffer)) == -1);
		assert(errno == ENOENT || errno == ESRCH);
	}
	int status;
	assert(waitpid(pid, &status, 0) == pid && status == 0);
	errno = 0;
	assert(readlinkat(dir, "cwd", buffer, sizeof(buffer)) == -1);
	assert(errno == ENOENT || errno == ESRCH);
	close(dir);
}
static void fd_links(void)
{
	char path[PATH_MAX + 32], proc[80];
	snprintf(path, sizeof(path), "%s/fd-file", sandbox);
	int fd = open(path, O_CREAT | O_RDWR | O_EXCL, 0600);
	assert(fd >= 0);
	snprintf(proc, sizeof(proc), "/proc/self/fd/%d", fd);
	same_inode(path, proc);
	assert(write(fd, "data", 4) == 4);
	assert(unlink(path) == 0);
	int other = open(proc, O_RDONLY);
	assert(other >= 0);
	char b[4];
	assert(read(other, b, sizeof(b)) == 4 && !memcmp(b, "data", 4));
	close(other);
	close(fd);
	errno = 0;
	assert(readlink(proc, b, sizeof(b)) == -1 && errno == ENOENT);
}
static void directory_dac(void)
{
	assert(chdir(sandbox) == 0 && mkdir("no-search", 0000) == 0);
	int fd = open("no-search", O_RDONLY | O_DIRECTORY);
	assert(fd >= 0);
	assert(chdir("no-search") == 0 && fchdir(fd) == 0 &&
	       chdir(sandbox) == 0);
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		assert(setgroups(0, NULL) == 0 && setgid(1001) == 0 &&
		       setuid(1001) == 0);
		errno = 0;
		assert(fchdir(fd) == -1 && errno == EACCES);
		_exit(0);
	}
	int status;
	assert(waitpid(child, &status, 0) == child && status == 0);
	close(fd);
	assert(chmod("no-search", 0700) == 0 && rmdir("no-search") == 0);
}
static void action_metadata(void)
{
	struct sigaction action = { 0 }, old;
	action.sa_handler = SIG_IGN;
	action.sa_flags = SA_RESTART | SA_SIGINFO;
	sigemptyset(&action.sa_mask);
	sigaddset(&action.sa_mask, SIGUSR2);
	assert(sigaction(SIGUSR1, &action, NULL) == 0 &&
	       sigaction(SIGUSR1, NULL, &old) == 0);
	assert(old.sa_handler == SIG_IGN &&
	       (old.sa_flags & action.sa_flags) == action.sa_flags);
	assert(sigismember(&old.sa_mask, SIGUSR2) == 1);
	action.sa_handler = SIG_DFL;
	assert(sigaction(SIGUSR1, &action, NULL) == 0 &&
	       sigaction(SIGUSR1, NULL, &old) == 0);
	assert(old.sa_handler == SIG_DFL &&
	       (old.sa_flags & action.sa_flags) == action.sa_flags);
	assert(sigismember(&old.sa_mask, SIGUSR2) == 1);
}
static void action_reset(void)
{
	struct sigaction action = { 0 }, old;
	delivered = 0;
	action.sa_sigaction = info_handler;
	action.sa_flags = SA_RESETHAND | SA_SIGINFO | SA_RESTART;
	sigemptyset(&action.sa_mask);
	sigaddset(&action.sa_mask, SIGUSR2);
	assert(sigaction(SIGUSR1, &action, NULL) == 0 && raise(SIGUSR1) == 0 &&
	       delivered == 1);
	assert(sigaction(SIGUSR1, NULL, &old) == 0 &&
	       old.sa_handler == SIG_DFL);
	assert((old.sa_flags & action.sa_flags) == action.sa_flags);
	assert(sigismember(&old.sa_mask, SIGUSR2) == 1);
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		raise(SIGUSR1);
		_exit(99);
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFSIGNALED(status) && WTERMSIG(status) == SIGUSR1);
}
static void signal_mask(void)
{
	struct sigaction action = { 0 };
	action.sa_handler = handler;
	sigemptyset(&action.sa_mask);
	sigset_t mask, old, pending;
	sigemptyset(&mask);
	sigaddset(&mask, SIGUSR1);
	delivered = 0;
	assert(sigaction(SIGUSR1, &action, NULL) == 0 &&
	       sigprocmask(SIG_BLOCK, &mask, &old) == 0);
	assert(raise(SIGUSR1) == 0 && delivered == 0 &&
	       sigpending(&pending) == 0);
	assert(sigismember(&pending, SIGUSR1) == 1);
	assert(sigprocmask(SIG_SETMASK, &old, NULL) == 0 && delivered == 1);
}
static void mapping_info(void *base, unsigned long *rss, unsigned long *locked,
			 char *flags)
{
	FILE *f = fopen("/proc/self/smaps", "re");
	assert(f);
	char line[PATH_MAX + 100];
	unsigned long start, end, val;
	int found = 0, have_rss = 0, have_lock = 0;
	while (fgets(line, sizeof(line), f)) {
		if (sscanf(line, "%lx-%lx", &start, &end) == 2) {
			if (found)
				break;
			found = start <= (unsigned long)base &&
				(unsigned long)base < end;
		} else if (found) {
			if (sscanf(line, "Rss: %lu kB", &val) == 1) {
				*rss = val;
				have_rss = 1;
			}
			if (sscanf(line, "Locked: %lu kB", &val) == 1) {
				*locked = val;
				have_lock = 1;
			}
			if (!strncmp(line, "VmFlags:", 8))
				strcpy(flags, line + 8);
		}
	}
	fclose(f);
	assert(found && have_rss && have_lock);
}
static void smaps_residency(void)
{
	const size_t size = 1024 * 1024, page = sysconf(_SC_PAGESIZE);
	/* Guard pages prevent merging with a resident adjacent VMA. */
	char *reservation = mmap(NULL, size + 2 * page, PROT_NONE,
				 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	assert(reservation != MAP_FAILED);
	char *p = reservation + page;
	assert(mprotect(p, size, PROT_READ | PROT_WRITE) == 0);
	unsigned long rss, locked;
	char flags[128] = { 0 };
	mapping_info(p, &rss, &locked, flags);
	assert(rss == 0 && locked == 0);
	*p = 42;
	mapping_info(p, &rss, &locked, flags);
	assert(rss == page / 1024 && locked == 0);
	assert(strstr(flags, " rd") && strstr(flags, " wr"));
	assert(munmap(reservation, size + 2 * page) == 0);
}
static void smaps_locked(void)
{
	const size_t size = 1024 * 1024;
	struct rlimit limit = { 4 * 1024 * 1024, 4 * 1024 * 1024 };
	assert(setrlimit(RLIMIT_MEMLOCK, &limit) == 0);
	char *p = mmap(NULL, size, PROT_READ | PROT_WRITE,
		       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	assert(p != MAP_FAILED);
	unsigned long rss, locked;
	char flags[128] = { 0 };
	assert(mlock(p, size) == 0);
	mapping_info(p, &rss, &locked, flags);
	assert(rss == size / 1024 && locked == size / 1024 &&
	       strstr(flags, " lo"));
	assert(munlock(p, size) == 0);
	mapping_info(p, &rss, &locked, flags);
	assert(locked == 0 && !strstr(flags, " lo"));
	assert(munmap(p, size) == 0);
}
static void smaps_onfault(void)
{
	const size_t size = 1024 * 1024, page = sysconf(_SC_PAGESIZE);
	char *p = mmap(NULL, size, PROT_READ | PROT_WRITE,
		       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	assert(p != MAP_FAILED);
	unsigned long rss, locked;
	char flags[128] = { 0 };
	assert(mlock2(p, size, MLOCK_ONFAULT) == 0);
	mapping_info(p, &rss, &locked, flags);
	assert(rss == 0 && locked == 0 && strstr(flags, " lo") &&
	       strstr(flags, " lf"));
	*p = 7;
	mapping_info(p, &rss, &locked, flags);
	assert(rss == page / 1024 && locked == page / 1024);
	assert(munlock(p, size) == 0 && munmap(p, size) == 0);
}
static void smaps_reads(void)
{
	int fd = open("/proc/self/smaps", O_RDONLY);
	assert(fd >= 0);
	char buf[7];
	size_t total = 0;
	ssize_t n;
	while ((n = read(fd, buf, sizeof(buf))) > 0) {
		total += n;
		assert(total < 8 * 1024 * 1024);
	}
	assert(n == 0 && total > 100 && lseek(fd, 0, SEEK_SET) == 0);
	assert(read(fd, buf, sizeof(buf)) == sizeof(buf));
	errno = 0;
	assert(syscall(SYS_pread64, fd, NULL, 7, 0) == -1 && errno == EFAULT);
	close(fd);
}
static void check_exec_signals(void)
{
	const int numbers[] = { SIGUSR1, SIGUSR2, SIGTERM };
	for (unsigned i = 0; i < 3; i++) {
		struct sigaction action;
		assert(sigaction(numbers[i], NULL, &action) == 0);
		assert(action.sa_handler == (i == 0 ? SIG_IGN : SIG_DFL));
		assert((action.sa_flags &
			(SA_SIGINFO | SA_RESTART | SA_RESETHAND)) == 0);
		assert(sigismember(&action.sa_mask, SIGWINCH) == 0);
	}
}
static void action_exec(void)
{
	struct sigaction action = { 0 };
	sigemptyset(&action.sa_mask);
	sigaddset(&action.sa_mask, SIGWINCH);
	action.sa_flags = SA_RESTART | SA_SIGINFO;
	action.sa_handler = SIG_IGN;
	assert(sigaction(SIGUSR1, &action, NULL) == 0);
	action.sa_handler = SIG_DFL;
	assert(sigaction(SIGUSR2, &action, NULL) == 0);
	action.sa_handler = handler;
	assert(sigaction(SIGTERM, &action, NULL) == 0);
	execl("/proc/self/exe", "proc-basic", "--exec-signal-check",
	      (char *)NULL);
	assert(0 && "exec signal check failed");
}
int main(int argc, char **argv)
{
	if (argc == 2 && !strcmp(argv[1], "--exec-signal-check")) {
		check_exec_signals();
		return 0;
	}
	struct {
		const char *name;
		void (*fn)(void);
	} cases[] = {
		{ "cwd_root", cwd_root },
		{ "cwd_rename", cwd_rename },
		{ "alien_links", alien_links },
		{ "fd_links", fd_links },
		{ "proc_exit", proc_exit },
		{ "directory_dac", directory_dac },
		{ "action_metadata", action_metadata },
		{ "action_reset", action_reset },
		{ "signal_mask", signal_mask },
		{ "action_exec", action_exec },
		{ "smaps_residency", smaps_residency },
		{ "smaps_locked", smaps_locked },
		{ "smaps_onfault", smaps_onfault },
		{ "smaps_reads", smaps_reads },
	};
	assert(geteuid() == 0);
	setbuf(stdout, NULL);
	strcpy(sandbox, "/tmp/proc-basic-XXXXXX");
	assert(mkdtemp(sandbox));
	assert(chmod(sandbox, 0755) == 0);
	unsigned pass = 0;
	for (unsigned i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
		pid_t pid = fork();
		assert(pid >= 0);
		if (!pid) {
			alarm(20);
			cases[i].fn();
			_exit(0);
		}
		int status;
		assert(waitpid(pid, &status, 0) == pid);
		for (unsigned j = 0; j < 4; j++) {
			const char *names[] = { "before", "after", "no-search",
						"fd-file" };
			char path[PATH_MAX + 32];
			snprintf(path, sizeof(path), "%s/%s", sandbox,
				 names[j]);
			chmod(path, 0700);
			if (j == 3)
				unlink(path);
			else
				rmdir(path);
		}
		int ok = status == 0;
		pass += ok;
		printf("PROC_BASIC_CASE index=%u name=%s status=%d passed=%d\n",
		       i, cases[i].name, status, ok);
	}
	assert(rmdir(sandbox) == 0);
	printf("PROC_BASIC_%s cases=%u/14\n", pass == 14 ? "PASS" : "FAIL",
	       pass);
	return pass == 14 ? 0 : 1;
}
