// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <linux/seccomp.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <unistd.h>

static int query(unsigned flags, uint32_t *action)
{
	return syscall(SYS_seccomp, SECCOMP_GET_ACTION_AVAIL, flags, action);
}

int main(void)
{
	uint32_t actions[] = { SECCOMP_RET_KILL_PROCESS, SECCOMP_RET_KILL_THREAD,
			       SECCOMP_RET_TRAP, SECCOMP_RET_ERRNO, SECCOMP_RET_ALLOW };
	for (unsigned i = 0; i < sizeof(actions) / sizeof(*actions); i++) {
		uint32_t value = actions[i];
		assert(query(0, &value) == 0 && value == actions[i]);
	}

	uint32_t invalid = SECCOMP_RET_ERRNO | EINVAL;
	assert(query(0, &invalid) == -1 && errno == EOPNOTSUPP);
	assert(query(1, NULL) == -1 && errno == EINVAL);
	assert(query(0, NULL) == -1 && errno == EFAULT);
	puts("SECCOMP_ACTIONS_OK");
}
