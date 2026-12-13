// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <linux/futex.h>
#include <stdatomic.h>
#include <sys/syscall.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ipc.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/shm.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(x)                                                        \
	do {                                                            \
		if (!(x)) {                                             \
			fprintf(stderr, "line=%d failed=%s errno=%d\n", \
				__LINE__, #x, errno);                   \
			exit(1);                                        \
		}                                                       \
	} while (0)
#define ERROR(x, e)                               \
	do {                                      \
		errno = 0;                        \
		CHECK((x) == -1 && errno == (e)); \
	} while (0)
static size_t page;
static const char *executable;
static int create(size_t bytes)
{
	int id = shmget(IPC_PRIVATE, bytes, 0600);
	CHECK(id >= 0);
	return id;
}
static char *attach(int id)
{
	char *p = shmat(id, NULL, 0);
	CHECK(p != (void *)-1);
	return p;
}
static struct shmid_ds status(int id)
{
	struct shmid_ds ds;
	CHECK(shmctl(id, IPC_STAT, &ds) == 0);
	return ds;
}
static void reap(pid_t pid)
{
	int st;
	CHECK(waitpid(pid, &st, 0) == pid);
	CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0);
}
static void byte_write(int fd)
{
	CHECK(write(fd, "x", 1) == 1);
}
static void byte_read(int fd)
{
	char c;
	CHECK(read(fd, &c, 1) == 1);
}

static void basic(void)
{
	int id = create(page + 17);
	struct shmid_ds ds = status(id);
	CHECK(ds.shm_segsz == page + 17 && ds.shm_nattch == 0 &&
	      ds.shm_cpid == getpid());
	char *a = attach(id), *b = attach(id);
	CHECK(a != b);
	CHECK(a[0] == 0 && a[page + 16] == 0);
	a[page + 16] = 71;
	CHECK(b[page + 16] == 71);
	ds = status(id);
	CHECK(ds.shm_nattch == 2 && ds.shm_lpid == getpid() &&
	      ds.shm_atime > 0);
	CHECK(shmdt(a) == 0);
	CHECK(status(id).shm_nattch == 1);
	CHECK(shmdt(b) == 0);
	ds = status(id);
	CHECK(ds.shm_nattch == 0 && ds.shm_dtime > 0);
	CHECK(shmctl(id, IPC_RMID, NULL) == 0);
	ERROR(shmctl(id, IPC_STAT, &ds), EINVAL);
}
static void keys(void)
{
	key_t k = 0x123456;
	int a = shmget(k, page, IPC_CREAT | IPC_EXCL | 0600);
	CHECK(a >= 0);
	int b = shmget(k + 4096, page, IPC_CREAT | IPC_EXCL | 0600);
	CHECK(b >= 0 && b != a);
	CHECK(shmget(k, 0, 0) == a);
	CHECK(shmget(k, 0, SHM_HUGETLB) == a);
	CHECK(shmget(k + 4096, 0, 0) == b);
	ERROR(shmget(k, page, IPC_CREAT | IPC_EXCL), EEXIST);
	ERROR(shmget(k, page + 1, 0), EINVAL);
	ERROR(shmget(k + 1, page, 0), ENOENT);
	CHECK(shmctl(a, IPC_RMID, NULL) == 0);
	CHECK(shmctl(b, IPC_RMID, NULL) == 0);
}
static void deferred(void)
{
	key_t k = 0x123456;
	int a = shmget(k, page, IPC_CREAT | 0600);
	CHECK(a >= 0);
	char *p = attach(a);
	p[0] = 33;
	CHECK(shmctl(a, IPC_RMID, NULL) == 0);
	struct shmid_ds ds = status(a);
	CHECK((ds.shm_perm.mode & SHM_DEST) != 0 &&
	      ds.shm_perm.__key == IPC_PRIVATE);
	char *q = attach(a);
	CHECK(q[0] == 33);
	int b = shmget(k, page, IPC_CREAT | IPC_EXCL | 0600);
	CHECK(b >= 0 && b != a);
	CHECK(shmctl(b, IPC_RMID, NULL) == 0);
	CHECK(shmdt(p) == 0);
	CHECK(status(a).shm_nattch == 1);
	CHECK(shmdt(q) == 0);
	ERROR(shmctl(a, IPC_STAT, &ds), EINVAL);
}
static void invalid(void)
{
	ERROR(shmget(IPC_PRIVATE, 0, 0600), EINVAL);
	ERROR(shmget(IPC_PRIVATE, SIZE_MAX, 0600), EINVAL);
	struct shmid_ds ds;
	ERROR(shmctl(-1, IPC_STAT, &ds), EINVAL);
	CHECK(shmat(-1, NULL, 0) == (void *)-1 && errno == EINVAL);
	ERROR(shmdt((void *)1), EINVAL);
	ERROR(shmdt((void *)(page * 4096)), EINVAL);
	int id = create(page);
	ERROR(shmctl(id, 99, &ds), EINVAL);
	ERROR(shmctl(id, IPC_STAT, (void *)1), EFAULT);
	ERROR(shmctl(id, IPC_SET, (void *)1), EFAULT);
	CHECK(shmat(id, NULL, SHM_REMAP) == (void *)-1 && errno == EINVAL);
	CHECK(shmctl(id, IPC_RMID, NULL) == 0);
}
static void read_only(void)
{
	int id = create(page);
	char *a = attach(id);
	a[0] = 39;
	char *ro = shmat(id, NULL, SHM_RDONLY);
	CHECK(ro != (void *)-1 && ro[0] == 39);
	ERROR(mprotect(ro, page, PROT_READ | PROT_WRITE), EACCES);
	CHECK(mprotect(a, page, PROT_READ) == 0);
	CHECK(mprotect(a, page, PROT_READ | PROT_WRITE) == 0);
	CHECK(shmdt(ro) == 0);
	CHECK(shmdt(a) == 0);
	CHECK(shmctl(id, IPC_RMID, NULL) == 0);
}
static void fixed(void)
{
	int id = create(page);
	char *reserve = mmap(NULL, 3 * page, PROT_READ | PROT_WRITE,
			     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	CHECK(reserve != MAP_FAILED);
	reserve[page] = 19;
	CHECK(shmat(id, reserve + page, 0) == (void *)-1 && errno == EINVAL);
	CHECK(reserve[page] == 19);
	CHECK(status(id).shm_nattch == 0);
	CHECK(shmat(id, reserve + page + 1, 0) == (void *)-1 &&
	      errno == EINVAL);
	CHECK(shmat(id, reserve + page + 1, SHM_RND | SHM_REMAP) ==
	      reserve + page);
	reserve[page] = 27;
	char *a = attach(id);
	CHECK(a[0] == 27);
	CHECK(shmdt(reserve + page) == 0);
	CHECK(munmap(reserve, 3 * page) == 0);
	CHECK(shmdt(a) == 0);
	CHECK(shmctl(id, IPC_RMID, NULL) == 0);
}
static void fork_lifecycle(void)
{
	int id = create(page);
	char *p = attach(id);
	p[0] = 10;
	int ready[2], done[2];
	CHECK(pipe(ready) == 0 && pipe(done) == 0);
	pid_t child = fork();
	CHECK(child >= 0);
	if (!child) {
		CHECK(p[0] == 10);
		p[0] = 81;
		byte_write(ready[1]);
		byte_read(done[0]);
		_exit(0);
	}
	byte_read(ready[0]);
	CHECK(p[0] == 81);
	CHECK(status(id).shm_nattch == 2);
	byte_write(done[1]);
	reap(child);
	CHECK(status(id).shm_nattch == 1);
	CHECK(status(id).shm_lpid == child);
	CHECK(shmdt(p) == 0);
	CHECK(shmctl(id, IPC_RMID, NULL) == 0);
}
static void exec_lifecycle(void)
{
	int id = create(page);
	char *p = attach(id);
	pid_t child = fork();
	CHECK(child >= 0);
	if (!child) {
		char text[32];
		snprintf(text, sizeof(text), "%d", id);
		execl(executable, executable, "--after-exec", text, NULL);
		_exit(97);
	}
	reap(child);
	CHECK(status(id).shm_nattch == 1);
	CHECK(shmdt(p) == 0);
	CHECK(shmctl(id, IPC_RMID, NULL) == 0);
}
static void partial(void)
{
	int id = create(3 * page);
	char *p = attach(id);
	p[0] = 1;
	p[2 * page] = 3;
	CHECK(munmap(p + page, page) == 0);
	CHECK(status(id).shm_nattch == 2);
	char *hole = mmap(p + page, page, PROT_READ | PROT_WRITE,
			  MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
	CHECK(hole == p + page);
	hole[0] = 77;
	CHECK(shmdt(p) == 0);
	CHECK(hole[0] == 77);
	unsigned char v;
	ERROR(mincore(p, page, &v), ENOMEM);
	ERROR(mincore(p + 2 * page, page, &v), ENOMEM);
	CHECK(status(id).shm_nattch == 0);
	CHECK(munmap(hole, page) == 0);
	CHECK(shmctl(id, IPC_RMID, NULL) == 0);
}
static void protect_split(void)
{
	int id = create(3 * page);
	char *p = attach(id);
	CHECK(mprotect(p + page, page, PROT_READ) == 0);
	CHECK(status(id).shm_nattch == 3);
	CHECK(shmdt(p) == 0);
	CHECK(status(id).shm_nattch == 0);
	CHECK(shmctl(id, IPC_RMID, NULL) == 0);
}
static void moved(void)
{
	int id = create(page);
	char *p = attach(id);
	p[0] = 67;
	char *target =
		mmap(NULL, page, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	CHECK(target != MAP_FAILED);
	char *q = mremap(p, page, page, MREMAP_MAYMOVE | MREMAP_FIXED, target);
	CHECK(q == target && q[0] == 67);
	CHECK(status(id).shm_nattch == 1);
	CHECK(shmdt(q) == 0);
	CHECK(status(id).shm_nattch == 0);
	CHECK(shmctl(id, IPC_RMID, NULL) == 0);
}
static void permissions(void)
{
	int id = create(page);
	struct shmid_ds ds = status(id);
	ds.shm_perm.mode = 0640;
	CHECK(shmctl(id, IPC_SET, &ds) == 0);
	CHECK((status(id).shm_perm.mode & 0777) == 0640);
	pid_t child = fork();
	CHECK(child >= 0);
	if (!child) {
		CHECK(setgroups(0, NULL) == 0 && setgid(1001) == 0 &&
		      setuid(1001) == 0);
		CHECK(shmat(id, NULL, 0) == (void *)-1 && errno == EACCES);
		ERROR(shmctl(id, IPC_STAT, &ds), EACCES);
		ERROR(shmctl(id, IPC_SET, &ds), EPERM);
		ERROR(shmctl(id, IPC_RMID, NULL), EPERM);
		CHECK(shmctl(id & 32767, SHM_STAT_ANY, &ds) == id);
		_exit(0);
	}
	reap(child);
	CHECK(shmctl(id, IPC_RMID, NULL) == 0);
}
static void namespace_isolation(void)
{
	key_t k = 0x7777;
	int id = shmget(k, page, IPC_CREAT | 0600);
	CHECK(id >= 0);
	char *p = attach(id);
	p[0] = 56;
	CHECK(shmctl(id, IPC_RMID, NULL) == 0);
	CHECK(unshare(CLONE_NEWIPC) == 0);
	ERROR(shmget(k, 0, 0), ENOENT);
	int other = shmget(k, page, IPC_CREAT | 0600);
	CHECK(other >= 0);
	char *q = attach(other);
	CHECK(q[0] == 0 && p[0] == 56);
	CHECK(shmdt(p) == 0);
	CHECK(shmdt(q) == 0);
	CHECK(shmctl(other, IPC_RMID, NULL) == 0);
}
static void information(void)
{
	struct shminfo limits;
	CHECK(shmctl(0, IPC_INFO, (void *)&limits) >= 0);
	CHECK(limits.shmmin == 1 && limits.shmmni >= 16);
	int id = create(3 * page);
	char *p = attach(id);
	p[0] = 1;
	p[2 * page] = 3;
	struct shm_info info;
	CHECK(shmctl(0, SHM_INFO, (void *)&info) >= 0);
	CHECK(info.used_ids == 1 && info.shm_tot == 3 && info.shm_rss == 2 &&
	      info.shm_swp == 0);
	struct shmid_ds ds;
	CHECK(shmctl(id & 32767, SHM_STAT, &ds) == id && ds.shm_nattch == 1);
	FILE *f = fopen("/proc/sysvipc/shm", "r");
	CHECK(f);
	char buf[2048];
	size_t n = fread(buf, 1, sizeof(buf) - 1, f);
	buf[n] = 0;
	CHECK(fclose(f) == 0);
	CHECK(strstr(buf, "shmid") && strstr(buf, "rss"));
	f = fopen("/proc/self/maps", "r");
	CHECK(f);
	int found = 0;
	while (fgets(buf, sizeof(buf), f))
		if (strstr(buf, "/SYSV00000000"))
			found = 1;
	CHECK(fclose(f) == 0 && found);
	CHECK(shmdt(p) == 0);
	CHECK(shmctl(id, IPC_RMID, NULL) == 0);
}
static void *worker(void *arg)
{
	unsigned value = (uintptr_t)arg;
	for (int i = 0; i < 32; i++) {
		int id = create(page);
		char *p = attach(id);
		p[0] = (char)value;
		CHECK(shmctl(id, IPC_RMID, NULL) == 0);
		char *q = attach(id);
		CHECK(q[0] == (char)value);
		CHECK(shmdt(p) == 0 && shmdt(q) == 0);
		struct shmid_ds ds;
		ERROR(shmctl(id, IPC_STAT, &ds), EINVAL);
	}
	return NULL;
}
static void concurrent(void)
{
	pthread_t threads[4];
	for (int i = 0; i < 4; i++)
		CHECK(pthread_create(&threads[i], NULL, worker,
				     (void *)(uintptr_t)(i + 1)) == 0);
	for (int i = 0; i < 4; i++)
		CHECK(pthread_join(threads[i], NULL) == 0);
	struct shm_info info;
	CHECK(shmctl(0, SHM_INFO, (void *)&info) >= 0 && info.used_ids == 0);
}
static void locked_quota(void)
{
	struct rlimit limit = { page, page };
	CHECK(setrlimit(RLIMIT_MEMLOCK, &limit) == 0);
	CHECK(setgroups(0, NULL) == 0 && setgid(1002) == 0 &&
	      setuid(1002) == 0);
	int first = create(page), second = create(page);
	char *p = attach(first);
	p[0] = 42;
	CHECK(shmctl(first, SHM_LOCK, NULL) == 0);
	CHECK(shmctl(first, SHM_LOCK, NULL) == 0);
	CHECK((status(first).shm_perm.mode & SHM_LOCKED) != 0);
	ERROR(shmctl(second, SHM_LOCK, NULL), ENOMEM);
	CHECK(shmctl(first, IPC_RMID, NULL) == 0);
	ERROR(shmctl(second, SHM_LOCK, NULL), ENOMEM);
	CHECK(p[0] == 42 && shmdt(p) == 0);
	CHECK(shmctl(second, SHM_LOCK, NULL) == 0);
	limit.rlim_cur = 0;
	CHECK(setrlimit(RLIMIT_MEMLOCK, &limit) == 0);
	ERROR(shmctl(second, SHM_LOCK, NULL), EPERM);
	CHECK(shmctl(second, SHM_UNLOCK, NULL) == 0);
	CHECK((status(second).shm_perm.mode & SHM_LOCKED) == 0);
	ERROR(shmctl(second, SHM_LOCK, NULL), EPERM);
	CHECK(shmctl(second, IPC_RMID, NULL) == 0);
}

static void namespace_limits(void)
{
	FILE *f = fopen("/proc/sys/kernel/shmmax", "w");
	CHECK(f);
	CHECK(fprintf(f, "%zu\n", page) > 0 && fclose(f) == 0);
	ERROR(shmget(IPC_PRIVATE, page + 1, 0600), EINVAL);
	int id = create(page);
	CHECK(shmctl(id, IPC_RMID, NULL) == 0);
	f = fopen("/proc/sys/kernel/shmmni", "w");
	CHECK(f);
	CHECK(fputs("1\n", f) >= 0 && fclose(f) == 0);
	id = create(page);
	ERROR(shmget(IPC_PRIVATE, page, 0600), ENOSPC);
	CHECK(shmctl(id, IPC_RMID, NULL) == 0);
	CHECK(unshare(CLONE_NEWIPC) == 0);
	struct shminfo info;
	CHECK(shmctl(0, IPC_INFO, (void *)&info) >= 0 && info.shmmax > page &&
	      info.shmmni > 1);
}

static void restore_id(void)
{
	int fd = open("/proc/sys/kernel/shm_next_id", O_RDWR);
	CHECK(fd >= 0);
	CHECK(pwrite(fd, "32780", 5, 0) == 5);
	ERROR(shmget(IPC_PRIVATE, 0, 0600), EINVAL);
	int first = create(page);
	CHECK(first == 32780);
	CHECK(pwrite(fd, "12", 2, 0) == 2);
	int second = create(page);
	CHECK(second == 13);
	char buf[8];
	CHECK(pread(fd, buf, sizeof(buf), 0) == 3 && !memcmp(buf, "-1\n", 3));
	CHECK(unshare(CLONE_NEWIPC) == 0);
	CHECK(pwrite(fd, "99", 2, 0) == 2);
	int fresh = open("/proc/sys/kernel/shm_next_id", O_RDONLY);
	CHECK(fresh >= 0);
	CHECK(read(fresh, buf, sizeof(buf)) == 3 && !memcmp(buf, "-1\n", 3));
	CHECK(pread(fd, buf, sizeof(buf), 0) == 3 && !memcmp(buf, "99\n", 3));
	CHECK(close(fresh) == 0 && close(fd) == 0);
}

static void restore_permissions(void)
{
	const char *path = "/proc/sys/kernel/shm_next_id";
	int fd = open(path, O_RDWR);
	CHECK(fd >= 0);
	pid_t child = fork();
	CHECK(child >= 0);
	if (!child) {
		CHECK(setgroups(0, NULL) == 0 && setgid(1001) == 0 &&
		      setuid(1001) == 0);
		ERROR(open(path, O_WRONLY), EACCES);
		ERROR(pwrite(fd, "123", 3, 0), EPERM);
		_exit(0);
	}
	reap(child);
	char buf[8];
	CHECK(pread(fd, buf, sizeof(buf), 0) == 3 && !memcmp(buf, "-1\n", 3));
	CHECK(close(fd) == 0);
}

static int racing_id;
static void *same_segment_worker(void *argument)
{
	for (int n = 0; n < 64; n++) {
		char *p = attach(racing_id);
		CHECK(p[0] == 57);
		if ((uintptr_t)argument == 0)
			CHECK(shmctl(racing_id, IPC_RMID, NULL) == 0);
		CHECK(shmdt(p) == 0);
	}
	return NULL;
}
static void remove_attach_race(void)
{
	racing_id = create(page);
	char *p = attach(racing_id);
	p[0] = 57;
	pthread_t threads[4];
	for (int i = 0; i < 4; i++)
		CHECK(pthread_create(&threads[i], NULL, same_segment_worker,
				     (void *)(uintptr_t)i) == 0);
	for (int i = 0; i < 4; i++)
		CHECK(pthread_join(threads[i], NULL) == 0);
	CHECK(status(racing_id).shm_nattch == 1);
	CHECK(shmdt(p) == 0);
	struct shmid_ds ds;
	ERROR(shmctl(racing_id, IPC_STAT, &ds), EINVAL);
}
static void shared_futex(void)
{
	int id = create(page);
	_Atomic int *p = (_Atomic int *)attach(id);
	int ready[2];
	CHECK(pipe(ready) == 0);
	pid_t child = fork();
	CHECK(child >= 0);
	if (!child) {
		CHECK(shmdt((void *)p) == 0);
		CHECK(mmap((void *)p, page, PROT_NONE,
			   MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1,
			   0) == (void *)p);
		_Atomic int *q = (_Atomic int *)attach(id);
		CHECK(q != p);
		byte_write(ready[1]);
		struct timespec timeout = { 2, 0 };
		while (!atomic_load(q)) {
			int ret = syscall(SYS_futex, q, FUTEX_WAIT, 0, &timeout,
					  NULL, 0);
			CHECK(ret == 0 || (ret == -1 && (errno == EAGAIN ||
							 errno == EINTR)));
		}
		CHECK(atomic_load(q) == 1);
		CHECK(shmdt((void *)q) == 0);
		_exit(0);
	}
	byte_read(ready[0]);
	// Require an actual queued wake, rather than allowing a pre-wait store to
	// turn this into a test of shared bytes only.
	int woke = 0;
	for (int n = 0; n < 1000 && !woke; n++) {
		woke = syscall(SYS_futex, p, FUTEX_WAKE, 1, NULL, NULL, 0);
		CHECK(woke >= 0);
		if (!woke)
			usleep(1000);
	}
	CHECK(woke == 1);
	atomic_store(p, 1);
	CHECK(syscall(SYS_futex, p, FUTEX_WAKE, 1, NULL, NULL, 0) >= 0);
	reap(child);
	CHECK(shmdt((void *)p) == 0);
	CHECK(shmctl(id, IPC_RMID, NULL) == 0);
}
static void stale_ids(void)
{
	int first = create(page);
	CHECK(shmctl(first, IPC_RMID, NULL) == 0);
	int last = -1;
	for (int n = 0; n < 4096; n++) {
		last = create(page);
		if (n < 4095)
			CHECK(shmctl(last, IPC_RMID, NULL) == 0);
	}
	CHECK(last != first);
	struct shmid_ds ds;
	CHECK(shmctl(last, SHM_STAT_ANY, &ds) == last);
	ERROR(shmctl(first, IPC_STAT, &ds), EINVAL);
	CHECK(shmctl(last, IPC_RMID, NULL) == 0);
}

int main(int argc, char **argv)
{
	page = sysconf(_SC_PAGESIZE);
	executable = argv[0];
	setvbuf(stdout, NULL, _IONBF, 0);
	if (argc == 3 && !strcmp(argv[1], "--after-exec")) {
		int id = atoi(argv[2]);
		CHECK(status(id).shm_nattch == 1);
		return 0;
	}
	if (argc == 2 && !strcmp(argv[1], "--stale-ids")) {
		CHECK(unshare(CLONE_NEWIPC) == 0);
		stale_ids();
		puts("SYSV_SHM_STALE_ID_PASS");
		return 0;
	}
	void (*tests[])(void) = { basic,
				  keys,
				  deferred,
				  invalid,
				  read_only,
				  fixed,
				  fork_lifecycle,
				  exec_lifecycle,
				  partial,
				  protect_split,
				  moved,
				  permissions,
				  namespace_isolation,
				  information,
				  concurrent,
				  locked_quota,
				  namespace_limits,
				  restore_id,
				  restore_permissions,
				  remove_attach_race,
				  shared_futex };
	const char *names[] = { "basic",
				"keys",
				"deferred",
				"invalid",
				"read_only",
				"fixed",
				"fork",
				"exec",
				"partial",
				"protect_split",
				"moved",
				"permissions",
				"namespace",
				"information",
				"concurrent",
				"locked_quota",
				"namespace_limits",
				"restore_id",
				"restore_permissions",
				"remove_attach_race",
				"shared_futex" };
	int passed = 0;
	for (size_t i = 0; i < sizeof(tests) / sizeof(tests[0]); i++) {
		pid_t pid = fork();
		CHECK(pid >= 0);
		if (!pid) {
			alarm(20);
			CHECK(unshare(CLONE_NEWIPC) == 0);
			tests[i]();
			_exit(0);
		}
		int st;
		CHECK(waitpid(pid, &st, 0) == pid);
		int ok = WIFEXITED(st) && WEXITSTATUS(st) == 0;
		passed += ok;
		printf("SYSV_SHM_CASE index=%zu name=%s status=%d passed=%d\n",
		       i, names[i], st, ok);
	}
	printf("SYSV_SHM_COMPLETE passed=%d total=%zu\n", passed,
	       sizeof(tests) / sizeof(tests[0]));
	return passed == (int)(sizeof(tests) / sizeof(tests[0])) ? 0 : 1;
}
