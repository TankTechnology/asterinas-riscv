// SPDX-License-Identifier: MPL-2.0

// Run only in an isolated guest. Reading trace_pipe drains the trace ring.
#define _GNU_SOURCE
#include <assert.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

#define TRACE "/proc/trace/"
static char buf[8 * 1024 * 1024];

static void marker(const char *text)
{
	int fd = open(TRACE "trace_marker", O_WRONLY);
	assert(fd >= 0);
	assert(write(fd, text, strlen(text)) == (ssize_t)strlen(text));
	assert(close(fd) == 0);
}

static void read_rest(int fd)
{
	size_t n = 0;
	for (;;) {
		assert(n < sizeof(buf) - 1);
		ssize_t r = read(fd, buf + n, 8191);
		assert(r >= 0);
		if (!r)
			break;
		n += r;
	}
	buf[n] = 0;
	assert(close(fd) == 0);
}

int main(void)
{
	int fd = open(TRACE "tracing_on", O_WRONLY);
	assert(fd >= 0 && write(fd, "1", 1) == 1 && close(fd) == 0);
	for (int i = 0; i < 128; ++i)
		marker("trace-fill-for-page-crossing");
	marker("trace-original");
	int slow = open(TRACE "trace_pipe", O_RDONLY);
	assert(slow >= 0);
	char byte;
	assert(read(slow, &byte, 1) == 1);
	off_t end = lseek(slow, 0, SEEK_END);
	assert(end > 4096 && read(slow, &byte, 1) == 0);
	assert(pread(slow, &byte, 1, end - 1) == 1);
	marker("trace-later");
	read_rest(open(TRACE "trace", O_RDONLY));
	assert(strstr(buf, "trace-original") && strstr(buf, "trace-later"));
	assert(lseek(slow, 1, SEEK_SET) == 1);
	read_rest(slow);
	assert(strstr(buf, "trace-original") && !strstr(buf, "trace-later"));
	read_rest(open(TRACE "trace_pipe", O_RDONLY));
	assert(!strstr(buf, "trace-original") && strstr(buf, "trace-later"));
	read_rest(open(TRACE "trace", O_RDONLY));
	assert(!strstr(buf, "trace-later"));
	puts("TRACE_PIPE_REGRESSION_PASS");
	return 0;
}
