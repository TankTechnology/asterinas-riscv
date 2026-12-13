// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

#include "../../common/test.h"

#define ROOT "/sys/fs/cgroup"
#define PAGES 128

static char group[] = ROOT "/aster-memory.XXXXXX";
static pid_t owner, child;
static int added_memory;
static int to_child[2], from_child[2];
static long page_size;

static void write_value(const char *directory, const char *file, const char *text)
{
	char path[PATH_MAX];

	CHECK_WITH(snprintf(path, sizeof(path), "%s/%s", directory, file),
		   _ret > 0 && _ret < (int)sizeof(path));
	int fd = CHECK(open(path, O_WRONLY | O_CLOEXEC));
	CHECK_WITH(write(fd, text, strlen(text)), _ret == (ssize_t)strlen(text));
	CHECK(close(fd));
}

static unsigned long long read_value(const char *file, const char *field)
{
	char path[PATH_MAX], line[256], key[64] = { 0 };
	unsigned long long value = 0;

	CHECK_WITH(snprintf(path, sizeof(path), "%s/%s", group, file),
		   _ret > 0 && _ret < (int)sizeof(path));
	FILE *in = CHECK_WITH(fopen(path, "r"), _ret != NULL);
	if (field == NULL) {
		CHECK_WITH(fscanf(in, "%llu", &value), _ret == 1);
	} else {
		while (fgets(line, sizeof(line), in))
			if (sscanf(line, "%63s %llu", key, &value) == 2 &&
			    strcmp(key, field) == 0)
				break;
		CHECK_WITH(strcmp(key, field), _ret == 0);
	}
	CHECK(fclose(in));
	return value;
}

static unsigned long long memory_stall(void)
{
	char line[256];
	unsigned long long total;
	FILE *in = CHECK_WITH(fopen("/proc/pressure/memory", "r"), _ret != NULL);

	CHECK_WITH(fgets(line, sizeof(line), in), _ret != NULL);
	char *field = CHECK_WITH(strstr(line, "total="), _ret != NULL);
	CHECK_WITH(sscanf(field, "total=%llu", &total), _ret == 1);
	CHECK(fclose(in));
	return total;
}

static void cleanup(void)
{
	if (getpid() != owner)
		return;
	if (child > 0) {
		kill(child, SIGKILL);
		waitpid(child, NULL, 0);
	}
	rmdir(group);
	if (added_memory)
		write_value(ROOT, "cgroup.subtree_control", "-memory");
}

static void worker(void)
{
	size_t size = PAGES * page_size;
	volatile unsigned char *mapping = NULL;
	char cmd;

	CHECK(close(to_child[1]));
	CHECK(close(from_child[0]));
	while (read(to_child[0], &cmd, 1) == 1) {
		if (cmd == 'T') {
			mapping = CHECK_WITH(mmap(NULL, size, PROT_READ | PROT_WRITE,
						   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0),
					     _ret != MAP_FAILED);
			for (size_t i = 0; i < size; i += page_size)
				mapping[i] = 1;
		} else if (cmd == 'U') {
			CHECK(munmap((void *)mapping, size));
			mapping = NULL;
		} else if (cmd == 'F') {
			int status;
			pid_t reader = CHECK(fork());
			if (reader == 0) {
				for (size_t i = 0; i < size; i += page_size)
					if (mapping[i] != 1)
						_exit(2);
				_exit(0);
			}
			CHECK_WITH(waitpid(reader, &status, 0), _ret == reader);
			CHECK_WITH(status, WIFEXITED(status) && WEXITSTATUS(status) == 0);
		} else {
			_exit(3);
		}
		CHECK_WITH(write(from_child[1], "Y", 1), _ret == 1);
	}
	_exit(0);
}

static void send_command(char command)
{
	char feedback;

	CHECK_WITH(write(to_child[1], &command, 1), _ret == 1);
	CHECK_WITH(read(from_child[0], &feedback, 1), _ret == 1);
	CHECK_WITH(feedback, _ret == 'Y');
}

static void set_limit(const char *name, unsigned long long value)
{
	char text[32];

	CHECK_WITH(snprintf(text, sizeof(text), "%llu", value), _ret > 0);
	write_value(group, name, text);
}

FN_TEST(cgroup_memory)
{
	char path[PATH_MAX], pid_text[32];
	char unexpected_completion;
	unsigned long long initial, allocated, shared, released, stalls;
	int status;

	owner = getpid();
	page_size = CHECK(sysconf(_SC_PAGESIZE));
	CHECK(atexit(cleanup));
	CHECK_WITH(mkdtemp(group), _ret != NULL);
	CHECK_WITH(snprintf(path, sizeof(path), "%s/memory.current", group),
		   _ret > 0 && _ret < (int)sizeof(path));
	if (access(path, F_OK) != 0) {
		write_value(ROOT, "cgroup.subtree_control", "+memory");
		added_memory = 1;
	}
	CHECK(pipe2(to_child, O_CLOEXEC));
	CHECK(pipe2(from_child, O_CLOEXEC));
	child = CHECK(fork());
	if (child == 0)
		worker();
	CHECK(close(to_child[0]));
	CHECK(close(from_child[1]));
	CHECK_WITH(snprintf(pid_text, sizeof(pid_text), "%d", child), _ret > 0);
	write_value(group, "cgroup.procs", pid_text);
	initial = read_value("memory.current", NULL);
	send_command('T');
	allocated = read_value("memory.current", NULL);
	CHECK_WITH(allocated, _ret >= initial + (unsigned long long)PAGES * page_size);
	send_command('F');
	shared = read_value("memory.current", NULL);
	CHECK_WITH(shared, _ret < allocated + (unsigned long long)PAGES * page_size);
	send_command('U');
	for (int tries = 0; tries < 100; tries++) {
		released = read_value("memory.current", NULL);
		if (released + (unsigned long long)PAGES * page_size <= shared)
			break;
		usleep(20000);
	}
	printf("memory.current initial=%llu resident=%llu shared=%llu released=%llu\n",
	       initial, allocated, shared, released);
	fflush(stdout);
	CHECK_WITH(released, _ret + (unsigned long long)PAGES * page_size <= shared);
	puts("LINUX_CORE_MEMORY_ACCOUNT_PASS");

	stalls = memory_stall();
	set_limit("memory.high", released + 16 * page_size);
	send_command('T');
	CHECK_WITH(read_value("memory.events", "high"), _ret > 0);
	CHECK_WITH(memory_stall(), _ret > stalls);
	puts("LINUX_CORE_MEMORY_PRESSURE_PASS");

	send_command('U');
	// Use the settled baseline from the first unmap. The second unmap may
	// still retain charges until its TLB and RCU references are released.
	set_limit("memory.max", released + 16 * page_size);
	CHECK_WITH(write(to_child[1], "T", 1), _ret == 1);
	CHECK_WITH(read(from_child[0], &unexpected_completion, 1), _ret == 0);
	CHECK_WITH(waitpid(child, &status, 0), _ret == child);
	child = 0;
	CHECK_WITH(status, WIFSIGNALED(status));
	CHECK_WITH(read_value("memory.events", "max"), _ret > 0);
	puts("LINUX_CORE_MEMORY_MAX_PASS");
}
END_TEST()
