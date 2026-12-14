// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <linux/perf_event.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/ioctl.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int event(int leader, int disabled, int inherit, uint64_t format)
{
	struct perf_event_attr attr = {
		.size = sizeof(attr),
		.type = PERF_TYPE_SOFTWARE,
		.config = leader < 0 ? PERF_COUNT_SW_TASK_CLOCK : PERF_COUNT_SW_CPU_CLOCK,
		.disabled = disabled,
		.inherit = inherit,
		.read_format = format,
	};
	return syscall(SYS_perf_event_open, &attr, 0, -1, leader, 0);
}

static void burn(void)
{
	struct timespec now;
	assert(!clock_gettime(CLOCK_MONOTONIC, &now));
	long start = now.tv_sec * 1000000000L + now.tv_nsec;
	do {
		for (volatile unsigned int i = 0; i < 10000; i++) {
		}
		assert(!clock_gettime(CLOCK_MONOTONIC, &now));
	} while (now.tv_sec * 1000000000L + now.tv_nsec - start < 100000000L);
}

static uint64_t value(int fd)
{
	uint64_t result;
	assert(read(fd, &result, sizeof(result)) == sizeof(result));
	return result;
}

static void check_group(void)
{
	uint64_t fields[7], first, second;
	int leader = event(-1, 1, 0, PERF_FORMAT_GROUP | PERF_FORMAT_ID |
				       PERF_FORMAT_TOTAL_TIME_ENABLED |
				       PERF_FORMAT_TOTAL_TIME_RUNNING);
	assert(leader >= 0);
	int member = event(leader, 0, 0, 0);
	assert(member >= 0);
	assert(event(member, 0, 0, 0) < 0 && errno == EINVAL);
	assert(!ioctl(leader, PERF_EVENT_IOC_ID, &first));
	assert(!ioctl(member, PERF_EVENT_IOC_ID, &second));
	assert(first != second);
	burn();
	assert(value(member) == 0);
	assert(!ioctl(leader, PERF_EVENT_IOC_ENABLE, 0));
	burn();
	assert(!ioctl(leader, PERF_EVENT_IOC_DISABLE, 0));
	assert(read(leader, fields, sizeof(fields)) == sizeof(fields));
	assert(fields[0] == 2 && fields[1] && fields[1] == fields[2]);
	assert(fields[3] && fields[4] == first && fields[5] && fields[6] == second);
	burn();
	assert(value(member) == fields[5]);
	assert(!ioctl(member, PERF_EVENT_IOC_DISABLE, 0));
	assert(!prctl(PR_TASK_PERF_EVENTS_ENABLE, 0L, 0L, 0L, 0L));
	burn();
	assert(!prctl(PR_TASK_PERF_EVENTS_DISABLE, 0L, 0L, 0L, 0L));
	assert(value(member) == fields[5]);
	assert(!ioctl(member, PERF_EVENT_IOC_RESET, PERF_IOC_FLAG_GROUP));
	assert(read(leader, fields, sizeof(fields)) == sizeof(fields));
	assert(!fields[3] && !fields[5] && fields[1]);
	assert(!ioctl(member, PERF_EVENT_IOC_ENABLE, PERF_IOC_FLAG_GROUP));
	burn();
	assert(!ioctl(member, PERF_EVENT_IOC_DISABLE, PERF_IOC_FLAG_GROUP));
	assert(read(leader, fields, sizeof(fields)) == sizeof(fields));
	assert(fields[3] && fields[5]);
	close(leader);
	assert(!ioctl(member, PERF_EVENT_IOC_RESET, 0));
	assert(!ioctl(member, PERF_EVENT_IOC_ENABLE, 0));
	burn();
	assert(value(member) > 0);
	close(member);
	puts("PERF_GROUP_OK");
}

static void check_task(void)
{
	int fd = event(-1, 1, 1, 0);
	assert(fd >= 0);
	pid_t pid = fork();
	assert(pid >= 0);
	if (!pid) {
		assert(!prctl(PR_TASK_PERF_EVENTS_ENABLE, 0L, 0L, 0L, 0L));
		burn();
		_exit(0);
	}
	int status;
	assert(waitpid(pid, &status, 0) == pid);
	assert(WIFEXITED(status) && !WEXITSTATUS(status));
	uint64_t child = value(fd);
	assert(child > 0);
	burn();
	assert(value(fd) == child);
	close(fd);
	puts("PERF_TASK_INHERIT_OK");
}

int main(void)
{
	check_group();
	check_task();
	return 0;
}
