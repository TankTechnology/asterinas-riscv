// SPDX-License-Identifier: MPL-2.0

// PID 1 for the isolated QEMU storage tests. Only a disposable vda is attached.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

static void finish(const char *result)
{
	printf("STORAGE_GATE_%s\n", result);
	fflush(stdout);
	reboot(RB_AUTOBOOT);
	for (;;)
		pause();
}

static void require(int ok, const char *operation)
{
	if (!ok) {
		perror(operation);
		finish("FAIL");
	}
}

static void after_sync_cut(void)
{
	const char data[] = "renamed file survived sync\n";
	const char *dir = "/ext2/asterinas_after_sync_cut";
	require(mkdir(dir, 0700) == 0 && chdir(dir) == 0, "prepare");
	int fd = open("payload.tmp", O_CREAT | O_EXCL | O_WRONLY, 0600);
	require(fd >= 0 && write(fd, data, sizeof(data) - 1) == sizeof(data) - 1,
		"write");
	require(close(fd) == 0 && rename("payload.tmp", "payload") == 0, "publish");
	sync();
	puts("ASTERINAS_EXT2_CUT_READY stage=after_sync");
	fflush(stdout);
	for (;;)
		pause();
}

static int create_payload(const char *path)
{
	const char data[] = "asterinas-durability-cut-v1\n";
	int fd = open(path, O_CREAT | O_EXCL | O_RDWR, 0600);
	require(fd >= 0 && write(fd, data, sizeof(data) - 1) == sizeof(data) - 1,
		"write new payload");
	return fd;
}

static void nested_cut(int retry)
{
	require(mkdir("/ext2/new", 0700) == 0, "first directory");
	require(mkdir("/ext2/new/sub", 0700) == 0, "second directory");
	int fd = create_payload("/ext2/new/sub/payload");
	if (retry) {
		require(fsync(fd) == -1 && errno == EIO, "expected flush failure");
		puts("ASTERINAS_EXT2_RETRY_EIO_OK errno=5");
	}
	require(fsync(fd) == 0 && close(fd) == 0, "sync nested file");
	puts("ASTERINAS_EXT2_CUT_READY stage=nested");
	fflush(stdout);
	for (;;)
		pause();
}

static void check_unlinked(void)
{
	const char *path = "/ext2/unlinked";
	int fd = create_payload(path);
	require(unlink(path) == 0 && fsync(fd) == 0, "sync after unlink");
	require(close(fd) == 0, "close unlinked file");
	sync();
	struct stat st;
	require(stat(path, &st) == -1 && errno == ENOENT, "file reappeared");
}

static void check_aliases(void)
{
	const char *lower = "/exfat/alias.txt";
	const char *upper = "/exfat/ALIAS.TXT";
	struct stat st;

	require(stat(upper, &st) == -1 && errno == ENOENT, "initial miss");
	int fd = open(lower, O_CREAT | O_EXCL | O_WRONLY, 0600);
	require(fd >= 0 && close(fd) == 0, "create");
	require(stat(upper, &st) == 0, "alias after create");
	require(rename(lower, "/exfat/new.txt") == 0, "rename");
	require(stat(upper, &st) == -1 && errno == ENOENT, "old alias after rename");
	require(stat("/exfat/NEW.TXT", &st) == 0, "new alias");
	require(unlink("/exfat/new.txt") == 0, "unlink");
	require(stat("/exfat/NEW.TXT", &st) == -1 && errno == ENOENT,
		"alias after unlink");
}

int main(void)
{
	int console = open("/dev/console", O_RDWR);
	if (console >= 0) {
		dup2(console, STDOUT_FILENO);
		dup2(console, STDERR_FILENO);
	}
	require(mount("proc", "/proc", "proc", 0, NULL) == 0, "proc");
	char cmdline[4096] = { 0 };
	int fd = open("/proc/cmdline", O_RDONLY);
	require(fd >= 0 && read(fd, cmdline, sizeof(cmdline) - 1) > 0, "cmdline");
	close(fd);
	char *arg = strstr(cmdline, "storage_case=");
	require(arg != NULL, "missing case");
	arg += strlen("storage_case=");
	arg[strcspn(arg, " \n")] = 0;
	int exfat = strncmp(arg, "exfat-", 6) == 0;
	const char *dir = exfat ? "/exfat" : "/ext2";
	require(mount("/dev/vda", dir, dir + 1, 0, NULL) == 0, "mount vda");
	printf("STORAGE_GATE_START %s\n", arg);
	fflush(stdout);
	if (!strcmp(arg, "after_sync"))
		after_sync_cut();
	if (!strcmp(arg, "nested") || !strcmp(arg, "retry"))
		nested_cut(!strcmp(arg, "retry"));

	pid_t child = fork();
	require(child >= 0, "fork");
	if (child == 0) {
		if (!strcmp(arg, "unlinked")) {
			check_unlinked();
			_exit(0);
		}
		if (!strcmp(arg, "exfat-alias")) {
			check_aliases();
			_exit(0);
		}
		if (exfat)
			execl("/exfat_flush_eio", "exfat_flush_eio", arg + 6, NULL);
		else if (!strcmp(arg, "file") || !strcmp(arg, "directory"))
			execl("/durability_cut", "durability_cut", arg, NULL);
		else if (!strcmp(arg, "flush"))
			execl("/flush_eio", "flush_eio", NULL);
		else if (!strcmp(arg, "msync"))
			execl("/msync_eio", "msync_eio", NULL);
		perror("run fixture");
		_exit(127);
	}
	int status;
	require(waitpid(child, &status, 0) == child, "wait");
	printf("STORAGE_GATE_STATUS %d\n", status);
	if (status != 0)
		finish("FAIL");
	require(umount(dir) == 0, "unmount");
	finish("PASS");
}
