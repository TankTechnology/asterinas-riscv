// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <unistd.h>

static struct rusage usage(int who)
{
	struct rusage value;
	assert(getrusage(who, &value) == 0);
	return value;
}

static void check_anonymous(long page, int guarded)
{
	// Leave one untouched interval between demand pages. Asterinas can
	// service adjacent COW pages together in a 16-page window.
	long stride = 32 * page;
	int protection = guarded ? PROT_NONE : (PROT_READ | PROT_WRITE);
	volatile char *anon = mmap(NULL, stride * 64, protection,
				   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	assert(anon != MAP_FAILED);
	// Exercise individual permission changes as well as a contiguous VMA.
	// Protected gaps also prevent Linux from using a transparent huge page.
	if (guarded) {
		for (int i = 0; i < 64; ++i)
			assert(mprotect((void *)(anon + i * stride), page,
					PROT_READ | PROT_WRITE) == 0);
	} else {
		// Keep the fault unit at one base page. Kernels built without
		// transparent huge pages may not recognize this advice.
		int ret = madvise((void *)anon, stride * 64, MADV_NOHUGEPAGE);
		assert(ret == 0 || errno == EINVAL);
		printf("MADV_NOHUGEPAGE rc=%d\n", ret);
	}
	struct rusage before = usage(RUSAGE_THREAD);
	for (int i = 0; i < 64; ++i)
		anon[i * stride] = 1;
	struct rusage after = usage(RUSAGE_THREAD);
	printf("anon minor %ld major %ld\n", after.ru_minflt - before.ru_minflt,
	       after.ru_majflt - before.ru_majflt);
	assert(after.ru_minflt - before.ru_minflt >= 64 && after.ru_majflt == before.ru_majflt);

	before = usage(RUSAGE_THREAD);
	for (int i = 0; i < 64; ++i)
		anon[i * stride] += 1;
	after = usage(RUSAGE_THREAD);
	assert(after.ru_minflt - before.ru_minflt < 4 && after.ru_majflt == before.ru_majflt);

	before = usage(RUSAGE_CHILDREN);
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		struct rusage start = usage(RUSAGE_SELF);
		for (int i = 0; i < 64; ++i)
			anon[i * stride] = 7;
		long delta = usage(RUSAGE_SELF).ru_minflt - start.ru_minflt;
		printf("COW minor %ld\n", delta);
		assert(delta >= 64);
		_exit(0);
	}
	int status;
	struct rusage waited;
	assert(wait4(child, &status, 0, &waited) == child && status == 0);
	assert(waited.ru_minflt >= 64 && usage(RUSAGE_CHILDREN).ru_minflt - before.ru_minflt == waited.ru_minflt);
	for (int i = 0; i < 64; ++i)
		assert(anon[i * stride] == 2);
	assert(munmap((void *)anon, stride * 64) == 0);
}

int main(int argc, char **argv)
{
	setbuf(stdout, NULL);
	long page = sysconf(_SC_PAGESIZE);
	assert(page > 0);
	check_anonymous(page, 0);
	check_anonymous(page, 1);

	// The QEMU fixture provides an untouched regular file on its read-only ext2 drive.
	if (argc > 1) {
		int fd = open(argv[1], O_RDONLY);
		assert(fd >= 0);
		for (int warm = 0; warm < 2; ++warm) {
			volatile char *file = mmap(NULL, page, PROT_READ, MAP_PRIVATE, fd, 0);
			assert(file != MAP_FAILED);
			unsigned char resident;
			assert(mincore((void *)file, page, &resident) == 0);
			assert((resident & 1) == warm);
			struct rusage before = usage(RUSAGE_THREAD);
			(void)file[0];
			struct rusage after = usage(RUSAGE_THREAD);
			printf("file cached %d minor %ld major %ld\n", warm, after.ru_minflt - before.ru_minflt, after.ru_majflt - before.ru_majflt);
			assert(after.ru_majflt - before.ru_majflt == !warm);
			if (warm)
				assert(after.ru_minflt > before.ru_minflt);
			assert(munmap((void *)file, page) == 0);
		}
		close(fd);
	}
	puts("RUSAGE_FAULT_PASS");
}
