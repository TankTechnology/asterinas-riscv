// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

#include <assert.h>

struct vm_sizes {
	size_t current_kb, peak_kb;
};

static struct vm_sizes read_sizes(void)
{
	char text[4096];
	int fd = open("/proc/self/status", O_RDONLY);
	assert(fd >= 0);
	size_t used = 0;
	/* Exercise short reads too; perf consumes this interface through libc. */
	for (;;) {
		ssize_t n = read(fd, text + used, 7);
		assert(n >= 0);
		if (!n)
			break;
		used += n;
		assert(used + 8 < sizeof(text));
	}
	text[used] = '\0';
	assert(close(fd) == 0);
	char *size = strstr(text, "VmSize:\t");
	char *peak = strstr(text, "VmPeak:\t");
	assert(size != NULL);
	assert(peak != NULL);
	struct vm_sizes result;
	assert(sscanf(size, "VmSize:\t%zu kB", &result.current_kb) == 1);
	assert(sscanf(peak, "VmPeak:\t%zu kB", &result.peak_kb) == 1);
	assert(result.peak_kb >= result.current_kb);
	return result;
}

static void wait_success(pid_t pid)
{
	int status;
	assert(waitpid(pid, &status, 0) == pid);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

int main(int argc, char **argv)
{
	alarm(15);
	if (argc == 3 && !strcmp(argv[1], "--after-exec")) {
		struct vm_sizes sizes = read_sizes();
		assert(sizes.peak_kb < strtoull(argv[2], NULL, 10));
		return 0;
	}
	struct vm_sizes before = read_sizes();
	const size_t bytes = 64 * 1024 * 1024;
	void *region = mmap(NULL, bytes, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS,
			    -1, 0);
	assert(region != MAP_FAILED);
	struct vm_sizes grown = read_sizes();
	assert(grown.current_kb == before.current_kb + bytes / 1024);
	assert(grown.peak_kb >= grown.current_kb);
	assert(munmap(region, bytes) == 0);
	struct vm_sizes shrunk = read_sizes();
	assert(shrunk.current_kb == before.current_kb);
	assert(shrunk.peak_kb == grown.peak_kb);

	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		struct vm_sizes sizes = read_sizes();
		/* A new address space starts its own high-water mark at fork. */
		assert(sizes.peak_kb == sizes.current_kb);
		_exit(0);
	}
	wait_success(child);
	char old_peak[32];
	snprintf(old_peak, sizeof(old_peak), "%zu", grown.peak_kb);
	child = fork();
	assert(child >= 0);
	if (!child) {
		execl("/proc/self/exe", argv[0], "--after-exec", old_peak,
		      NULL);
		_exit(127);
	}
	wait_success(child);
	puts("PROC_VM_PEAK_PASS");
	return 0;
}
