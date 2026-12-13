// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

/* Linux v6.12 mm/mlock.c: locks are not inherited, ONFAULT charges virtual
 * ranges, and mlockall replaces the policy for future mappings. These tests
 * deliberately check residency and lifecycle as well as VmLck accounting.
 * Each case runs in an isolated child and allocates only a few pages.
 */
static size_t page;

static size_t locked_bytes(void)
{
	FILE *stream = fopen("/proc/self/status", "r");
	assert(stream);
	char line[256];
	unsigned long value;
	while (fgets(line, sizeof(line), stream)) {
		if (sscanf(line, "VmLck: %lu kB", &value) == 1) {
			assert(!fclose(stream));
			return value * 1024;
		}
	}
	assert(!"VmLck missing");
	return 0;
}

static unsigned char *map_pages(size_t pages, int prot, int flags)
{
	void *address =
		mmap(NULL, pages * page, prot, MAP_ANONYMOUS | flags, -1, 0);
	assert(address != MAP_FAILED);
	return address;
}

static void resident(unsigned char *address, size_t pages, unsigned int mask)
{
	unsigned char vector[8];
	assert(pages <= sizeof(vector));
	assert(!mincore(address, pages * page, vector));
	for (size_t i = 0; i < pages; i++)
		assert(!!(vector[i] & 1) == !!(mask & (1U << i)));
}

static void wait_success(pid_t child)
{
	int status;
	assert(child > 0 && waitpid(child, &status, 0) == child);
	assert(WIFEXITED(status) && !WEXITSTATUS(status));
}

static void unprivileged_limit(size_t bytes)
{
	struct rlimit limit;
	assert(!getrlimit(RLIMIT_MEMLOCK, &limit));
	limit.rlim_cur = bytes;
	assert(!setrlimit(RLIMIT_MEMLOCK, &limit));
	assert(!setuid(65534));
}

static void range_accounting(void)
{
	unsigned char *address =
		map_pages(3, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	assert(!mlock(address + page, page));
	assert(locked_bytes() == page);
	assert(!mlock(address, 3 * page));
	assert(locked_bytes() == 3 * page);
	assert(!munlock(address + page, page));
	assert(locked_bytes() == 2 * page);
	assert(!munmap(address, 3 * page));
	assert(locked_bytes() == 0);
}

static void unaligned_rounding(void)
{
	unsigned char *address =
		map_pages(3, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	assert(!mlock(address + page - 1, 2));
	assert(locked_bytes() == 2 * page);
	assert(!munlock(address + page - 1, 2));
	assert(locked_bytes() == 0);
}

static void hole_preserves_prefix(void)
{
	unsigned char *address =
		map_pages(3, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	assert(!munmap(address + page, page));
	assert(mlock(address, 3 * page) == -1 && errno == ENOMEM);
	assert(locked_bytes() == page);
}

static void eager_private(void)
{
	unsigned char *address =
		map_pages(4, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	resident(address, 4, 0);
	assert(!mlock(address, 4 * page));
	resident(address, 4, 15);
	assert(locked_bytes() == 4 * page);
}

static void onfault_private(void)
{
	unsigned char *address =
		map_pages(4, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	assert(!syscall(SYS_mlock2, address, 4 * page, MLOCK_ONFAULT));
	assert(locked_bytes() == 4 * page);
	resident(address, 4, 0);
	address[page] = 42;
	resident(address, 4, 2);
}

static void onfault_shared(void)
{
	unsigned char *address = map_pages(4, PROT_WRITE, MAP_SHARED);
	address[0] = 42;
	assert(!syscall(SYS_mlock2, address, 4 * page, MLOCK_ONFAULT));
	assert(locked_bytes() == 4 * page);
	resident(address, 4, 1);
	address[2 * page] = 43;
	resident(address, 4, 5);
}

static void eager_replaces_onfault(void)
{
	unsigned char *address =
		map_pages(4, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	assert(!syscall(SYS_mlock2, address, 4 * page, MLOCK_ONFAULT));
	assert(!mlock(address + page, 2 * page));
	resident(address, 4, 6);
	assert(locked_bytes() == 4 * page);
}

static void onfault_invalid_flags(void)
{
	unsigned char *address = map_pages(1, PROT_READ, MAP_PRIVATE);
	assert(syscall(SYS_mlock2, address, page, 2) == -1 && errno == EINVAL);
}

static void zero_length(void)
{
	assert(!mlock(NULL, 0));
	assert(!munlock(NULL, 0));
}

static void zero_length_unaligned(void)
{
	unsigned char *address =
		map_pages(1, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	assert(!mlock(address + 1, 0));
	assert(locked_bytes() == page);
}

static void beyond_address_space(void)
{
	assert(mlock((void *)(uintptr_t)(-page), 2 * page) == -1 &&
	       errno == EINVAL);
}

static void fork_clears_locks(void)
{
	unsigned char *address =
		map_pages(2, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	assert(!mlock(address, 2 * page));
	address[0] = 42;
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		assert(locked_bytes() == 0);
		assert(!madvise(address, page, MADV_DONTNEED));
		assert(address[0] == 0);
		_exit(0);
	}
	wait_success(child);
	assert(locked_bytes() == 2 * page && address[0] == 42);
}

static void fork_clears_future(void)
{
	assert(!mlockall(MCL_FUTURE));
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		unsigned char *address =
			map_pages(1, PROT_READ | PROT_WRITE, MAP_PRIVATE);
		assert(locked_bytes() == 0);
		assert(!madvise(address, page, MADV_DONTNEED));
		_exit(0);
	}
	wait_success(child);
}

static void unmap_drops_accounting(void)
{
	unsigned char *address =
		map_pages(3, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	assert(!mlock(address, 3 * page));
	assert(!munmap(address + page, page));
	assert(locked_bytes() == 2 * page);
	assert(!munmap(address, 3 * page));
	assert(locked_bytes() == 0);
}

static void fixed_replacement_unlocks(void)
{
	unsigned char *address =
		map_pages(3, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	assert(!mlock(address, 3 * page));
	assert(mmap(address + page, page, PROT_READ | PROT_WRITE,
		    MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1,
		    0) == address + page);
	assert(locked_bytes() == 2 * page);
	assert(!madvise(address + page, page, MADV_DONTNEED));
}

static void remap_preserves_lock(void)
{
	unsigned char *address =
		map_pages(2, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	unsigned char *target = map_pages(2, PROT_NONE, MAP_PRIVATE);
	assert(!mlock(address, 2 * page));
	address[0] = 42;
	assert(mremap(address, 2 * page, 2 * page,
		      MREMAP_MAYMOVE | MREMAP_FIXED, target) == target);
	assert(locked_bytes() == 2 * page && target[0] == 42);
	assert(madvise(target, page, MADV_DONTNEED) == -1 && errno == EINVAL);
	assert(!munmap(target, 2 * page));
	assert(locked_bytes() == 0);
}

static void remap_grows_lock(void)
{
	unsigned char *address =
		map_pages(2, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	assert(!mlock(address, 2 * page));
	address = mremap(address, 2 * page, 3 * page, MREMAP_MAYMOVE);
	assert(address != MAP_FAILED);
	assert(locked_bytes() == 3 * page);
	resident(address, 3, 7);
}

static void remap_shrinks_lock(void)
{
	unsigned char *address =
		map_pages(3, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	assert(!mlock(address, 3 * page));
	address = mremap(address, 3 * page, page, 0);
	assert(address != MAP_FAILED && locked_bytes() == page);
}

static void discard_locked_rejected(void)
{
	unsigned char *address =
		map_pages(2, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	assert(!mlock(address, 2 * page));
	address[0] = 42;
	assert(madvise(address, page, MADV_DONTNEED) == -1 && errno == EINVAL);
	assert(address[0] == 42);
	resident(address, 2, 3);
}

static void unlock_allows_discard(void)
{
	unsigned char *address =
		map_pages(2, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	assert(!mlock(address, 2 * page));
	address[0] = 42;
	assert(!munlock(address, page));
	assert(!madvise(address, page, MADV_DONTNEED));
	assert(address[0] == 0);
	assert(locked_bytes() == page);
}

static void map_locked_eager(void)
{
	unsigned char *address =
		map_pages(2, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_LOCKED);
	assert(locked_bytes() == 2 * page);
	resident(address, 2, 3);
}

static void future_eager(void)
{
	assert(!mlockall(MCL_FUTURE));
	unsigned char *address =
		map_pages(2, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	resident(address, 2, 3);
	/* Later stdio allocations may also be locked: require at least this range. */
	assert(!mlockall(MCL_FUTURE | MCL_ONFAULT));
	assert(locked_bytes() >= 2 * page);
}

static void future_onfault(void)
{
	assert(!mlockall(MCL_FUTURE | MCL_ONFAULT));
	unsigned char *address =
		map_pages(2, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	resident(address, 2, 0);
	assert(locked_bytes() >= 2 * page);
}

static void current_does_not_lock_future(void)
{
	assert(!mlockall(MCL_CURRENT | MCL_ONFAULT));
	unsigned char *address =
		map_pages(2, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	assert(!madvise(address, 2 * page, MADV_DONTNEED));
	resident(address, 2, 0);
}

static void current_replaces_future_policy(void)
{
	assert(!mlockall(MCL_FUTURE | MCL_ONFAULT));
	assert(!mlockall(MCL_CURRENT | MCL_ONFAULT));
	unsigned char *address =
		map_pages(2, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	assert(!madvise(address, 2 * page, MADV_DONTNEED));
}

static void unlockall_clears_future(void)
{
	assert(!mlockall(MCL_FUTURE));
	assert(!munlockall());
	unsigned char *address =
		map_pages(2, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	assert(locked_bytes() == 0);
	resident(address, 2, 0);
}

static void invalid_all_flags(void)
{
	assert(mlockall(0) == -1 && errno == EINVAL);
	assert(mlockall(MCL_ONFAULT) == -1 && errno == EINVAL);
	assert(mlockall(8) == -1 && errno == EINVAL);
}

static void limit_overlap_not_double_charged(void)
{
	unsigned char *address =
		map_pages(2, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	unprivileged_limit(2 * page);
	assert(!mlock(address, page));
	assert(!mlock(address, 2 * page));
	assert(!mlock(address, 2 * page));
	assert(locked_bytes() == 2 * page);
}

static void limit_exceeded(void)
{
	unsigned char *address =
		map_pages(2, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	unprivileged_limit(page);
	assert(mlock(address, 2 * page) == -1 && errno == ENOMEM);
	assert(locked_bytes() == 0);
}

static void zero_limit_unprivileged(void)
{
	unsigned char *address =
		map_pages(1, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	unprivileged_limit(0);
	assert(mlock(address, page) == -1 && errno == EPERM);
}

static void onfault_reserves_limit(void)
{
	unsigned char *address =
		map_pages(3, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	unprivileged_limit(2 * page);
	assert(!syscall(SYS_mlock2, address, 2 * page, MLOCK_ONFAULT));
	assert(syscall(SYS_mlock2, address + 2 * page, page, MLOCK_ONFAULT) ==
		       -1 &&
	       errno == ENOMEM);
	resident(address, 3, 0);
}

static void future_checks_changed_limit(void)
{
	assert(!mlockall(MCL_FUTURE | MCL_ONFAULT));
	unprivileged_limit(page);
	assert(mmap(NULL, 2 * page, PROT_READ | PROT_WRITE,
		    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) == MAP_FAILED &&
	       errno == EAGAIN);
}

static void future_zero_limit_returns_eagain(void)
{
	assert(!mlockall(MCL_FUTURE | MCL_ONFAULT));
	unprivileged_limit(0);
	assert(mmap(NULL, page, PROT_READ | PROT_WRITE,
		    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) == MAP_FAILED &&
	       errno == EAGAIN);
}

static void explicit_map_locked_zero_limit_returns_eperm(void)
{
	unprivileged_limit(0);
	assert(mmap(NULL, page, PROT_READ | PROT_WRITE,
		    MAP_PRIVATE | MAP_ANONYMOUS | MAP_LOCKED, -1,
		    0) == MAP_FAILED &&
	       errno == EPERM);
}

static void unlockall_clears_future_after_zero_limit(void)
{
	assert(!mlockall(MCL_FUTURE | MCL_ONFAULT));
	unprivileged_limit(0);
	assert(!munlockall());
	unsigned char *address =
		map_pages(1, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	assert(!munmap(address, page));
}

static void subpage_limit_is_enomem(void)
{
	unsigned char *address =
		map_pages(1, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	unprivileged_limit(1);
	assert(mlock(address, page) == -1 && errno == ENOMEM);
}

static void map_locked_limit(void)
{
	unprivileged_limit(page);
	assert(mmap(NULL, 2 * page, PROT_READ | PROT_WRITE,
		    MAP_PRIVATE | MAP_ANONYMOUS | MAP_LOCKED, -1,
		    0) == MAP_FAILED &&
	       errno == EAGAIN);
}

static void remap_limit(void)
{
	unsigned char *address =
		map_pages(1, PROT_READ | PROT_WRITE, MAP_PRIVATE);
	unprivileged_limit(page);
	assert(!mlock(address, page));
	assert(mremap(address, page, 2 * page, MREMAP_MAYMOVE) == MAP_FAILED &&
	       errno == EAGAIN);
	assert(locked_bytes() == page);
	resident(address, 1, 1);
}

static void file_cache_survives_fadvise(int shared)
{
	char path[] = "/tmp/mlock-lifecycle-XXXXXX";
	int fd = mkstemp(path);
	assert(fd >= 0 && !unlink(path));
	assert(!ftruncate(fd, 3 * page));
	unsigned char value = 42;
	assert(pwrite(fd, &value, 1, page) == 1 && !fsync(fd));
	unsigned char *address = mmap(NULL, 3 * page, PROT_READ,
				      shared ? MAP_SHARED : MAP_PRIVATE, fd, 0);
	assert(address != MAP_FAILED);
	assert(!mlock(address + page, page));
	assert(address[page] == 42);
	assert(!posix_fadvise(fd, 0, 3 * page, POSIX_FADV_DONTNEED));
	unsigned char vector[3];
	assert(!mincore(address, 3 * page, vector));
	assert(vector[1] & 1);
	assert(address[page] == 42 && locked_bytes() == page);
	assert(!munmap(address, 3 * page) && !close(fd));
}

static void shared_cache_pinned(void)
{
	file_cache_survives_fadvise(1);
}
static void private_cache_pinned(void)
{
	file_cache_survives_fadvise(0);
}

static void truncate_still_invalidates(void)
{
	char path[] = "/tmp/mlock-truncate-XXXXXX";
	int fd = mkstemp(path);
	assert(fd >= 0 && !unlink(path) && !ftruncate(fd, page));
	unsigned char *address = mmap(NULL, page, PROT_READ, MAP_SHARED, fd, 0);
	assert(address != MAP_FAILED && !mlock(address, page));
	assert(!ftruncate(fd, 0));
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		volatile unsigned char value = *address;
		(void)value;
		_exit(2);
	}
	int status;
	assert(waitpid(child, &status, 0) == child);
	assert(WIFSIGNALED(status) && WTERMSIG(status) == SIGBUS);
	assert(!munmap(address, page) && !close(fd));
}

static void noaccess_population_failure_keeps_lock(void)
{
	unsigned char *address = map_pages(2, PROT_NONE, MAP_PRIVATE);
	int result = mlock(address, 2 * page);
	int saved_errno = errno;
	printf("MLOCK_NOACCESS result=%d errno=%d locked=%zu\n", result,
	       saved_errno, locked_bytes());
	assert(result == -1 && saved_errno == ENOMEM);
	assert(locked_bytes() == 2 * page);
	resident(address, 2, 0);
	assert(!mprotect(address, 2 * page, PROT_READ | PROT_WRITE));
	address[0] = 42;
	assert(madvise(address, page, MADV_DONTNEED) == -1 && errno == EINVAL);
}

struct test_case {
	const char *name;
	void (*run)(void);
};
#define CASE(name)          \
	{                   \
		#name, name \
	}
static const struct test_case cases[] = {
	CASE(range_accounting),
	CASE(unaligned_rounding),
	CASE(hole_preserves_prefix),
	CASE(eager_private),
	CASE(onfault_private),
	CASE(onfault_shared),
	CASE(eager_replaces_onfault),
	CASE(onfault_invalid_flags),
	CASE(zero_length),
	CASE(zero_length_unaligned),
	CASE(beyond_address_space),
	CASE(fork_clears_locks),
	CASE(fork_clears_future),
	CASE(unmap_drops_accounting),
	CASE(fixed_replacement_unlocks),
	CASE(remap_preserves_lock),
	CASE(remap_grows_lock),
	CASE(remap_shrinks_lock),
	CASE(discard_locked_rejected),
	CASE(unlock_allows_discard),
	CASE(map_locked_eager),
	CASE(future_eager),
	CASE(future_onfault),
	CASE(current_does_not_lock_future),
	CASE(current_replaces_future_policy),
	CASE(unlockall_clears_future),
	CASE(invalid_all_flags),
	CASE(limit_overlap_not_double_charged),
	CASE(limit_exceeded),
	CASE(zero_limit_unprivileged),
	CASE(onfault_reserves_limit),
	CASE(future_checks_changed_limit),
	CASE(map_locked_limit),
	CASE(remap_limit),
	CASE(shared_cache_pinned),
	CASE(private_cache_pinned),
	CASE(truncate_still_invalidates),
	CASE(noaccess_population_failure_keeps_lock),
	CASE(future_zero_limit_returns_eagain),
	CASE(explicit_map_locked_zero_limit_returns_eperm),
	CASE(unlockall_clears_future_after_zero_limit),
	CASE(subpage_limit_is_enomem),
};

int main(void)
{
	page = sysconf(_SC_PAGESIZE);
	assert(page > 0 && getuid() == 0);
	/* Resolve stdio/status allocations before MCL_FUTURE tests. */
	FILE *warmup = fopen("/proc/self/status", "r");
	assert(warmup && !fclose(warmup));
	unsigned int passed = 0;
	const unsigned int count = sizeof(cases) / sizeof(cases[0]);
	for (unsigned int i = 0; i < count; i++) {
		fflush(NULL);
		pid_t child = fork();
		assert(child >= 0);
		if (!child) {
			alarm(8);
			struct rlimit limit;
			assert(!getrlimit(RLIMIT_MEMLOCK, &limit));
			limit.rlim_cur = limit.rlim_max < 64 * 1024 * 1024 ?
						 limit.rlim_max :
						 64 * 1024 * 1024;
			assert(limit.rlim_cur >= 4 * 1024 * 1024);
			assert(!setrlimit(RLIMIT_MEMLOCK, &limit));
			cases[i].run();
			fflush(NULL);
			_exit(0);
		}
		int status;
		assert(waitpid(child, &status, 0) == child);
		int valid = WIFEXITED(status) && !WEXITSTATUS(status);
		passed += valid;
		printf("MLOCK_LIFECYCLE_CASE index=%u name=%s status=%d passed=%d\n",
		       i, cases[i].name, status, valid);
	}
	printf("MLOCK_LIFECYCLE_%s cases=%u/%u\n",
	       passed == count ? "PASS" : "FAIL", passed, count);
	return passed != count;
}
