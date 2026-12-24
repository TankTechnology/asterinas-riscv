// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE

#include <elf.h>
#include <signal.h>
#include <stdint.h>
#include <sys/ptrace.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#include "../../common/test.h"
#include "../../common/yama_ptrace_scope.h"

struct fp_regs {
	uint64_t f[32];
	uint32_t fcsr;
	uint32_t padding;
};

FN_TEST(riscv_fpregs)
{
	SKIP_TEST_IF(read_yama_scope() == YAMA_SCOPE_NO_ATTACH);

	pid_t pid = CHECK(fork());
	if (pid == 0) {
		CHECK(ptrace(PTRACE_TRACEME, 0, 0, 0));
		CHECK(raise(SIGSTOP));
		unsigned int mode;
		__asm__ volatile("frrm %0" : "=r"(mode));
		_exit(mode != 1);
	}

	int status;
	CHECK_WITH(waitpid(pid, &status, 0), _ret == pid && WIFSTOPPED(status));

	struct fp_regs regs;
	memset(&regs, 0xff, sizeof(regs));
	struct iovec iov = { &regs, sizeof(regs) };
	TEST_RES(ptrace(PTRACE_GETREGSET, pid, NT_PRFPREG, &iov),
		 _ret == 0 && iov.iov_len == sizeof(regs) && !regs.padding);

	// Round toward zero. The kernel must ignore the padding on write.
	regs.fcsr = 1U << 5;
	regs.padding = UINT32_MAX;
	TEST_SUCC(ptrace(PTRACE_SETREGSET, pid, NT_PRFPREG, &iov));

	uint64_t value = 42;
	iov = (struct iovec){ &value, sizeof(value) };
	TEST_SUCC(ptrace(PTRACE_SETREGSET, pid, NT_PRFPREG, &iov));
	iov.iov_len = 1;
	TEST_ERRNO(ptrace(PTRACE_SETREGSET, pid, NT_PRFPREG, &iov), EINVAL);

	struct fp_regs after;
	iov = (struct iovec){ &after, sizeof(after) };
	TEST_RES(ptrace(PTRACE_GETREGSET, pid, NT_PRFPREG, &iov),
		 _ret == 0 && after.f[0] == value && after.f[1] == regs.f[1] &&
			 after.fcsr == regs.fcsr && !after.padding);
	TEST_SUCC(ptrace(PTRACE_CONT, pid, 0, 0));
	TEST_RES(waitpid(pid, &status, 0),
		 _ret == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
}
END_TEST()
