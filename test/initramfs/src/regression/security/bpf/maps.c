// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/bpf.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int call_bpf(enum bpf_cmd cmd, union bpf_attr *attr)
{
	return syscall(SYS_bpf, cmd, attr, sizeof(*attr));
}

static int create_map_with_value_size(enum bpf_map_type type, size_t value_size)
{
	union bpf_attr attr;
	memset(&attr, 0, sizeof(attr));
	attr.map_type = type;
	attr.key_size = sizeof(uint32_t);
	attr.value_size = value_size;
	attr.max_entries = 2;
	strcpy(attr.map_name, "map_regression");
	return call_bpf(BPF_MAP_CREATE, &attr);
}

static int create_map(enum bpf_map_type type)
{
	return create_map_with_value_size(type, sizeof(uint64_t));
}

static int elem(enum bpf_cmd cmd, int fd, const uint32_t *key,
		void *result, uint64_t flags)
{
	union bpf_attr attr;
	memset(&attr, 0, sizeof(attr));
	attr.map_fd = fd;
	attr.key = (uintptr_t)key;
	attr.value = (uintptr_t)result;
	attr.flags = flags;
	return call_bpf(cmd, &attr);
}

static void test_array(void)
{
	uint32_t key = 0, next = UINT32_MAX;
	uint64_t value = UINT64_MAX;
	int fd = create_map(BPF_MAP_TYPE_ARRAY);
	assert(fd >= 0);
	assert((fcntl(fd, F_GETFD) & FD_CLOEXEC) != 0);

	struct pollfd pfd = {.fd = fd, .events = POLLIN};
	assert(poll(&pfd, 1, 0) == 1 && pfd.revents == POLLERR);

	assert(elem(BPF_MAP_LOOKUP_ELEM, fd, &key, &value, 0) == 0);
	assert(value == 0);
	value = UINT64_C(0x1122334455667788);
	assert(elem(BPF_MAP_UPDATE_ELEM, fd, &key, &value, BPF_NOEXIST) == -1);
	assert(errno == EEXIST);
	assert(elem(BPF_MAP_UPDATE_ELEM, fd, &key, &value, BPF_EXIST) == 0);
	assert(elem(BPF_MAP_DELETE_ELEM, fd, &key, NULL, 0) == -1);
	assert(errno == EINVAL);

	assert(elem(BPF_MAP_GET_NEXT_KEY, fd, NULL, &next, 0) == 0 && next == 0);
	assert(elem(BPF_MAP_GET_NEXT_KEY, fd, &key, &next, 0) == 0 && next == 1);
	key = 1;
	assert(elem(BPF_MAP_GET_NEXT_KEY, fd, &key, &next, 0) == -1);
	assert(errno == ENOENT);
	key = 2;
	assert(elem(BPF_MAP_UPDATE_ELEM, fd, &key, &value, 0) == -1);
	assert(errno == E2BIG);
	assert(close(fd) == 0);
	assert(elem(BPF_MAP_LOOKUP_ELEM, fd, &key, &value, 0) == -1);
	assert(errno == EBADF);
}

static void test_hash(void)
{
	/* All three keys have the same starting slot in Asterinas's hash. */
	uint32_t a = 1, b = 3, c = 5, first = 0, second = 0;
	uint64_t value = 42, found = 0;
	int fd = create_map(BPF_MAP_TYPE_HASH);
	assert(fd >= 0);
	assert(elem(BPF_MAP_LOOKUP_ELEM, fd, &a, &found, 0) == -1);
	assert(errno == ENOENT);
	assert(elem(BPF_MAP_UPDATE_ELEM, fd, &a, &value, BPF_EXIST) == -1);
	assert(errno == ENOENT);
	assert(elem(BPF_MAP_UPDATE_ELEM, fd, &a, &value, BPF_NOEXIST) == 0);
	assert(elem(BPF_MAP_UPDATE_ELEM, fd, &b, &value, BPF_NOEXIST) == 0);
	assert(elem(BPF_MAP_UPDATE_ELEM, fd, &c, &value, BPF_NOEXIST) == -1);
	assert(errno == E2BIG);
	assert(elem(BPF_MAP_DELETE_ELEM, fd, &a, NULL, 0) == 0);
	assert(elem(BPF_MAP_LOOKUP_ELEM, fd, &b, &found, 0) == 0 && found == value);
	assert(elem(BPF_MAP_UPDATE_ELEM, fd, &c, &value, BPF_NOEXIST) == 0);
	struct {
		uint32_t key;
		uint32_t guard;
	} narrow = { 0, UINT32_MAX };
	assert(elem(BPF_MAP_GET_NEXT_KEY, fd, &a, &narrow.key, 0) == 0);
	assert(narrow.guard == UINT32_MAX);
	first = narrow.key;
	assert(elem(BPF_MAP_GET_NEXT_KEY, fd, &first, &second, 0) == 0);
	assert((first == b && second == c) || (first == c && second == b));
	assert(elem(BPF_MAP_GET_NEXT_KEY, fd, &second, &a, 0) == -1);
	assert(errno == ENOENT);
	assert(elem(BPF_MAP_LOOKUP_ELEM, fd, &b, NULL, 0) == -1);
	assert(errno == EFAULT);
	assert(close(fd) == 0);
}

static void test_percpu(enum bpf_map_type kind)
{
	const long cpus = sysconf(_SC_NPROCESSORS_CONF);
	assert(cpus > 0);
	const size_t stride = 8;
	const size_t size = cpus * stride;
	uint8_t *value = calloc(1, size);
	uint8_t *output = calloc(1, size);
	assert(value && output);
	uint32_t key = 0;
	int fd = create_map_with_value_size(kind, 3);
	assert(fd >= 0);
	for (long cpu = 0; cpu < cpus; cpu++) {
		value[cpu * stride] = (uint8_t)cpu;
		value[cpu * stride + 1] = (uint8_t)(cpu >> 8);
		value[cpu * stride + 2] = 0xa7;
	}
	assert(elem(BPF_MAP_UPDATE_ELEM, fd, &key, value, BPF_ANY) == 0);
	assert(elem(BPF_MAP_LOOKUP_ELEM, fd, &key, output, 0) == 0);
	assert(memcmp(value, output, size) == 0);
	assert(close(fd) == 0);
	free(value);
	free(output);
}

int main(void)
{
	test_array();
	test_hash();
	test_percpu(BPF_MAP_TYPE_PERCPU_ARRAY);
	test_percpu(BPF_MAP_TYPE_PERCPU_HASH);

#ifdef __asterinas__
	/* A process without system capabilities cannot create global maps. */
	pid_t child = fork();
	assert(child >= 0);
	if (child == 0) {
		assert(setuid(65534) == 0);
		assert(create_map(BPF_MAP_TYPE_ARRAY) == -1 && errno == EPERM);
		_exit(0);
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
#endif
	puts("BPF_MAPS_REGRESSION_PASS");
	return 0;
}
