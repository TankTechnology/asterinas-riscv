// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <fcntl.h>
#include <linux/perf_event.h>
#include <poll.h>
#include <sched.h>
#include <stdint.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "../../common/test.h"

#define CPUS 4
#define SAMPLE_TYPE                                                  \
	(PERF_SAMPLE_IDENTIFIER | PERF_SAMPLE_IP | PERF_SAMPLE_TID | \
	 PERF_SAMPLE_TIME | PERF_SAMPLE_CPU | PERF_SAMPLE_PERIOD)

struct worker {
	int cpu, pid, tid;
};

struct capture {
	int fd;
	uint64_t id;
	size_t capacity;
	struct perf_event_mmap_page *meta;
};

static uint64_t monotonic_ns(void)
{
	struct timespec now;
	CHECK(clock_gettime(CLOCK_MONOTONIC, &now));
	return (uint64_t)now.tv_sec * 1000000000 + now.tv_nsec;
}

static struct perf_event_attr sample_attr(int mode)
{
	struct perf_event_attr attr = { 0 };
	attr.type = PERF_TYPE_SOFTWARE;
	attr.size = sizeof(attr);
	attr.config = PERF_COUNT_SW_CPU_CLOCK;
	attr.disabled = 1;
	attr.inherit = 1; /* CPU scope does not use task inheritance. */
	attr.exclude_kernel = mode == 1;
	attr.exclude_user = mode == 2;
	attr.sample_period = 4000000;
	attr.sample_type = SAMPLE_TYPE;
	attr.sample_id_all = 1;
	attr.read_format = PERF_FORMAT_ID | PERF_FORMAT_LOST;
	return attr;
}

static int open_capture(struct capture *capture, int cpu, int mode, int pages)
{
	struct perf_event_attr attr = sample_attr(mode);
	int fd = syscall(SYS_perf_event_open, &attr, -1, cpu, -1,
			 PERF_FLAG_FD_CLOEXEC);
	if (fd < 0)
		return -1;
	capture->fd = fd;
	CHECK(ioctl(fd, PERF_EVENT_IOC_ID, &capture->id));
	capture->capacity = pages * 4096;
	capture->meta =
		CHECK_WITH(mmap(NULL, (pages + 1) * 4096,
				PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0),
			   _ret != MAP_FAILED);
	CHECK_WITH(capture->meta->data_offset, _ret == 4096);
	CHECK_WITH(capture->meta->data_size, _ret == capture->capacity);
	return fd;
}

static void close_capture(struct capture *capture)
{
	CHECK(munmap(capture->meta, capture->capacity + 4096));
	CHECK(close(capture->fd));
}

static void ring_read(struct capture *capture, uint64_t at, void *out,
		      size_t size)
{
	char *data = (char *)capture->meta + capture->meta->data_offset;
	size_t offset = at & (capture->capacity - 1);
	size_t first = size < capture->capacity - offset ?
			       size :
			       capture->capacity - offset;
	memcpy(out, data + offset, first);
	memcpy((char *)out + first, data, size - first);
}

static void burn(unsigned int milliseconds)
{
	uint64_t until = monotonic_ns() + (uint64_t)milliseconds * 1000000;
	volatile unsigned long value = 1;
	while (monotonic_ns() < until) {
		for (unsigned int i = 0; i < 1024; i++)
			(void)syscall(SYS_getppid);
		for (unsigned int i = 0; i < 20000; i++)
			value = value * 1664525 + 1013904223;
	}
}

struct worker_args {
	int cpu, start, ready;
	unsigned int duration_ms;
};

static void *run_worker(void *opaque)
{
	struct worker_args *args = opaque;
	cpu_set_t mask;
	CPU_ZERO(&mask);
	CPU_SET(args->cpu, &mask);
	CHECK(sched_setaffinity(0, sizeof(mask), &mask));
	struct worker identity = { args->cpu, getpid(), syscall(SYS_gettid) };
	CHECK_WITH(write(args->ready, &identity, sizeof(identity)),
		   _ret == sizeof(identity));
	char byte;
	CHECK_WITH(read(args->start, &byte, 1), _ret == 1);
	burn(args->duration_ms);
	return NULL;
}

static void start_workers(struct capture *captures, int count, int start[2],
			  int ready[2], pid_t *children,
			  unsigned int duration_ms)
{
	CHECK(pipe(start));
	CHECK(pipe(ready));
	for (int cpu = 0; cpu < count; cpu++) {
		pid_t child = CHECK(fork());
		if (!child) {
			CHECK(close(start[1]));
			CHECK(close(ready[0]));
			for (int i = 0; i < count; i++)
				CHECK(close(captures[i].fd));
			struct worker_args args = { cpu, start[0], ready[1],
						    duration_ms };
			pthread_t thread;
			CHECK_WITH(pthread_create(&thread, NULL, run_worker,
						  &args),
				   _ret == 0);
			CHECK_WITH(pthread_join(thread, NULL), _ret == 0);
			_exit(0);
		}
		children[cpu] = child;
	}
	CHECK(close(start[0]));
	CHECK(close(ready[1]));
}

static void finish_workers(int count, int start[2], int ready[2],
			   pid_t *children)
{
	for (int cpu = 0; cpu < count; cpu++) {
		int status;
		CHECK_WITH(waitpid(children[cpu], &status, 0),
			   _ret == children[cpu]);
		CHECK_WITH(status, WIFEXITED(_ret) && WEXITSTATUS(_ret) == 0);
	}
	CHECK(close(start[1]));
	CHECK(close(ready[0]));
}

FN_TEST(invalid_cpu_scope_is_rejected)
{
	struct perf_event_attr attr = sample_attr(1);
	TEST_ERRNO(syscall(SYS_perf_event_open, &attr, -1, -1, -1, 0), EINVAL);
	TEST_ERRNO(syscall(SYS_perf_event_open, &attr, -1, 100000, -1, 0),
		   EINVAL);
	TEST_ERRNO(syscall(SYS_perf_event_open, &attr, 0, 0, -1, 0),
		   EOPNOTSUPP);
}
END_TEST()

FN_TEST(cpu_counting_accepts_legacy_size_zero_probe)
{
	struct perf_event_attr attr = sample_attr(0);
	attr.size = 0;
	attr.sample_period = 0;
	attr.sample_type = 0;
	int fd = syscall(SYS_perf_event_open, &attr, -1, 0, -1,
			 PERF_FLAG_FD_CLOEXEC);
	TEST_RES(fd, _ret >= 0);
	if (fd >= 0) {
		CHECK(ioctl(fd, PERF_EVENT_IOC_ENABLE, 0));
		CHECK(usleep(50000));
		CHECK(ioctl(fd, PERF_EVENT_IOC_DISABLE, 0));
		uint64_t first[3], second[3];
		CHECK_WITH(read(fd, first, sizeof(first)),
			   _ret == sizeof(first));
		TEST_RES(first[0], _ret >= 8000000);
		CHECK(usleep(20000));
		CHECK_WITH(read(fd, second, sizeof(second)),
			   _ret == sizeof(second));
		TEST_RES(second[0], _ret == first[0]);
		TEST_ERRNO(mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_SHARED,
				fd, 0),
			   ENODEV);
		CHECK(close(fd));
	}
}
END_TEST()

FN_TEST(dummy_metadata_uses_shared_output_without_samples)
{
	struct capture capture;
	int output = open_capture(&capture, 0, 0, 32);
	TEST_RES(output, _ret >= 0);
	if (output >= 0) {
		struct perf_event_attr attr = sample_attr(1);
		attr.config = PERF_COUNT_SW_DUMMY;
		attr.mmap = attr.mmap2 = attr.comm = attr.task = 1;
		int fd = syscall(SYS_perf_event_open, &attr, -1, 0, -1,
				 PERF_FLAG_FD_CLOEXEC);
		TEST_RES(fd, _ret >= 0);
		if (fd >= 0) {
			CHECK(ioctl(fd, PERF_EVENT_IOC_SET_OUTPUT, output));
			cpu_set_t original, single;
			CHECK(sched_getaffinity(0, sizeof(original),
						&original));
			CPU_ZERO(&single);
			CPU_SET(0, &single);
			CHECK(sched_setaffinity(0, sizeof(single), &single));
			CHECK(ioctl(fd, PERF_EVENT_IOC_ENABLE, 0));
			pid_t child = CHECK(fork());
			if (!child) {
				CHECK(close(output));
				CHECK(close(fd));
				execl("/bin/true", "true", NULL);
				_exit(1);
			}
			int status;
			CHECK_WITH(waitpid(child, &status, 0), _ret == child);
			CHECK_WITH(status,
				   WIFEXITED(_ret) && WEXITSTATUS(_ret) == 0);
			CHECK(ioctl(fd, PERF_EVENT_IOC_DISABLE, 0));
			CHECK(sched_setaffinity(0, sizeof(original),
						&original));
			uint64_t counts[3];
			CHECK_WITH(read(fd, counts, sizeof(counts)),
				   _ret == sizeof(counts));
			TEST_RES(counts[0], _ret == 0);
			TEST_RES(counts[2], _ret == 0);
			unsigned int forked = 0, comm = 0, exited = 0,
				     mapped = 0, samples = 0;
			uint64_t head = __atomic_load_n(
				&capture.meta->data_head, __ATOMIC_ACQUIRE);
			for (uint64_t at = 0; at < head;) {
				struct perf_event_header header;
				ring_read(&capture, at, &header,
					  sizeof(header));
				CHECK_WITH(header.size,
					   _ret >= 16 && _ret <= 8192);
				uint32_t pid;
				ring_read(&capture, at + 8, &pid, sizeof(pid));
				if (pid == (uint32_t)child) {
					forked += header.type ==
						  PERF_RECORD_FORK;
					comm += header.type == PERF_RECORD_COMM;
					exited += header.type ==
						  PERF_RECORD_EXIT;
					mapped += header.type ==
						  PERF_RECORD_MMAP2;
				}
				samples += header.type == PERF_RECORD_SAMPLE;
				at += header.size;
			}
			TEST_RES(forked, _ret == 1);
			TEST_RES(comm, _ret == 1);
			TEST_RES(exited, _ret == 1);
			TEST_RES(mapped, _ret > 0);
			TEST_RES(samples, _ret == 0);
			struct pollfd ready = { .fd = output,
						.events = POLLIN };
			TEST_RES(poll(&ready, 1, 0),
				 _ret == 1 && (ready.revents & POLLIN));
			CHECK(close(fd));
		}
		close_capture(&capture);
	}
}
END_TEST()

FN_TEST(unprivileged_cpu_scope_is_denied)
{
	pid_t child = CHECK(fork());
	if (!child) {
		CHECK(setgid(65534));
		CHECK(setuid(65534));
		struct perf_event_attr attr = sample_attr(1);
		int fd = syscall(SYS_perf_event_open, &attr, -1, 0, -1, 0);
		int denied = fd == -1 && errno == EPERM;
		attr.sample_period = 0;
		attr.exclude_kernel = 0;
		fd = syscall(SYS_perf_event_open, &attr, 0, -1, -1, 0);
		denied &= fd == -1 && errno == EPERM;
		attr.exclude_kernel = 1;
		fd = syscall(SYS_perf_event_open, &attr, 0, -1, -1, 0);
		if (fd < 0)
			_exit(2);
		CHECK(close(fd));
		int symbols = open("/proc/kallsyms", O_RDONLY);
		_exit(denied && symbols == -1 && errno == EACCES ? 0 : 1);
	}
	int status;
	CHECK_WITH(waitpid(child, &status, 0), _ret == child);
	TEST_RES(status, WIFEXITED(_ret) && WEXITSTATUS(_ret) == 0);
}
END_TEST()

FN_TEST(kallsyms_supports_short_reads_and_seek)
{
	int fd = open("/proc/kallsyms", O_RDONLY);
	TEST_RES(fd, _ret >= 0);
	if (fd >= 0) {
		char first[65] = { 0 }, again[32];
		CHECK_WITH(read(fd, first, 64), _ret == 64);
		TEST_RES(strstr(first, " T _text\n"), _ret != NULL);
		CHECK_WITH(lseek(fd, 3, SEEK_SET), _ret == 3);
		char byte;
		CHECK_WITH(read(fd, &byte, 1), _ret == 1);
		TEST_RES(byte, _ret == first[3]);
		CHECK_WITH(lseek(fd, 0, SEEK_SET), _ret == 0);
		for (unsigned int i = 0; i < sizeof(again); i++)
			CHECK_WITH(read(fd, &again[i], 1), _ret == 1);
		TEST_RES(memcmp(first, again, sizeof(again)), _ret == 0);
		CHECK(close(fd));
	}
}
END_TEST()

FN_TEST(cpu_rings_preserve_task_identity_and_domain)
{
	for (int mode = 0; mode < 3; mode++) {
		struct capture captures[CPUS];
		int opened = 0;
		for (int cpu = 0; cpu < CPUS; cpu++) {
			int fd = open_capture(&captures[cpu], cpu, mode, 4);
			TEST_RES(fd, _ret >= 0);
			if (fd < 0)
				break;
			opened++;
		}
		if (opened != CPUS) {
			for (int i = 0; i < opened; i++)
				close_capture(&captures[i]);
			continue;
		}
		int start[2], ready[2];
		pid_t children[CPUS];
		struct worker workers[CPUS];
		start_workers(captures, CPUS, start, ready, children, 450);
		for (int i = 0; i < CPUS; i++) {
			struct worker identity;
			CHECK_WITH(read(ready[0], &identity, sizeof(identity)),
				   _ret == sizeof(identity));
			CHECK_WITH(identity.cpu, _ret >= 0 && _ret < CPUS);
			workers[identity.cpu] = identity;
		}
		for (int cpu = 0; cpu < CPUS; cpu++)
			CHECK(ioctl(captures[cpu].fd, PERF_EVENT_IOC_ENABLE,
				    0));
		CHECK_WITH(write(start[1], "xxxx", CPUS), _ret == CPUS);
		finish_workers(CPUS, start, ready, children);
		unsigned int total_user = 0, total_kernel = 0;
		for (int cpu = 0; cpu < CPUS; cpu++) {
			struct capture *capture = &captures[cpu];
			CHECK(ioctl(capture->fd, PERF_EVENT_IOC_DISABLE, 0));
			uint64_t head = __atomic_load_n(
				&capture->meta->data_head, __ATOMIC_ACQUIRE);
			unsigned int target_samples = 0, bad = 0;
			for (uint64_t at = 0; at < head;) {
				struct perf_event_header header;
				ring_read(capture, at, &header, sizeof(header));
				CHECK_WITH(header.size, _ret == 56);
				uint64_t fields[6];
				ring_read(capture, at + sizeof(header), fields,
					  sizeof(fields));
				bad += header.type != PERF_RECORD_SAMPLE ||
				       fields[0] != capture->id ||
				       (uint32_t)fields[4] !=
					       (unsigned int)cpu ||
				       fields[1] == 0;
				unsigned int domain =
					header.misc &
					PERF_RECORD_MISC_CPUMODE_MASK;
				bad += domain != PERF_RECORD_MISC_USER &&
				       domain != PERF_RECORD_MISC_KERNEL;
				bad += mode == 1 &&
				       domain != PERF_RECORD_MISC_USER;
				bad += mode == 2 &&
				       domain != PERF_RECORD_MISC_KERNEL;
				total_user += domain == PERF_RECORD_MISC_USER;
				total_kernel += domain ==
						PERF_RECORD_MISC_KERNEL;
				target_samples +=
					(uint32_t)fields[2] ==
						(unsigned int)workers[cpu].pid &&
					(uint32_t)(fields[2] >> 32) ==
						(unsigned int)workers[cpu].tid;
				at += header.size;
			}
			uint64_t counts[3];
			CHECK_WITH(read(capture->fd, counts, sizeof(counts)),
				   _ret == sizeof(counts));
			TEST_RES(bad, _ret == 0);
			TEST_RES(target_samples, _ret > 0);
			TEST_RES(counts[2], _ret == 0);
			printf("PERF_SYSTEM_CPU mode=%d cpu=%d pid=%d tid=%d target_samples=%u\n",
			       mode, cpu, workers[cpu].pid, workers[cpu].tid,
			       target_samples);
			close_capture(capture);
		}
		printf("PERF_SYSTEM_DOMAIN mode=%d user=%u kernel=%u\n", mode,
		       total_user, total_kernel);
		if (mode != 2)
			TEST_RES(total_user, _ret > 0);
		if (mode != 1)
			TEST_RES(total_kernel, _ret > 0);
	}
}
END_TEST()

FN_TEST(full_ring_reports_loss_and_recovers_after_drain)
{
	struct capture capture;
	int fd = open_capture(&capture, 0, 0, 1);
	TEST_RES(fd, _ret >= 0);
	if (fd >= 0) {
		CHECK(ioctl(fd, PERF_EVENT_IOC_ENABLE, 0));
		CHECK(usleep(800000));
		CHECK(ioctl(fd, PERF_EVENT_IOC_DISABLE, 0));
		uint64_t counts[3];
		CHECK_WITH(read(fd, counts, sizeof(counts)),
			   _ret == sizeof(counts));
		TEST_RES(counts[2], _ret > 0);
		uint64_t head = __atomic_load_n(&capture.meta->data_head,
						__ATOMIC_ACQUIRE);
		TEST_RES(head, _ret <= capture.capacity);
		__atomic_store_n(&capture.meta->data_tail, head,
				 __ATOMIC_RELEASE);
		CHECK(ioctl(fd, PERF_EVENT_IOC_ENABLE, 0));
		CHECK(usleep(40000));
		CHECK(ioctl(fd, PERF_EVENT_IOC_DISABLE, 0));
		struct perf_event_header header;
		ring_read(&capture, head, &header, sizeof(header));
		TEST_RES(header.type, _ret == PERF_RECORD_LOST);
		uint64_t lost;
		ring_read(&capture, head + 16, &lost, sizeof(lost));
		TEST_RES(lost, _ret == counts[2]);
		printf("PERF_SYSTEM_LOSS lost=%lu recovered=1\n", lost);
		close_capture(&capture);
	}
}
END_TEST()

FN_TEST(closed_events_release_registry_slots)
{
	struct perf_event_attr attr = sample_attr(1);
	int first = syscall(SYS_perf_event_open, &attr, -1, 0, -1,
			    PERF_FLAG_FD_CLOEXEC);
	TEST_RES(first, _ret >= 0);
	if (first >= 0) {
		CHECK(close(first));
		for (int i = 0; i < 160; i++) {
			int fd = CHECK(syscall(SYS_perf_event_open, &attr, -1,
					       i % CPUS, -1,
					       PERF_FLAG_FD_CLOEXEC));
			CHECK(close(fd));
		}
	}
}
END_TEST()
