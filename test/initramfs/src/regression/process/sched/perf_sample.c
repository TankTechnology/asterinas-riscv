// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <errno.h>
#include <linux/perf_event.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#include "../../common/test.h"

static uint64_t clock_ns(void)
{
	struct timespec now;

	CHECK(clock_gettime(CLOCK_MONOTONIC, &now));
	return (uint64_t)now.tv_sec * 1000000000 + now.tv_nsec;
}

FN_TEST(perf_sample)
{
	const long page = CHECK(sysconf(_SC_PAGESIZE));
	struct perf_event_attr attr = { 0 };
	struct perf_event_mmap_page *ring;
	uint64_t event_id;
	uint64_t counts[3];
	uint64_t head;
	unsigned int samples = 0;
	uint64_t end;
	pid_t pid = getpid();
	struct pollfd ready;
	int fd;

	attr.type = PERF_TYPE_SOFTWARE;
	attr.size = sizeof(attr);
	attr.config = PERF_COUNT_SW_TASK_CLOCK;
	attr.disabled = 1;
	attr.exclude_kernel = 1;
	attr.sample_period = 4000000;
	attr.read_format = PERF_FORMAT_ID | PERF_FORMAT_LOST;
	attr.sample_type = PERF_SAMPLE_IDENTIFIER | PERF_SAMPLE_IP |
			   PERF_SAMPLE_TID | PERF_SAMPLE_TIME |
			   PERF_SAMPLE_CPU | PERF_SAMPLE_PERIOD;
	fd = CHECK(syscall(SYS_perf_event_open, &attr, 0, -1, -1,
			   PERF_FLAG_FD_CLOEXEC));
	CHECK(ioctl(fd, PERF_EVENT_IOC_ID, &event_id));
	ring = CHECK_WITH(mmap(NULL, page * 3, PROT_READ | PROT_WRITE,
			       MAP_SHARED, fd, 0),
			  _ret != MAP_FAILED);
	CHECK_WITH(ring->data_offset, _ret == (uint64_t)page);
	CHECK_WITH(ring->data_size, _ret == (uint64_t)page * 2);
	ready = (struct pollfd){ .fd = fd, .events = POLLIN };
	CHECK_WITH(poll(&ready, 1, 0), _ret == 0);
	CHECK(ioctl(fd, PERF_EVENT_IOC_ENABLE, 0));
	end = clock_ns() + 350000000;
	while (clock_ns() < end)
		for (volatile unsigned int spin = 0; spin < 100000; spin++) {
		}
	CHECK(ioctl(fd, PERF_EVENT_IOC_DISABLE, 0));
	CHECK_WITH(poll(&ready, 1, 0), _ret == 1);
	head = __atomic_load_n(&ring->data_head, __ATOMIC_ACQUIRE);
	CHECK_WITH(head, _ret > 0 && _ret <= ring->data_size);
	for (uint64_t at = 0; at < head;) {
		const struct perf_event_header *header =
			(const void *)((char *)ring + ring->data_offset + at);
		const uint64_t *fields = (const void *)(header + 1);

		CHECK_WITH(header->type, _ret == PERF_RECORD_SAMPLE);
		CHECK_WITH(header->misc, _ret == PERF_RECORD_MISC_USER);
		CHECK_WITH(header->size, _ret == 7 * sizeof(uint64_t));
		CHECK_WITH(fields[0], _ret == event_id);
		CHECK_WITH(fields[1], _ret != 0);
		CHECK_WITH((uint32_t)fields[2], _ret == (uint32_t)pid);
		CHECK_WITH((uint32_t)(fields[2] >> 32), _ret == (uint32_t)pid);
		CHECK_WITH(fields[3], _ret > 0);
		CHECK_WITH(fields[5], _ret >= attr.sample_period);
		at += header->size;
		samples++;
	}
	CHECK_WITH(samples, _ret >= 2);
	CHECK_WITH(read(fd, counts, sizeof(counts)), _ret == sizeof(counts));
	CHECK_WITH(counts[1], _ret == event_id);
	CHECK_WITH(counts[2], _ret == 0);
	__atomic_store_n(&ring->data_tail, head, __ATOMIC_RELEASE);
	CHECK_WITH(poll(&ready, 1, 0), _ret == 0);
	CHECK(munmap(ring, page * 3));
	CHECK(close(fd));
	puts("LINUX_CORE_PERF_SAMPLE_PASS");
}
END_TEST()
