// SPDX-License-Identifier: MPL-2.0
// Run with and without asterinas.tlb_stats=1 on an isolated Asterinas guest.
#define _GNU_SOURCE
#include <assert.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

struct stats {
	unsigned long long fresh, protect, unmap, forked, copied;
};

static struct stats snapshot(int enabled)
{
	FILE *f = fopen("/proc/sys/kernel/asterinas_tlb_flush_stats", "r");
	assert(f);
	int actual;
	struct stats s;
	unsigned long long shared, freeze, remap;
	assert(fscanf(f, "enabled=%d\nflush_site: cow_shared=%llu fresh=%llu "
			 "unmap=%llu protect=%llu freeze=%llu remap=%llu fork=%llu cow_copy=%llu",
		      &actual, &shared, &s.fresh, &s.unmap, &s.protect,
		      &freeze, &remap, &s.forked, &s.copied) == 9);
	assert(actual == enabled && !fclose(f));
	if (!enabled)
		assert(!(shared | s.fresh | s.unmap | s.protect | freeze |
			 remap | s.forked | s.copied));
	return s;
}

int main(void)
{
	char line[4096];
	FILE *f = fopen("/proc/cmdline", "r");
	assert(f && fgets(line, sizeof(line), f) && !fclose(f));
	int enabled = strstr(line, "asterinas.tlb_stats=1") != NULL;
	struct stats before = snapshot(enabled);
	long page = sysconf(_SC_PAGESIZE);
	assert(page > 0);
	volatile char *p = mmap(NULL, page, PROT_READ | PROT_WRITE,
				MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	assert(p != MAP_FAILED);
	*p = 1;
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		*p = 2;
		_exit(*p != 2);
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0 && *p == 1);
	assert(mprotect((void *)p, page, PROT_READ) == 0);
	assert(munmap((void *)p, page) == 0);
	struct stats after = snapshot(enabled);
	if (enabled) {
		assert(after.fresh > before.fresh && after.copied > before.copied);
		assert(after.forked > before.forked && after.unmap > before.unmap);
		assert(after.protect > before.protect);
	}
	printf("FLUSH_SITES_OK enabled=%d\n", enabled);
}
