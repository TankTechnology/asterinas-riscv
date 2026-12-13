// SPDX-License-Identifier: MPL-2.0

// Isolated guest only. Tests mount options and independent page pools.
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <unistd.h>

#define A "/tmp/pool-a"
#define B "/tmp/pool-b"
#define PG 4096

static void pages(const char *path, size_t total, size_t free_pages)
{
	struct statvfs st;
	assert(statvfs(path, &st) == 0);
	assert(st.f_frsize == PG && st.f_blocks == total);
	assert(st.f_bfree == free_pages && st.f_bavail == free_pages);
}

int main(void)
{
	assert(unshare(CLONE_NEWNS) == 0);
	assert(mkdir(A, 0700) == 0);
	assert(mkdir(B, 0700) == 0);
	assert(mount("none", A, "tmpfs", 0, "size=bad") == -1);
	assert(errno == EINVAL);
	assert(mount("none", A, "tmpfs", 0, "mode=0711,size=4097") == 0);
	assert(mount("none", B, "tmpfs", 0, "nr_blocks=1") == 0);
	struct stat st;
	assert(stat(A, &st) == 0 && (st.st_mode & 07777) == 0711);
	pages(A, 2, 2);
	pages(B, 1, 1);
	int a = open(A "/data", O_CREAT | O_RDWR | O_EXCL, 0600);
	int b = open(B "/data", O_CREAT | O_RDWR | O_EXCL, 0600);
	assert(a >= 0 && b >= 0);
	assert(ftruncate(a, 1LL << 32) == 0);
	assert(pwrite(a, "x", 1, (1LL << 32) - 1) == 1);
	assert(lseek(a, 0, SEEK_DATA) == (1LL << 32) - PG);
	assert(lseek(a, (1LL << 32) - PG, SEEK_HOLE) == (1LL << 32));
	assert(lseek(a, 1LL << 32, SEEK_DATA) == -1 && errno == ENXIO);
	assert(lseek(a, 0, SEEK_CUR) == (1LL << 32));
	pages(A, 2, 1);
	assert(fallocate(a, FALLOC_FL_KEEP_SIZE, 0, 2 * PG) == -1 && errno == ENOSPC);
	pages(A, 2, 1);
	assert(pwrite(a, "a", 1, 1) == 1);
	assert(pwrite(a, "b", 1, PG) == -1 && errno == ENOSPC);
	pages(A, 2, 0);
	pages(B, 1, 1);
	assert(write(b, "z", 1) == 1);
	pages(B, 1, 0);
	puts("TMPFS_POOLS_PASS");
	char *p = mmap(NULL, PG, PROT_READ | PROT_WRITE, MAP_SHARED, b, 0);
	assert(p != MAP_FAILED && p[0] == 'z');
	assert(unlink(B "/data") == 0 && close(b) == 0);
	pages(B, 1, 0);
	assert(munmap(p, PG) == 0);
	pages(B, 1, 1);
	assert(ftruncate(a, 1) == 0);
	assert(ftruncate(a, PG) == 0);
	char value = 'x';
	assert(pread(a, &value, 1, 1) == 1 && value == 0);
	pages(A, 2, 1);
	assert(unlink(A "/data") == 0 && close(a) == 0);
	pages(A, 2, 2);
	assert(umount(A) == 0 && umount(B) == 0);
	assert(rmdir(A) == 0 && rmdir(B) == 0);
	puts("TMPFS_POOL_LIFETIME_PASS");
	return 0;
}
