// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/sendfile.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/sysmacros.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(x)                                                      \
	do {                                                          \
		if (!(x)) {                                           \
			dprintf(2, "io_stats line %d: %s errno=%d\n", \
				__LINE__, #x, errno);                 \
			_exit(1);                                     \
		}                                                     \
	} while (0)

struct counters {
	unsigned long long r, w, nr, nw, disk_r, disk_w, cancelled;
};
struct state {
	atomic_int step, tid;
};
static struct state *shared;
static int linux_mode, ram_mode;

static void wait_step(int state)
{
	for (int i = 0; i < 5000; i++) {
		if (atomic_load(&shared->step) == state)
			return;
		usleep(500);
	}
	CHECK(0 && "synchronization timeout");
}
static void signal_step(int state)
{
	atomic_store(&shared->step, state);
}

static int open_io(pid_t pid, pid_t tid)
{
	char path[120];
	if (tid)
		snprintf(path, sizeof(path), "/proc/%d/task/%d/io", pid, tid);
	else
		snprintf(path, sizeof(path), "/proc/%d/io", pid);
	return open(path, O_RDONLY | O_CLOEXEC);
}

static struct counters sample(int fd)
{
	char data[512];
	ssize_t n = pread(fd, data, sizeof(data) - 1, 0);
	CHECK(n > 0);
	data[n] = 0;
	struct counters v;
	CHECK(sscanf(data,
		     "rchar: %llu\nwchar: %llu\nsyscr: %llu\nsyscw: %llu\nread_bytes: %llu\nwrite_bytes: %llu\ncancelled_write_bytes: %llu",
		     &v.r, &v.w, &v.nr, &v.nw, &v.disk_r, &v.disk_w,
		     &v.cancelled) == 7);
	return v;
}
static void describe(const char *label, struct counters a, struct counters b)
{
	printf("IO_DELTA %s r=%llu w=%llu nr=%llu nw=%llu disk_r=%llu disk_w=%llu\n",
	       label, b.r - a.r, b.w - a.w, b.nr - a.nr, b.nw - a.nw,
	       b.disk_r - a.disk_r, b.disk_w - a.disk_w);
}
static void check_delta(struct counters a, struct counters b, int n)
{
	const unsigned long long r = n == 2 ? 39 : n == 6 ? 10 : 0;
	const unsigned long long w = n == 2 ? 37 : n == 6 ? 10 : 0;
	const unsigned long long calls = n == 2 ? 6 : n == 6 ? 2 : 0;
	CHECK(b.r - a.r == r && b.w - a.w == w && b.nr - a.nr == calls &&
	      b.nw - a.nw == calls);
}

static unsigned long long vmstat(const char *field)
{
	FILE *f = fopen("/proc/vmstat", "r");
	CHECK(f);
	char line[160], key[80];
	unsigned long long count;
	while (fgets(line, sizeof(line), f)) {
		if (sscanf(line, "%79s %llu", key, &count) == 2 &&
		    !strcmp(field, key)) {
			fclose(f);
			return count;
		}
	}
	CHECK(0 && "vmstat key missing");
	return 0;
}

static void check_faults(void)
{
	// Consecutive writes can fault in eight pages at once. A stride of 16
	// leaves the preceding page untouched, forcing independent faults.
	const size_t length = 128 * 16 * 4096;
	volatile char *pages = mmap(NULL, length, PROT_READ | PROT_WRITE,
				    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	CHECK(pages != MAP_FAILED);
	// A large Linux mapping can otherwise be backed by 2 MiB pages.
	if (linux_mode)
		CHECK(madvise((void *)pages, length, MADV_NOHUGEPAGE) == 0);
	unsigned long long before = vmstat("pgfault");
	for (size_t i = 0; i < 128; i++)
		pages[i * 16 * 4096] = 1;
	unsigned long long after = vmstat("pgfault");
	CHECK(after >= before + 128 &&
	      vmstat("pgmajfault") <= vmstat("pgfault"));
	CHECK(munmap((void *)pages, length) == 0);
	pages = mmap(NULL, 128 * 4096, PROT_READ | PROT_WRITE,
		     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	CHECK(pages != MAP_FAILED);
	if (linux_mode)
		CHECK(madvise((void *)pages, 128 * 4096, MADV_NOHUGEPAGE) == 0);
	before = vmstat("pgfault");
	for (size_t i = 0; i < 128; i++)
		pages[i * 4096] = 1;
	after = vmstat("pgfault");
	CHECK(after >= before + 16);
	CHECK(munmap((void *)pages, 128 * 4096) == 0);
	printf("IO_FAULTS_PASS strided=128 sequential=128 events=%llu\n",
	       after - before);
}

// Only on a fresh, unmounted, explicitly configured Asterinas test RAM disk.
// Check the device identity and require a zero first block before writing it back.
static void check_ram(void)
{
	char line[2048];
	FILE *f = fopen("/proc/cmdline", "r");
	CHECK(f && fgets(line, sizeof(line), f));
	fclose(f);
	CHECK(strstr(line, "asterinas.ramdisk_kib=8192") &&
	      !strstr(line, "mmc_write_partition"));
	f = fopen("/proc/mounts", "r");
	CHECK(f);
	while (fgets(line, sizeof(line), f))
		CHECK(!strstr(line, "/dev/ram0") &&
		      !strstr(line, "/dev/mmcblk"));
	fclose(f);
	int fd = open("/dev/ram0", O_RDWR | O_NOFOLLOW | O_CLOEXEC);
	struct stat st;
	CHECK(fd >= 0 && !fstat(fd, &st) && S_ISBLK(st.st_mode) &&
	      major(st.st_rdev) == 1 && minor(st.st_rdev) == 0);
	int io = open_io(getpid(), syscall(SYS_gettid));
	CHECK(io >= 0);
	static char block[4096] __attribute__((aligned(4096)));
	unsigned long long in = vmstat("pgpgin"), out = vmstat("pgpgout");
	struct counters a = sample(io);
	CHECK(read(fd, block, sizeof(block)) == sizeof(block));
	for (size_t i = 0; i < sizeof(block); i++)
		CHECK(block[i] == 0);
	CHECK(lseek(fd, 0, SEEK_SET) == 0);
	CHECK(write(fd, block, sizeof(block)) == sizeof(block));
	struct counters b = sample(io);
	describe("ram", a, b);
	CHECK(b.disk_r - a.disk_r == 4096 && b.disk_w - a.disk_w == 4096);
	CHECK(vmstat("pgpgin") >= in + 4 && vmstat("pgpgout") >= out + 4);
	close(fd);
	close(io);
	puts("IO_RAM_PASS read=4096 write=4096");
}

static void permissions(pid_t target, int fd)
{
	char byte;
	CHECK(pread(fd, &byte, 1, 0) == 1);
	pid_t reader = fork();
	CHECK(reader >= 0);
	if (!reader) {
		CHECK(!setgid(65534) && !setuid(65534));
		CHECK(pread(fd, &byte, 1, 1) == -1 && errno == EACCES);
		CHECK(open_io(target, 0) == -1 && errno == EACCES);
		_exit(0);
	}
	int status;
	CHECK(waitpid(reader, &status, 0) == reader && WIFEXITED(status) &&
	      WEXITSTATUS(status) == 0);
	puts("IO_ACCESS_PASS denied=2");
}

static void *worker(void *arg)
{
	char buf[16] = "0123456789";
	struct iovec vec[] = { { buf, 3 }, { buf + 3, 5 } };
	int fd = open("/tmp/io-measure", O_RDWR | O_CREAT | O_EXCL, 0600);
	CHECK(fd >= 0 && !unlink("/tmp/io-measure"));
	shared->tid = syscall(SYS_gettid);
	signal_step(1);
	wait_step(2);
	CHECK(write(fd, buf, 10) == 10);
	CHECK(pwrite(fd, buf, 3, 0) == 3);
	CHECK(pwritev(fd, vec, 2, 0) == 8);
	CHECK(syscall(SYS_pwritev2, fd, vec, 2, 0L, 0L, 0L) == 8);
	CHECK(writev(fd, vec, 2) == 8);
	CHECK(pread(fd, buf, 5, 0) == 5);
	CHECK(preadv(fd, vec, 2, 0) == 8);
	CHECK(syscall(SYS_preadv2, fd, vec, 2, 0L, 0L, 0L) == 8);
	CHECK(lseek(fd, 0, SEEK_SET) == 0);
	CHECK(readv(fd, vec, 2) == 8);
	CHECK(read(fd, buf, 16) == 10);
	CHECK(read(fd, buf, 1) == 0);
	CHECK(write(fd, buf, 0) == 0);
	signal_step(3);
	wait_step(4);
	CHECK(read(-1, buf, 1) == -1 && errno == EBADF);
	CHECK(write(-1, buf, 1) == -1 && errno == EBADF);
	CHECK(pread(fd, buf, 5, -1) == -1 && errno == EINVAL);
	CHECK(pwrite(fd, buf, 5, -1) == -1 && errno == EINVAL);
	signal_step(5);
	wait_step(6);
	int out = open("/tmp/io-copy", O_RDWR | O_CREAT | O_EXCL, 0600);
	CHECK(out >= 0 && !unlink("/tmp/io-copy"));
	off_t offset = 0;
	CHECK(sendfile(out, fd, &offset, 6) == 6);
	CHECK(copy_file_range(fd, &offset, out, NULL, 4, 0) == 4);
	signal_step(7);
	wait_step(8);
	int p[2];
	CHECK(pipe(p) == 0);
	CHECK(splice(fd, &offset, p[1], NULL, 3, 0) == 3);
	CHECK(splice(p[0], NULL, out, NULL, 3, 0) == 3);
	close(p[0]);
	close(p[1]);
	close(out);
	close(fd);
	signal_step(9);
	wait_step(10);
	return NULL;
}

int main(int argc, char **argv)
{
	setbuf(stdout, NULL);
	linux_mode = argc == 2 && !strcmp(argv[1], "linux");
	ram_mode = argc == 2 && !strcmp(argv[1], "ram");
	CHECK(linux_mode || ram_mode || argc == 1);
	shared = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
		      MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	CHECK(shared != MAP_FAILED);
	atomic_init(&shared->step, 0);
	atomic_init(&shared->tid, 0);
	alarm(15);
	if (ram_mode)
		check_ram();
	check_faults();
	int me = open_io(getpid(), 0);
	CHECK(me >= 0);
	pid_t child = fork();
	CHECK(child >= 0);
	if (!child) {
		pthread_t t;
		CHECK(!pthread_create(&t, NULL, worker, NULL));
		CHECK(!pthread_join(t, NULL));
		signal_step(11);
		wait_step(12);
		_exit(0);
	}
	wait_step(1);
	int f = open_io(child, 0), m = open_io(child, child),
	    w = open_io(child, shared->tid);
	CHECK(f >= 0 && m >= 0 && w >= 0);
	if (!linux_mode)
		permissions(child, f);
	struct counters all = sample(f), lead = sample(m), t = sample(w);
	for (int n = 2; n <= 10; n += 2) {
		signal_step(n);
		wait_step(n + 1);
		struct counters now = sample(f), main_now = sample(m);
		printf("IO_PHASE %d\n", n);
		describe("process", all, now);
		describe("leader", lead, main_now);
		check_delta(all, now, n);
		check_delta(lead, main_now, 0);
		if (n != 10) {
			struct counters v = sample(w);
			describe("thread", t, v);
			check_delta(t, v, n);
			t = v;
		}
		all = now;
		lead = main_now;
	}
	struct counters parent = sample(me);
	signal_step(12);
	int status;
	CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	      !WEXITSTATUS(status));
	struct counters reaped = sample(me);
	CHECK(reaped.w - parent.w == all.w && reaped.nw - parent.nw == all.nw);
	CHECK(reaped.r - parent.r >= all.r && reaped.nr - parent.nr >= all.nr);
	puts("IO_STATS_PASS phases=5 threads=2 retired=1 reaped=1");
	return 0;
}
