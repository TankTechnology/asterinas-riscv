// SPDX-License-Identifier: MPL-2.0
// Run as root in a disposable guest. Backing files are private to this test.
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/fs.h>
#include <linux/loop.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <unistd.h>

static uint64_t size(int fd)
{
	uint64_t n;
	assert(!ioctl(fd, BLKGETSIZE64, &n));
	return n;
}

static void cycle(int control, int round)
{
	char path[64], file[] = "/tmp/loop.XXXXXX";
	int backing = mkstemp(file);
	assert(backing >= 0 && !unlink(file));
	assert(!ftruncate(backing, 8192));
	int id = ioctl(control, LOOP_CTL_GET_FREE);
	assert(id >= 0);
	snprintf(path, sizeof(path), "/dev/loop%d", id);
	int fd = open(path, O_RDWR);
	assert(fd >= 0);
	struct loop_config config = { .fd = backing, .block_size = 512 };
	config.info.lo_offset = 512;
	config.info.lo_sizelimit = 4096;
	assert(!ioctl(fd, LOOP_CONFIGURE, &config));
	assert(ioctl(fd, LOOP_SET_FD, backing) < 0 && errno == EBUSY);
	struct loop_info64 info;
	assert(!ioctl(fd, LOOP_GET_STATUS64, &info));
	assert(info.lo_offset == 512 && info.lo_sizelimit == 4096);
	assert(size(fd) == 4096);
	char data[512], readback[512];
	memset(data, round, sizeof(data));
	assert(!fcntl(backing, F_SETFL, O_APPEND));
	assert(pwrite(fd, data, sizeof(data), 512) == sizeof(data));
	assert(!fsync(fd));
	assert(pread(backing, readback, sizeof(data), 1024) == sizeof(data));
	assert(!memcmp(data, readback, sizeof(data)));
	assert(pread(fd, readback, sizeof(data), 4096) == 0);
	info.lo_sizelimit = 0;
	assert(!ioctl(fd, LOOP_SET_STATUS64, &info));
	assert(!fcntl(backing, F_SETFL, 0));
	assert(!ftruncate(backing, 16384));
	assert(!ioctl(fd, LOOP_SET_CAPACITY) && size(fd) == 15872);
	int second = open(path, O_RDONLY);
	assert(second >= 0 && !ioctl(fd, LOOP_CLR_FD));
	assert(!ioctl(second, LOOP_GET_STATUS64, &info));
	assert(info.lo_flags & LO_FLAGS_AUTOCLEAR);
	assert(!close(fd));
	assert(pread(second, readback, sizeof(data), 512) == sizeof(data));
	assert(!memcmp(data, readback, sizeof(data)));
	assert(!close(second));
	fd = open(path, O_RDWR);
	assert(fd >= 0 && ioctl(fd, LOOP_GET_STATUS64, &info) < 0 && errno == ENXIO);
	config.info.lo_flags = LO_FLAGS_READ_ONLY;
	assert(!ioctl(fd, LOOP_CONFIGURE, &config));
	int ro = 0;
	assert(!ioctl(fd, BLKROGET, &ro) && ro);
	assert(pwrite(fd, data, sizeof(data), 0) < 0 && errno == EROFS);
	assert(!ioctl(fd, LOOP_CLR_FD));
	assert(ioctl(fd, LOOP_SET_FD, fd) < 0);
	assert(!close(fd) && !close(backing));
	assert(ioctl(control, LOOP_CTL_GET_FREE) == id);
	printf("LOOP_CYCLE_PASS round=%d\n", round);
}

// Optional disposable ext2 image supplied by the isolated guest launcher.
static void mount_cycle(int control, const char *image)
{
	int backing = open(image, O_RDWR);
	int id = ioctl(control, LOOP_CTL_GET_FREE);
	assert(id >= 0 && backing >= 0);
	char path[64], dir[] = "/tmp/loop-mount.XXXXXX", name[128];
	assert(mkdtemp(dir));
	snprintf(path, sizeof(path), "/dev/loop%d", id);
	snprintf(name, sizeof(name), "%s/verify", dir);
	for (int i = 1; i <= 3; i++) {
		int fd = open(path, O_RDWR);
		assert(fd >= 0 && !ioctl(fd, LOOP_SET_FD, backing));
		assert(!mount(path, dir, "ext2", MS_NODEV | MS_NOSUID, NULL));
		assert(!ioctl(fd, LOOP_CLR_FD));
		assert(ioctl(fd, LOOP_SET_FD, backing) < 0 && errno == EBUSY);
		assert(!close(fd));
		int file = open(name, O_CREAT | O_RDWR, 0600);
		int last = -1;
		assert(file >= 0);
		if (i > 1) {
			assert(pread(file, &last, sizeof(last), 0) == sizeof(last));
			assert(last == i - 1);
		}
		assert(pwrite(file, &i, sizeof(i), 0) == sizeof(i));
		assert(!fsync(file) && !close(file));
		assert(!umount(dir));
		for (int j = 0; j < 50 && ioctl(control, LOOP_CTL_GET_FREE) != id; j++)
			usleep(10000);
		assert(ioctl(control, LOOP_CTL_GET_FREE) == id);
		printf("LOOP_MOUNT_PASS round=%d\n", i);
	}
	assert(!close(backing) && !rmdir(dir));
}

int main(int argc, char **argv)
{
	int control = open("/dev/loop-control", O_RDWR);
	assert(control >= 0);
	for (int i = 1; i <= 3; ++i)
		cycle(control, i);
	if (argc == 2)
		mount_cycle(control, argv[1]);
	assert(!close(control));
	puts("LOOP_REGRESSION_PASS");
}
