// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <fcntl.h>
#include <linux/bpf.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define BASE "/proc/trace/"
#define WAKE "events/sched/sched_wakeup/enable"
#define SWITCH "events/sched/sched_switch/enable"

static void control(const char *file, const char *value)
{
	int fd = open(file, O_WRONLY);
	assert(fd >= 0);
	assert(write(fd, value, strlen(value)) == (ssize_t)strlen(value));
	close(fd);
}

static void check_program(void)
{
	// Asterinas trace-event program which returns zero without using helpers.
	struct bpf_insn insns[] = {
		{ .code = BPF_ALU64 | BPF_MOV | BPF_K, .dst_reg = BPF_REG_0 },
		{ .code = BPF_JMP | BPF_EXIT },
	};
	char license[128] = "GPL";
	char name[64] = "syscall:sys_enter";
	union bpf_attr attr = { .prog_type = 0x80000001U,
				.insn_cnt = 2,
				.insns = (uintptr_t)insns,
				.license = (uintptr_t)license };
	int prog = syscall(SYS_bpf, BPF_PROG_LOAD, &attr, sizeof(attr));
	assert(prog >= 0);
	memset(&attr, 0, sizeof(attr));
	attr.raw_tracepoint.name = (uintptr_t)name;
	attr.raw_tracepoint.prog_fd = prog;
	int link = syscall(SYS_bpf, BPF_RAW_TRACEPOINT_OPEN, &attr, sizeof(attr));
	assert(link >= 0);
	close(prog);
	assert(syscall(SYS_getpid) > 0);
	close(link);
	puts("BPF_LINK_PASS");
}

int main(void)
{
	check_program();
	int pipefd[2];
	assert(!pipe(pipefd));
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		char byte;
		close(pipefd[1]);
		_exit(read(pipefd[0], &byte, 1) == 1 ? 0 : 1);
	}
	close(pipefd[0]);
	char pid[24], wake[96], next[96];
	snprintf(pid, sizeof(pid), "%d", child);
	control(BASE "set_event_pid", pid);
	control(BASE WAKE, "1");
	control(BASE SWITCH, "1");
	usleep(100000);
	assert(write(pipefd[1], "a", 1) == 1);
	close(pipefd[1]);
	int status;
	assert(waitpid(child, &status, 0) == child && status == 0);
	control(BASE WAKE, "0");
	control(BASE SWITCH, "0");
	control(BASE "set_event_pid", "0");
	snprintf(wake, sizeof(wake), "%d/%d sched:sched_wakeup: pid=%d tid=%d",
		 getpid(), getpid(), child, child);
	snprintf(next, sizeof(next), "sched:sched_switch: next_pid=%d next_tid=%d",
		 child, child);
	int fd = open(BASE "trace", O_RDONLY);
	assert(fd >= 0);
	static char data[65536];
	size_t used = 0;
	while (used < sizeof(data) - 1) {
		ssize_t n = read(fd, data + used, sizeof(data) - used - 1);
		assert(n >= 0);
		if (!n)
			break;
		used += n;
	}
	close(fd);
	printf("SCHED_TRACE parent=%d child=%d\n%s", getpid(), child, data);
	fflush(stdout);
	assert(strstr(data, wake) && strstr(data, next));
	puts("BPF_SCHED_TRACE_PASS");
	return 0;
}
