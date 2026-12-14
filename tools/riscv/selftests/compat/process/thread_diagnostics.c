// SPDX-License-Identifier: MPL-2.0
// Run as root in a disposable guest with procfs mounted.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(x)                                                             \
	do {                                                                 \
		if (!(x)) {                                                  \
			dprintf(2,                                           \
				"thread_diagnostics line %d: %s errno=%d\n", \
				__LINE__, #x, errno);                        \
			_exit(1);                                            \
		}                                                            \
	} while (0)

static int view(pid_t pid, const char *name)
{
	char path[128];
	snprintf(path, sizeof(path), "/proc/%d/task/%d/%s", pid, pid, name);
	return open(path, O_RDONLY | O_CLOEXEC);
}

static void wait_ok(pid_t pid)
{
	int status;
	CHECK(waitpid(pid, &status, 0) == pid);
	CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static void block_reader(int ready, int gate)
{
	char b;
	CHECK(write(ready, "r", 1) == 1);
	CHECK(syscall(SYS_read, gate, &b, 1) == 1);
}

static void check_blocked(int fd, int channel, int gate, int linux_guest)
{
	for (int i = 0; i < 200; ++i) {
		char line[384], name[128];
		long nr;
		unsigned long a[6], sp, pc;
		ssize_t n = pread(fd, line, sizeof(line) - 1, 0);
		CHECK(n > 0);
		line[n] = 0;
		n = pread(channel, name, sizeof(name) - 1, 0);
		CHECK(n > 0);
		name[n] = 0;
		if (sscanf(line, "%ld %lx %lx %lx %lx %lx %lx %lx %lx", &nr,
			   &a[0], &a[1], &a[2], &a[3], &a[4], &a[5], &sp,
			   &pc) == 9 &&
		    nr == SYS_read && a[0] == gate && a[1] && a[2] == 1 && sp &&
		    pc && (linux_guest || !strcmp(name, "read"))) {
			return;
		}
		usleep(5000);
	}
	CHECK(0 && "read did not block");
}

static int check_history(pid_t child, int enabled)
{
	char buf[16384], copy[sizeof(buf)], field[96];
	int fd = view(child, "asterinas_syscall");
	CHECK(fd >= 0);
	ssize_t n = read(fd, buf, 17);
	CHECK(n == 17);
	ssize_t more = read(fd, buf + n, sizeof(buf) - n - 1);
	CHECK(more > 0);
	n += more;
	buf[n] = 0;
	CHECK(read(fd, copy, 1) == 0);
	CHECK(lseek(fd, 0, SEEK_SET) == 0);
	CHECK(read(fd, copy, sizeof(copy)) == n && !memcmp(buf, copy, n));
	snprintf(field, sizeof(field), "\"enabled\":%s,\"pid\":%d,\"tid\":%d,",
		 enabled ? "true" : "false", child, child);
	CHECK(strstr(buf, field));
	if (enabled) {
		char *pending = strstr(buf, "\"current\":{");
		CHECK(pending);
		snprintf(field, sizeof(field), "\"number\":%ld,",
			 (long)SYS_read);
		char *number = strstr(pending, field);
		char *complete = strstr(pending, "\"completed\":{");
		CHECK(number && complete && number < complete);
		CHECK(strstr(complete, "\"history\":[{"));
	} else {
		CHECK(strstr(
			buf,
			"\"current\":null,\"completed\":null,\"history\":[]"));
	}
	return fd;
}

int main(int argc, char **argv)
{
	if (argc == 4 && !strcmp(argv[1], "exec")) {
		block_reader(atoi(argv[2]), atoi(argv[3]));
		return 0;
	}
	int enabled = argc == 2 && !strcmp(argv[1], "enabled");
	int linux_guest = argc == 2 && !strcmp(argv[1], "linux");
	CHECK(argc == 1 || enabled || linux_guest);
	alarm(12);
	int ready[2], gate[2];
	CHECK(pipe(ready) == 0 && pipe(gate) == 0);
	pid_t child = fork();
	CHECK(child >= 0);
	if (!child) {
		char r[16], g[16];
		close(ready[0]);
		close(gate[1]);
		block_reader(ready[1], gate[0]);
		snprintf(r, sizeof(r), "%d", ready[1]);
		snprintf(g, sizeof(g), "%d", gate[0]);
		execl(argv[0], argv[0], "exec", r, g, NULL);
		_exit(2);
	}
	char b;
	close(ready[1]);
	close(gate[0]);
	CHECK(read(ready[0], &b, 1) == 1);
	const char *names[] = { "syscall", "wchan", "asterinas_syscall" };
	int fds[3] = { view(child, names[0]), view(child, names[1]), -1 };
	CHECK(fds[0] >= 0 && fds[1] >= 0);
	check_blocked(fds[0], fds[1], gate[0], linux_guest);
	if (!linux_guest) {
		fds[2] = check_history(child, enabled);
		pid_t reader = fork();
		CHECK(reader >= 0);
		if (!reader) {
			CHECK(setgid(65534) == 0 && setuid(65534) == 0);
			for (int i = 0; i < 3; ++i) {
				CHECK(pread(fds[i], &b, 1, 0) == -1 &&
				      errno == EACCES);
				CHECK(view(child, names[i]) == -1 &&
				      errno == EACCES);
			}
			_exit(0);
		}
		wait_ok(reader);
	}
	CHECK(write(gate[1], "g", 1) == 1);
	CHECK(read(ready[0], &b, 1) == 1);
	if (!linux_guest) {
		for (int i = 0; i < 3; ++i) {
			CHECK(pread(fds[i], &b, 1, 0) == 0);
			close(fds[i]);
		}
	}
	int after = view(child, "syscall");
	int wchan = view(child, "wchan");
	check_blocked(after, wchan, gate[0], linux_guest);
	int history = linux_guest ? -1 : check_history(child, enabled);
	CHECK(write(gate[1], "g", 1) == 1);
	wait_ok(child);
	if (!linux_guest) {
		CHECK(pread(after, &b, 1, 0) == 0);
		CHECK(pread(wchan, &b, 1, 0) == 0);
		CHECK(pread(history, &b, 1, 0) == 0);
		printf("THREAD_DIAG_PASS enabled=%d blocked=2 denied=6 exec_eof=3 exit_eof=3\n",
		       enabled);
	} else {
		puts("THREAD_DIAG_LINUX_PASS blocked=2");
	}
	return 0;
}
