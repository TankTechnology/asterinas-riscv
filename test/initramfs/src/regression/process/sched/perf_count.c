// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <linux/perf_event.h>
#include <pthread.h>
#include <stdint.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "../../common/test.h"

static uint64_t monotonic_ns(void)
{
	struct timespec now;
	CHECK(clock_gettime(CLOCK_MONOTONIC, &now));
	return (uint64_t)now.tv_sec * 1000000000 + now.tv_nsec;
}

static void burn(void)
{
	uint64_t end = monotonic_ns() + 350000000;
	while (monotonic_ns() < end)
		for (volatile unsigned int i = 0; i < 10000; i++) {
		}
}

/* Exec ourselves as a bounded worker before the remaining constructors run. */
FN_SETUP(exec_worker)
{
	if (getenv("PERF_COUNT_EXEC_WORKER")) {
		burn();
		_exit(0);
	}
}
END_SETUP()

static int open_counter(unsigned int event, pid_t pid, int inherit,
			int exclude_both)
{
	struct perf_event_attr attr = { 0 };
	attr.type = PERF_TYPE_SOFTWARE;
	attr.size = sizeof(attr);
	attr.config = event;
	attr.inherit = inherit;
	attr.exclude_user = exclude_both;
	attr.exclude_kernel = exclude_both;
	return CHECK(syscall(SYS_perf_event_open, &attr, pid, -1, -1,
			     PERF_FLAG_FD_CLOEXEC));
}

static uint64_t read_counter(int fd)
{
	uint64_t value;
	CHECK_WITH(read(fd, &value, sizeof(value)), _ret == sizeof(value));
	return value;
}

FN_TEST(sleep_does_not_count_as_cpu_time)
{
	int fd = open_counter(PERF_COUNT_SW_CPU_CLOCK, 0, 0, 0);
	CHECK(usleep(250000));
	CHECK(ioctl(fd, PERF_EVENT_IOC_DISABLE, 0));
	uint64_t value = read_counter(fd);
	printf("PERF_COUNT_SLEEP value_ns=%lu\n", value);
	TEST_RES(value, _ret < 125000000);
	CHECK(close(fd));
}
END_TEST()

FN_TEST(counting_sample_layout_does_not_enable_sampling)
{
	struct perf_event_attr attr = { 0 };
	attr.type = PERF_TYPE_SOFTWARE;
	attr.size = sizeof(attr);
	attr.config = PERF_COUNT_SW_TASK_CLOCK;
	attr.sample_type = PERF_SAMPLE_IDENTIFIER;
	int fd = syscall(SYS_perf_event_open, &attr, 0, -1, -1,
			 PERF_FLAG_FD_CLOEXEC);
	TEST_RES(fd, _ret >= 0);
	if (fd >= 0) {
		CHECK(close(fd));
	}
}
END_TEST()

FN_TEST(excluded_domains_do_not_count)
{
	int fd = open_counter(PERF_COUNT_SW_TASK_CLOCK, 0, 0, 1);
	burn();
	CHECK(ioctl(fd, PERF_EVENT_IOC_DISABLE, 0));
	TEST_RES(read_counter(fd), _ret == 0);
	CHECK(close(fd));
}
END_TEST()

FN_TEST(reaped_target_retains_final_cpu_count)
{
	for (unsigned int event = 0; event <= 1; event++) {
		int ready[2], start[2];
		CHECK(pipe(ready));
		CHECK(pipe(start));
		pid_t child = CHECK(fork());
		if (!child) {
			char byte;
			CHECK(close(ready[0]));
			CHECK(close(start[1]));
			CHECK_WITH(write(ready[1], "r", 1), _ret == 1);
			CHECK_WITH(read(start[0], &byte, 1), _ret == 1);
			burn();
			_exit(0);
		}
		CHECK(close(ready[1]));
		CHECK(close(start[0]));
		char byte;
		CHECK_WITH(read(ready[0], &byte, 1), _ret == 1);
		int fd = open_counter(event, child, 0, 0);
		CHECK_WITH(write(start[1], "s", 1), _ret == 1);
		int status;
		CHECK_WITH(waitpid(child, &status, 0), _ret == child);
		TEST_RES(status, WIFEXITED(_ret) && WEXITSTATUS(_ret) == 0);
		uint64_t value = read_counter(fd);
		CHECK(usleep(40000));
		uint64_t again = read_counter(fd);
		printf("PERF_COUNT_REAP event=%u value_ns=%lu again_ns=%lu\n",
		       event, value, again);
		TEST_RES(value, _ret >= 8000000);
		TEST_RES(again, _ret == value);
		CHECK(close(fd));
		CHECK(close(ready[0]));
		CHECK(close(start[1]));
	}
}
END_TEST()

static void *thread_burn(void *unused)
{
	(void)unused;
	burn();
	return NULL;
}

FN_TEST(inherited_accounting_retains_joined_thread_time)
{
	int fd = open_counter(PERF_COUNT_SW_TASK_CLOCK, 0, 1, 0);
	pthread_t thread;
	CHECK_WITH(pthread_create(&thread, NULL, thread_burn, NULL), _ret == 0);
	CHECK_WITH(pthread_join(thread, NULL), _ret == 0);
	CHECK(ioctl(fd, PERF_EVENT_IOC_DISABLE, 0));
	uint64_t value = read_counter(fd);
	printf("PERF_COUNT_JOIN value_ns=%lu\n", value);
	TEST_RES(value, _ret >= 100000000);
	CHECK(close(fd));
}
END_TEST()

static void wait_ok(pid_t child)
{
	int status;
	CHECK_WITH(waitpid(child, &status, 0), _ret == child);
	CHECK_WITH(status, WIFEXITED(_ret) && WEXITSTATUS(_ret) == 0);
}

static void send_byte(int fd)
{
	CHECK_WITH(write(fd, "x", 1), _ret == 1);
}

static void receive_byte(int fd)
{
	char byte;
	CHECK_WITH(read(fd, &byte, 1), _ret == 1);
}

FN_TEST(inherit_covers_fork_and_grandchild_once)
{
	int values[2];
	CHECK(pipe(values));
	int fd = open_counter(PERF_COUNT_SW_TASK_CLOCK, 0, 1, 0);
	pid_t child = CHECK(fork());
	if (!child) {
		CHECK(close(values[0]));
		int own = open_counter(PERF_COUNT_SW_TASK_CLOCK, 0, 0, 0);
		pid_t grandchild = CHECK(fork());
		if (!grandchild) {
			int own_grandchild =
				open_counter(PERF_COUNT_SW_TASK_CLOCK, 0, 0, 0);
			burn();
			uint64_t value = read_counter(own_grandchild);
			CHECK_WITH(write(values[1], &value, sizeof(value)),
				   _ret == sizeof(value));
			_exit(0);
		}
		wait_ok(grandchild);
		burn();
		uint64_t value = read_counter(own);
		CHECK_WITH(write(values[1], &value, sizeof(value)),
			   _ret == sizeof(value));
		_exit(0);
	}
	CHECK(close(values[1]));
	uint64_t first, second;
	CHECK_WITH(read(values[0], &first, sizeof(first)),
		   _ret == sizeof(first));
	CHECK_WITH(read(values[0], &second, sizeof(second)),
		   _ret == sizeof(second));
	wait_ok(child);
	CHECK(ioctl(fd, PERF_EVENT_IOC_DISABLE, 0));
	uint64_t total = read_counter(fd), expected = first + second;
	printf("PERF_COUNT_TREE total=%lu descendants=%lu\n", total, expected);
	TEST_RES(expected, _ret >= 100000000);
	TEST_RES(total,
		 _ret + 32000000 >= expected && _ret <= expected + 160000000);
	CHECK(close(fd));
	CHECK(close(values[0]));
}
END_TEST()

static void *existing_thread(void *arg)
{
	int fd = *(int *)arg;
	receive_byte(fd);
	burn();
	return NULL;
}

FN_TEST(inherit_does_not_include_existing_threads)
{
	int start[2];
	CHECK(pipe(start));
	pthread_t thread;
	CHECK_WITH(pthread_create(&thread, NULL, existing_thread, &start[0]),
		   _ret == 0);
	int fd = open_counter(PERF_COUNT_SW_TASK_CLOCK, 0, 1, 0);
	send_byte(start[1]);
	CHECK_WITH(pthread_join(thread, NULL), _ret == 0);
	CHECK(ioctl(fd, PERF_EVENT_IOC_DISABLE, 0));
	uint64_t total = read_counter(fd);
	printf("PERF_COUNT_EXISTING_THREAD total=%lu\n", total);
	TEST_RES(total, _ret < 100000000);
	CHECK(close(fd));
	CHECK(close(start[0]));
	CHECK(close(start[1]));
}
END_TEST()

FN_TEST(inherit_does_not_include_existing_child_descendants)
{
	int start[2];
	CHECK(pipe(start));
	pid_t child = CHECK(fork());
	if (!child) {
		CHECK(close(start[1]));
		receive_byte(start[0]);
		pid_t grandchild = CHECK(fork());
		if (!grandchild) {
			burn();
			_exit(0);
		}
		wait_ok(grandchild);
		_exit(0);
	}
	CHECK(close(start[0]));
	int fd = open_counter(PERF_COUNT_SW_TASK_CLOCK, 0, 1, 0);
	send_byte(start[1]);
	wait_ok(child);
	CHECK(ioctl(fd, PERF_EVENT_IOC_DISABLE, 0));
	TEST_RES(read_counter(fd), _ret < 100000000);
	CHECK(close(fd));
	CHECK(close(start[1]));
}
END_TEST()

FN_TEST(no_inherit_excludes_new_child)
{
	int fd = open_counter(PERF_COUNT_SW_TASK_CLOCK, 0, 0, 0);
	pid_t child = CHECK(fork());
	if (!child) {
		burn();
		_exit(0);
	}
	wait_ok(child);
	CHECK(ioctl(fd, PERF_EVENT_IOC_DISABLE, 0));
	TEST_RES(read_counter(fd), _ret < 100000000);
	CHECK(close(fd));
}
END_TEST()

FN_TEST(inherit_thread_only_includes_new_threads)
{
	struct perf_event_attr attr = { 0 };
	attr.type = PERF_TYPE_SOFTWARE;
	attr.size = sizeof(attr);
	attr.config = PERF_COUNT_SW_TASK_CLOCK;
	attr.inherit = 1;
	attr.inherit_thread = 1;
	int fd = CHECK(syscall(SYS_perf_event_open, &attr, 0, -1, -1,
			       PERF_FLAG_FD_CLOEXEC));
	pid_t child = CHECK(fork());
	if (!child) {
		burn();
		_exit(0);
	}
	wait_ok(child);
	uint64_t before = read_counter(fd);
	TEST_RES(before, _ret < 100000000);
	pthread_t thread;
	CHECK_WITH(pthread_create(&thread, NULL, thread_burn, NULL), _ret == 0);
	CHECK_WITH(pthread_join(thread, NULL), _ret == 0);
	CHECK(ioctl(fd, PERF_EVENT_IOC_DISABLE, 0));
	TEST_RES(read_counter(fd), _ret >= before + 100000000);
	CHECK(close(fd));
}
END_TEST()

FN_TEST(enable_on_exec_starts_only_after_successful_exec)
{
	for (int sampling = 0; sampling <= 1; ++sampling) {
		int start[2], ready[2];
		CHECK(pipe(start));
		CHECK(pipe(ready));
		pid_t child = CHECK(fork());
		if (!child) {
			CHECK(close(start[1]));
			CHECK(close(ready[0]));
			receive_byte(start[0]);
			burn();
			char *const argv[] = { "perf-count-worker", NULL };
			char *const envp[] = { "PERF_COUNT_EXEC_WORKER=1",
					       NULL };
			CHECK_WITH(execve("/nonexistent-perf-exec", argv, envp),
				   _ret == -1 && errno == ENOENT);
			send_byte(ready[1]);
			receive_byte(start[0]);
			CHECK(execve("/proc/self/exe", argv, envp));
			_exit(1);
		}
		CHECK(close(start[0]));
		CHECK(close(ready[1]));
		struct perf_event_attr attr = { 0 };
		attr.type = PERF_TYPE_SOFTWARE;
		attr.size = sizeof(attr);
		attr.config = PERF_COUNT_SW_TASK_CLOCK;
		attr.disabled = 1;
		attr.inherit = !sampling;
		attr.enable_on_exec = 1;
		if (sampling) {
			attr.exclude_kernel = 1;
			attr.sample_period = 4000000;
			attr.sample_type = PERF_SAMPLE_IP;
		}
		attr.read_format = PERF_FORMAT_TOTAL_TIME_ENABLED |
				   PERF_FORMAT_TOTAL_TIME_RUNNING;
		int fd = syscall(SYS_perf_event_open, &attr, child, -1, -1,
				 PERF_FLAG_FD_CLOEXEC);
		/* Old kernels reject the feature; release the child without stranding it. */
		int error = errno;
		TEST_RES(fd, _ret >= 0);
		struct perf_event_mmap_page *ring = NULL;
		const long length = 3 * CHECK(sysconf(_SC_PAGESIZE));
		if (sampling && fd >= 0) {
			ring = CHECK_WITH(mmap(NULL, length,
					       PROT_READ | PROT_WRITE,
					       MAP_SHARED, fd, 0),
					  _ret != MAP_FAILED);
		}
		send_byte(start[1]);
		receive_byte(ready[0]);
		if (ring)
			TEST_RES(__atomic_load_n(&ring->data_head,
						 __ATOMIC_ACQUIRE),
				 _ret == 0);
		if (fd >= 0) {
			uint64_t data[3];
			CHECK_WITH(read(fd, data, sizeof(data)),
				   _ret == sizeof(data));
			TEST_RES(data[0], _ret == 0);
			TEST_RES(data[1], _ret == 0);
		}
		send_byte(start[1]);
		wait_ok(child);
		if (ring) {
			uint64_t head = __atomic_load_n(&ring->data_head,
							__ATOMIC_ACQUIRE);
			TEST_RES(head, _ret > 0 && _ret <= ring->data_size);
			printf("PERF_SAMPLE_EXEC bytes=%lu\n", head);
			CHECK(munmap(ring, length));
		}
		if (fd >= 0) {
			uint64_t first[3], second[3];
			CHECK_WITH(read(fd, first, sizeof(first)),
				   _ret == sizeof(first));
			CHECK(usleep(50000));
			CHECK_WITH(read(fd, second, sizeof(second)),
				   _ret == sizeof(second));
			printf("PERF_COUNT_EXEC value=%lu enabled=%lu running=%lu\n",
			       first[0], first[1], first[2]);
			TEST_RES(first[0], _ret >= 100000000);
			TEST_RES(first[1], _ret > 0);
			TEST_RES(first[2], _ret > 0 && _ret <= first[1]);
			TEST_RES(memcmp(first, second, sizeof(first)),
				 _ret == 0);
			CHECK(close(fd));
		} else {
			printf("PERF_COUNT_EXEC unsupported_errno=%d\n", error);
		}
		CHECK(close(start[1]));
		CHECK(close(ready[0]));
	}
}
END_TEST()

FN_TEST(reset_preserves_enabled_time)
{
	struct perf_event_attr attr = { 0 };
	attr.type = PERF_TYPE_SOFTWARE;
	attr.size = sizeof(attr);
	attr.config = PERF_COUNT_SW_TASK_CLOCK;
	attr.read_format = PERF_FORMAT_TOTAL_TIME_ENABLED;
	int fd = CHECK(syscall(SYS_perf_event_open, &attr, 0, -1, -1,
			       PERF_FLAG_FD_CLOEXEC));
	burn();
	uint64_t before[2], after[2];
	CHECK(ioctl(fd, PERF_EVENT_IOC_DISABLE, 0));
	CHECK_WITH(read(fd, before, sizeof(before)), _ret == sizeof(before));
	CHECK(ioctl(fd, PERF_EVENT_IOC_RESET, 0));
	CHECK_WITH(read(fd, after, sizeof(after)), _ret == sizeof(after));
	TEST_RES(before[0], _ret >= 100000000);
	TEST_RES(after[0], _ret == 0);
	TEST_RES(after[1], _ret == before[1] && _ret > 0);
	CHECK(close(fd));
}
END_TEST()

FN_TEST(root_controls_apply_to_live_inherited_children)
{
	int start[2], ready[2];
	CHECK(pipe(start));
	CHECK(pipe(ready));
	int fd = open_counter(PERF_COUNT_SW_TASK_CLOCK, 0, 1, 0);
	pid_t child = CHECK(fork());
	if (!child) {
		CHECK(close(fd));
		CHECK(close(start[1]));
		CHECK(close(ready[0]));
		for (int phase = 0; phase < 3; phase++) {
			receive_byte(start[0]);
			burn();
			send_byte(ready[1]);
		}
		_exit(0);
	}
	CHECK(close(start[0]));
	CHECK(close(ready[1]));
	send_byte(start[1]);
	receive_byte(ready[0]);
	CHECK(ioctl(fd, PERF_EVENT_IOC_DISABLE, 0));
	uint64_t before = read_counter(fd);
	TEST_RES(before, _ret >= 100000000);
	send_byte(start[1]);
	receive_byte(ready[0]);
	TEST_RES(read_counter(fd), _ret == before);
	CHECK(ioctl(fd, PERF_EVENT_IOC_RESET, 0));
	TEST_RES(read_counter(fd), _ret == 0);
	CHECK(ioctl(fd, PERF_EVENT_IOC_ENABLE, 0));
	send_byte(start[1]);
	receive_byte(ready[0]);
	wait_ok(child);
	CHECK(ioctl(fd, PERF_EVENT_IOC_DISABLE, 0));
	uint64_t after = read_counter(fd);
	printf("PERF_COUNT_CHILD_CONTROLS before=%lu after=%lu\n", before,
	       after);
	TEST_RES(after, _ret >= 100000000 && _ret < before + 160000000);
	CHECK(close(fd));
	CHECK(close(start[1]));
	CHECK(close(ready[0]));
}
END_TEST()

FN_TEST(enable_on_exec_is_inherited_before_exec)
{
	struct perf_event_attr attr = { 0 };
	attr.type = PERF_TYPE_SOFTWARE;
	attr.size = sizeof(attr);
	attr.config = PERF_COUNT_SW_TASK_CLOCK;
	attr.disabled = 1;
	attr.inherit = 1;
	attr.enable_on_exec = 1;
	int fd = syscall(SYS_perf_event_open, &attr, 0, -1, -1,
			 PERF_FLAG_FD_CLOEXEC);
	TEST_RES(fd, _ret >= 0);
	if (fd >= 0) {
		pid_t child = CHECK(fork());
		if (!child) {
			char *const argv[] = { "perf-count-worker", NULL };
			char *const envp[] = { "PERF_COUNT_EXEC_WORKER=1",
					       NULL };
			CHECK(execve("/proc/self/exe", argv, envp));
			_exit(1);
		}
		wait_ok(child);
		TEST_RES(read_counter(fd), _ret >= 100000000);
		CHECK(close(fd));
	}
}
END_TEST()
