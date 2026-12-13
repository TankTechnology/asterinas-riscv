// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <linux/mount.h>
#include <linux/stat.h>
#include <sched.h>
#include <stdint.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#include "common/test.h"

#if defined(__riscv) && !defined(SYS_statmount)
#define SYS_statmount 457
#endif

static char directory[] = "/tmp/statmount-XXXXXX";
static char nested[sizeof(directory) + sizeof("/sample point")];

FN_SETUP(setup)
{
	CHECK(unshare(CLONE_NEWNS));
	CHECK_WITH(mkdtemp(directory), _ret != NULL);
	CHECK(mount("tmpfs", directory, "tmpfs", 0, NULL));
	snprintf(nested, sizeof(nested), "%s/sample point", directory);
	CHECK(mkdir(nested, 0755));
	CHECK(mount("tmpfs", nested, "tmpfs", MS_NOEXEC, NULL));
}
END_SETUP()

static uint64_t mount_unique_id(const char *path)
{
	struct statx stx;
	int r = statx(AT_FDCWD, path, 0, STATX_MNT_ID_UNIQUE, &stx);
	if (r < 0) {
		return 0;
	}
	return stx.stx_mnt_id;
}

FN_TEST(statmount_matches_ids_and_paths_of_nested_mounts)
{
	uint64_t child = TEST_RES(mount_unique_id(nested), _ret != 0);
	struct mnt_id_req req = {
		.size = MNT_ID_REQ_SIZE_VER0,
		.mnt_id = child,
		.param = STATMOUNT_MNT_BASIC | STATMOUNT_FS_TYPE |
			 STATMOUNT_MNT_POINT | STATMOUNT_MNT_ROOT,
	};
	union {
		struct statmount stat;
		char bytes[1024];
	} result = { 0 };
	struct statmount *st = &result.stat;
	TEST_SUCC(syscall(SYS_statmount, &req, st, sizeof(result), 0));
	TEST_RES(st->mask, _ret == req.param);
	TEST_RES(st->mnt_id, _ret == child);
	TEST_RES(st->mnt_parent_id, _ret == mount_unique_id(directory));
	TEST_RES(st->size, _ret > sizeof(*st) && _ret <= sizeof(result));
	TEST_RES(st->str[0], _ret == 0);
	TEST_RES(st->fs_type, _ret > 0 && _ret < st->size - sizeof(*st));
	TEST_RES(strcmp(st->str + st->fs_type, "tmpfs"), _ret == 0);
	TEST_RES(st->mnt_point, _ret < st->size - sizeof(*st));
	TEST_RES(strcmp(st->str + st->mnt_point, nested), _ret == 0);
	TEST_RES(st->mnt_root, _ret < st->size - sizeof(*st));
	TEST_RES(strcmp(st->str + st->mnt_root, "/"), _ret == 0);
	TEST_ERRNO(syscall(SYS_statmount, &req, st, sizeof(*st), 0), EOVERFLOW);
	req.param = STATMOUNT_MNT_BASIC;
	TEST_SUCC(syscall(SYS_statmount, &req, st, 128, 0));
	TEST_RES(st->size, _ret == 128);
}
END_TEST()

FN_SETUP(cleanup)
{
	CHECK(umount(nested));
	CHECK(rmdir(nested));
	CHECK(umount(directory));
	CHECK(rmdir(directory));
}
END_SETUP()
