// SPDX-License-Identifier: MPL-2.0
// Match the desktop observer. No writes in the sampling loop.
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t done;

static void stop(int sig)
{
	(void)sig;
	done = 1;
}

int main(void)
{
	char buffer[4096];
	int count = 0;
	struct timespec interval = { .tv_nsec = 100000000 };
	signal(SIGTERM, stop);
	while (!done) {
		int fd = open("/proc/stat", O_RDONLY);
		if (fd < 0 || read(fd, buffer, sizeof(buffer)) <= 0 || close(fd))
			return 1;
		count++;
		nanosleep(&interval, NULL);
	}
	printf("PROC_SAMPLES %d\n", count);
	return !count;
}
