// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/bpf.h>
#include <linux/filter.h>
#include <linux/netlink.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>

static int load_filter(int length)
{
	struct bpf_insn insns[] = {
		{ .code = BPF_ALU64 | BPF_MOV | BPF_K, .imm = length },
		{ .code = BPF_JMP | BPF_EXIT },
	};
	char license[128] = "GPL";
	union bpf_attr attr = { .prog_type = BPF_PROG_TYPE_SOCKET_FILTER,
				.insn_cnt = 2,
				.insns = (uintptr_t)insns,
				.license = (uintptr_t)license };
	int fd = syscall(SYS_bpf, BPF_PROG_LOAD, &attr, sizeof(attr));
	assert(fd >= 0);
	return fd;
}

static void attach(int sock, int length)
{
	int fd = load_filter(length);
	assert(!setsockopt(sock, SOL_SOCKET, SO_ATTACH_BPF, &fd, sizeof(fd)));
	close(fd);
}

static int detach(int sock)
{
	int zero = 0;
	return setsockopt(sock, SOL_SOCKET, SO_DETACH_FILTER, &zero, sizeof(zero));
}

static void classic(int fd)
{
	struct sock_filter code[] = {
		BPF_STMT(BPF_LD | BPF_H | BPF_ABS, 0),
		BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, 0x6162, 0, 1),
		BPF_STMT(BPF_RET | BPF_K, 3),
		BPF_STMT(BPF_RET | BPF_K, 0),
	};
	struct sock_fprog prog = { .len = 4, .filter = code };
	assert(!setsockopt(fd, SOL_SOCKET, SO_ATTACH_FILTER, &prog, sizeof(prog)));
}

static void emit(void)
{
	const char change[] = "change 12345678-1234-1234-1234-123456789abc";
	int fd = open("/sys/devices/virtual/mem/null/uevent", O_WRONLY);
	assert(fd >= 0);
	assert(write(fd, change, sizeof(change) - 1) == sizeof(change) - 1);
	close(fd);
}

int main(void)
{
	int pair[2], invalid = -1;
	char buf[8];
	assert(!socketpair(AF_UNIX, SOCK_DGRAM, 0, pair));
	int rx = dup(pair[1]);
	assert(rx >= 0);
	assert(send(pair[0], "old", 3, 0) == 3);
	attach(pair[1], 2);
	assert(recv(rx, buf, sizeof(buf), 0) == 3 && !memcmp(buf, "old", 3));
	assert(send(pair[0], "abcd", 4, 0) == 4);
	assert(recv(rx, buf, sizeof(buf), 0) == 2 && !memcmp(buf, "ab", 2));
	classic(rx);
	assert(send(pair[0], "bad", 3, 0) == 3);
	assert(recv(rx, buf, sizeof(buf), MSG_DONTWAIT) < 0 && errno == EAGAIN);
	assert(send(pair[0], "abcd", 4, 0) == 4);
	assert(recv(rx, buf, sizeof(buf), 0) == 3 && !memcmp(buf, "abc", 3));
	attach(rx, 0);
	assert(setsockopt(rx, SOL_SOCKET, SO_ATTACH_BPF, &invalid, sizeof(invalid)) < 0 &&
	       errno == EBADF);
	assert(send(pair[0], "abc", 3, 0) == 3);
	assert(recv(rx, buf, sizeof(buf), MSG_DONTWAIT) < 0 && errno == EAGAIN);
	assert(!detach(pair[1]));
	assert(detach(rx) < 0 && errno == ENOENT);
	assert(send(pair[0], "full", 4, 0) == 4);
	assert(recv(rx, buf, sizeof(buf), 0) == 4 && !memcmp(buf, "full", 4));
	close(rx);
	close(pair[0]);
	close(pair[1]);
	puts("UNIX_FILTER_OK");

	int fd = socket(AF_NETLINK, SOCK_DGRAM, NETLINK_KOBJECT_UEVENT);
	assert(fd >= 0);
	struct sockaddr_nl addr = { .nl_family = AF_NETLINK, .nl_groups = 1 };
	attach(fd, 0);
	assert(!bind(fd, (struct sockaddr *)&addr, sizeof(addr)));
	emit();
	assert(recv(fd, buf, sizeof(buf), MSG_DONTWAIT) < 0 && errno == EAGAIN);
	attach(fd, 6);
	emit();
	assert(recv(fd, buf, sizeof(buf), 0) == 6 && !memcmp(buf, "change", 6));
	assert(!detach(fd));
	emit();
	assert(recv(fd, buf, sizeof(buf), 0) == sizeof(buf));
	puts("UEVENT_FILTER_DELIVERY_OK");
	close(fd);
	puts("UEVENT_FILTER_BIND_OK");
	return 0;
}
