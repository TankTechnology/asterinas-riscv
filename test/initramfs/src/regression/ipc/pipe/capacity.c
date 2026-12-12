// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int page;
static int channel[2];
static int completion[2];
static atomic_int finished;

static uint64_t monotonic_ns(void)
{
	struct timespec time;
	assert(!clock_gettime(CLOCK_MONOTONIC, &time));
	return (uint64_t)time.tv_sec * 1000000000 + time.tv_nsec;
}

static void *blocked_writer(void *unused)
{
	(void)unused;
	assert(write(completion[1], "R", 1) == 1);
	assert(write(channel[1], "X", 1) == 1);
	assert(write(completion[1], "D", 1) == 1);
	return NULL;
}

static void *stream_writer(void *unused)
{
	(void)unused;
	unsigned char bytes[256];
	for (unsigned int offset = 0; offset < 16384; offset += sizeof(bytes)) {
		for (unsigned int i = 0; i < sizeof(bytes); i++)
			bytes[i] = (offset + i) % 251;
		assert(write(channel[1], bytes, sizeof(bytes)) == sizeof(bytes));
	}
	return NULL;
}

static void *resize_stream(void *unused)
{
	(void)unused;
	for (int i = 0; i < 64 && !atomic_load(&finished); i++) {
		int result = fcntl(channel[0], F_SETPIPE_SZ, (i % 2 + 2) * page);
		assert(result >= 0 || errno == EBUSY);
		sched_yield();
	}
	return NULL;
}

static void verify(int variant)
{
	assert(!pipe(channel));
	if (variant == 16) {
		uint64_t minimum = UINT64_MAX, maximum = 0;
		for (int i = 0; i < 20; i++) {
			struct timespec delay = { .tv_nsec = 2000000 };
			uint64_t start = monotonic_ns();
			assert(ppoll(NULL, 0, &delay, NULL) == 0);
			uint64_t elapsed = monotonic_ns() - start;
			assert(elapsed >= 2000000);
			if (elapsed < minimum) minimum = elapsed;
			if (elapsed > maximum) maximum = elapsed;
		}
		printf("PPOLL_DURATION request_ns=2000000 samples=20 min_ns=%lu max_ns=%lu\n",
		       (unsigned long)minimum, (unsigned long)maximum);
		return;
	}
	if (variant == 17) {
		assert(poll(NULL, 0, 0) == 0);
		return;
	}
	if (variant == 4) {
		errno = 0;
		assert(fcntl(-1, F_GETPIPE_SZ) == -1 && errno == EBADF);
		errno = 0;
		assert(fcntl(-1, F_SETPIPE_SZ, page) == -1 && errno == EBADF);
		return;
	}
	if (variant == 5 || variant == 6 || variant == 7) {
		int fd;
		if (variant == 5) fd = open("/dev/null", O_RDONLY);
		else if (variant == 6) fd = socket(AF_UNIX, SOCK_STREAM, 0);
		else {
			char name[100];
			snprintf(name, sizeof(name), "/tmp/pipe-capacity-%d", getpid());
			assert(!mkfifo(name, 0600));
			fd = open(name, O_PATH);
			assert(!unlink(name));
		}
		assert(fd >= 0);
		errno = 0;
		assert(fcntl(fd, F_GETPIPE_SZ) == -1 && errno == EBADF);
		errno = 0;
		assert(fcntl(fd, F_SETPIPE_SZ, page) == -1 && errno == EBADF);
		assert(!close(fd));
		return;
	}
	int original = fcntl(channel[0], F_GETPIPE_SZ);
	assert(original >= page && original == fcntl(channel[1], F_GETPIPE_SZ));
	if (variant == 0) {
		int fd = dup(channel[0]);
		assert(fd >= 0 && fcntl(fd, F_GETPIPE_SZ) == original);
		assert(!close(fd));
	} else if (variant == 1 || variant == 2 || variant == 3) {
		int requested = variant == 1 ? 0 : variant == 2 ? page + 1 : 3 * page;
		int expected = variant == 1 ? page : variant == 2 ? 2 * page : 4 * page;
		assert(fcntl(channel[0], F_SETPIPE_SZ, requested) == expected);
		assert(fcntl(channel[1], F_GETPIPE_SZ) == expected);
	} else if (variant == 8) {
		assert(fcntl(channel[0], F_SETPIPE_SZ, -1) == -1 && errno == EINVAL);
		assert(fcntl(channel[0], F_GETPIPE_SZ) == original);
	} else if (variant == 9 || variant == 10 || variant == 13) {
		int capacity = 2 * page;
		assert(fcntl(channel[0], F_SETPIPE_SZ, capacity) == capacity);
		unsigned char *input = malloc(capacity), *output = malloc(capacity);
		assert(input && output);
		for (int i = 0; i < capacity; i++) input[i] = i % 251;
		int length = variant == 13 ? 64 : page + page / 2;
		assert(write(channel[1], input, length) == length);
		if (variant == 9) {
			assert(fcntl(channel[1], F_SETPIPE_SZ, page) == -1 && errno == EBUSY);
			assert(fcntl(channel[0], F_GETPIPE_SZ) == capacity);
		} else if (variant == 10) {
			assert(read(channel[0], output, page) == page);
			assert(!memcmp(input, output, page));
			assert(write(channel[1], input, page) == page);
			memmove(input, input + page, page / 2);
			for (int i = 0; i < page; i++) input[page / 2 + i] = i % 251;
			assert(fcntl(channel[0], F_SETPIPE_SZ, 4 * page) == 4 * page);
		} else assert(fcntl(channel[0], F_SETPIPE_SZ, 0) == page);
		assert(read(channel[0], output, length) == length);
		assert(!memcmp(input, output, length));
		free(output); free(input);
	} else if (variant == 11 || variant == 12) {
		assert(fcntl(channel[0], F_SETPIPE_SZ, page) == page);
		char *bytes = calloc(1, page);
		assert(bytes && write(channel[1], bytes, page) == page);
		free(bytes);
		if (variant == 11) {
			assert(!pipe(completion));
			pthread_t writer;
			assert(!pthread_create(&writer, NULL, blocked_writer, NULL));
			char byte;
			assert(read(completion[0], &byte, 1) == 1 && byte == 'R');
			struct pollfd waiter = { .fd = completion[0], .events = POLLIN };
			assert(poll(&waiter, 1, 20) == 0);
			assert(fcntl(channel[0], F_SETPIPE_SZ, 2 * page) == 2 * page);
			assert(poll(&waiter, 1, 500) == 1);
			assert(read(completion[0], &byte, 1) == 1 && byte == 'D');
			assert(!pthread_join(writer, NULL));
			close(completion[0]); close(completion[1]);
		} else {
			int epoll = epoll_create1(EPOLL_CLOEXEC);
			assert(epoll >= 0);
			struct epoll_event event = { .events = EPOLLOUT | EPOLLET, .data.fd = channel[1] };
			assert(!epoll_ctl(epoll, EPOLL_CTL_ADD, channel[1], &event));
			assert(epoll_wait(epoll, &event, 1, 0) == 0);
			assert(fcntl(channel[0], F_SETPIPE_SZ, 2 * page) == 2 * page);
			assert(epoll_wait(epoll, &event, 1, 500) == 1);
			assert(event.data.fd == channel[1] && (event.events & EPOLLOUT));
			assert(!close(epoll));
		}
	} else if (variant == 14) {
		FILE *file = fopen("/proc/sys/fs/pipe-max-size", "r");
		int limit;
		assert(file && fscanf(file, "%d", &limit) == 1 && limit > 0 && limit < INT_MAX);
		assert(!fclose(file));
		assert(!setgid(1000) && !setuid(1000));
		assert(fcntl(channel[0], F_SETPIPE_SZ, limit + 1) == -1 && errno == EPERM);
		assert(fcntl(channel[0], F_GETPIPE_SZ) == original);
	} else if (variant == 15) {
		assert(fcntl(channel[0], F_SETPIPE_SZ, 2 * page) == 2 * page);
		pthread_t writer, resizer;
		assert(!pthread_create(&writer, NULL, stream_writer, NULL));
		assert(!pthread_create(&resizer, NULL, resize_stream, NULL));
		unsigned char bytes[512];
		int total = 0;
		while (total < 16384) {
			int count = read(channel[0], bytes, sizeof(bytes));
			assert(count > 0);
			for (int i = 0; i < count; i++) assert(bytes[i] == (total + i) % 251);
			total += count;
		}
		atomic_store(&finished, 1);
		assert(!pthread_join(writer, NULL));
		assert(!pthread_join(resizer, NULL));
	} else assert(0);
	assert(!close(channel[0]) && !close(channel[1]));
}

int main(void)
{
	page = sysconf(_SC_PAGESIZE);
	assert(page > 0);
	int passed = 0;
	for (int variant = 0; variant < 18; variant++) {
		fflush(NULL);
		pid_t child = fork();
		assert(child >= 0);
		if (!child) {
			alarm(8);
			verify(variant);
			fflush(NULL);
			_exit(0);
		}
		int status;
		assert(waitpid(child, &status, 0) == child);
		int valid = WIFEXITED(status) && !WEXITSTATUS(status);
		passed += valid;
		printf("PIPE_CAPACITY_CASE variant=%d status=%d passed=%d\n", variant, status, valid);
	}
	printf("PIPE_CAPACITY_%s cases=%d/18\n", passed == 18 ? "PASS" : "FAIL", passed);
	return passed != 18;
}
