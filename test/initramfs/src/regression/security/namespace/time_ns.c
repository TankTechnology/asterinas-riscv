// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/sched.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define NSEC 1000000000LL

static int64_t ns(struct timespec ts)
{
	return ts.tv_sec * NSEC + ts.tv_nsec;
}

static int64_t raw_time(clockid_t clock)
{
	struct timespec ts;
	assert(syscall(SYS_clock_gettime, clock, &ts) == 0);
	return ns(ts);
}

#ifdef __riscv
// Call the actual vDSO symbol even when a static libc uses the syscall.
typedef int (*clock_fn)(clockid_t, struct timespec *);
// Linux vDSOs may omit DT_HASH and carry only the GNU hash table.
// Symbols in the last nonempty bucket occupy the end of the symbol table.
static uint32_t gnu_symbol_count(const uint32_t *table)
{
	const uint32_t *buckets = table + 4 + table[2] * 2;
	const uint32_t *chains = buckets + table[0];
	uint32_t index = 0;
	for (uint32_t i = 0; i < table[0]; ++i)
		if (buckets[i] > index)
			index = buckets[i];
	if (index < table[1])
		return table[1];
	while (!(chains[index - table[1]] & 1))
		++index;
	return index + 1;
}

static clock_fn vdso_clock(void)
{
	uintptr_t base = getauxval(AT_SYSINFO_EHDR);
	assert(base);
	const Elf64_Ehdr *eh = (void *)base;
	const Elf64_Phdr *ph = (void *)(base + eh->e_phoff);
	const Elf64_Sym *symbols = NULL;
	const char *names = NULL;
	uint32_t count = 0;
	for (int i = 0; i < eh->e_phnum; i++) {
		if (ph[i].p_type != PT_DYNAMIC)
			continue;
		const Elf64_Dyn *d = (void *)(base + ph[i].p_vaddr);
		for (; d->d_tag != DT_NULL; d++) {
			const void *p = (void *)(base + d->d_un.d_ptr);
			if (d->d_tag == DT_HASH)
				count = ((const uint32_t *)p)[1];
			if (d->d_tag == DT_SYMTAB)
				symbols = p;
			if (d->d_tag == DT_GNU_HASH && !count)
				count = gnu_symbol_count(p);
			if (d->d_tag == DT_STRTAB)
				names = p;
		}
	}
	assert(count && names && symbols);
	for (uint32_t i = 0; i < count; ++i)
		if (!strcmp(names + symbols[i].st_name, "__vdso_clock_gettime"))
			return (clock_fn)(base + symbols[i].st_value);
	abort();
}
#endif

static void check_clocks(int mono, int boot)
{
	int64_t host = raw_time(CLOCK_REALTIME);
	const clockid_t clocks[] = { CLOCK_MONOTONIC, CLOCK_MONOTONIC_COARSE,
				     CLOCK_MONOTONIC_RAW, CLOCK_BOOTTIME,
				     CLOCK_REALTIME };
	for (size_t i = 0; i < sizeof(clocks) / sizeof(*clocks); ++i) {
		clockid_t id = clocks[i];
		struct timespec ts;
		int64_t start = raw_time(id);
		assert(clock_gettime(id, &ts) == 0);
		assert(llabs(ns(ts) - start) < NSEC);
#ifdef __riscv
		assert(vdso_clock()(id, &ts) == 0);
		assert(llabs(ns(ts) - start) < NSEC);
#endif
		if (id == CLOCK_REALTIME)
			assert(llabs(start - host) < NSEC);
		else {
			int shift = id == CLOCK_BOOTTIME ? boot : mono;
			assert(llabs(start - shift * NSEC -
				     raw_time(CLOCK_MONOTONIC) + mono * NSEC) < NSEC);
		}
	}
}

static void configure(const char *value, int error)
{
	int fd = open("/proc/self/timens_offsets", O_WRONLY);
	assert(fd >= 0);
	ssize_t n = write(fd, value, strlen(value));
	if (error)
		assert(n == -1 && errno == error);
	else
		assert(n == (ssize_t)strlen(value));
	assert(close(fd) == 0);
}

static void absolute_timer(clockid_t id)
{
	int fd = timerfd_create(id, TFD_NONBLOCK);
	assert(fd >= 0);
	int64_t start = raw_time(id);
	int64_t end = start + 30000000;
	struct itimerspec spec = { .it_value = { end / NSEC, end % NSEC } };
	assert(timerfd_settime(fd, TFD_TIMER_ABSTIME, &spec, NULL) == 0);
	struct pollfd p = { .fd = fd, .events = POLLIN };
	assert(poll(&p, 1, 1000) == 1);
	assert(raw_time(id) >= end);
	uint64_t count;
	assert(read(fd, &count, sizeof(count)) == sizeof(count) && count == 1);
	assert(close(fd) == 0);
}

static void reap(pid_t pid)
{
	int status;
	assert(waitpid(pid, &status, 0) == pid);
	assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

int main(int argc, char **argv)
{
	alarm(12);
	setbuf(stdout, NULL);
	if (argc == 2 && !strcmp(argv[1], "exec")) {
		check_clocks(60, 120);
		puts("TIMENS_EXEC_PASS");
		return 0;
	}
	int original = open("/proc/self/ns/time", O_RDONLY);
	assert(original >= 0);
	assert(unshare(CLONE_NEWTIME) == 0);
	int future = open("/proc/self/ns/time_for_children", O_RDONLY);
	assert(future >= 0);
	struct stat a, b;
	assert(fstat(original, &a) == 0 && fstat(future, &b) == 0);
	assert(a.st_ino != b.st_ino);
	configure("monotonic 4 0\nboottime 0 1000000000\n", EINVAL);
	configure("monotonic -5000000000 0\n", ERANGE);
	configure("realtime 10 0\n", EINVAL);
	configure("monotonic 60 0\nboottime 120 0\n", 0);
	int64_t before = raw_time(CLOCK_MONOTONIC);
	check_clocks(0, 0);
	pid_t pid = fork();
	assert(pid >= 0);
	if (!pid) {
		assert(llabs(raw_time(CLOCK_MONOTONIC) - before - 60 * NSEC) < NSEC);
		check_clocks(60, 120);
		absolute_timer(CLOCK_MONOTONIC);
		absolute_timer(CLOCK_BOOTTIME);
		assert(setns(original, CLONE_NEWTIME) == 0);
		assert(llabs(raw_time(CLOCK_MONOTONIC) - before) < 2 * NSEC);
		check_clocks(0, 0);
		assert(setns(future, 0) == 0);
		check_clocks(60, 120);
		puts("TIMENS_SETNS_TIMERFD_PASS");
		execl("/proc/self/exe", argv[0], "exec", NULL);
		_exit(2);
	}
	reap(pid);
	configure("monotonic 10 0\n", EACCES);
	check_clocks(0, 0);
	assert(raw_time(CLOCK_MONOTONIC) - before < 5 * NSEC);
	assert(close(original) == 0 && close(future) == 0);
	puts("TIMENS_LIFECYCLE_PASS");
	return 0;
}
