// SPDX-License-Identifier: MPL-2.0

/* Freestanding guest init for the ext4 journal power-cut gate. */

typedef unsigned long size_t;

#define AT_FDCWD (-100L)
#define NR_UNLINKAT 35
#define NR_MOUNT 40
#define NR_OPENAT 56
#define NR_CLOSE 57
#define NR_READ 63
#define NR_WRITE 64
#define NR_FSYNC 82
#define NR_SCHED_YIELD 124
#define NR_REBOOT 142
#define NR_UMOUNT 39
#define O_RDONLY 0
#define O_WRONLY 1
#define O_CREAT 0100
#define O_TRUNC 01000
#define REBOOT_MAGIC1 0xfee1dead
#define REBOOT_MAGIC2 0x28121969
#define REBOOT_POWER_OFF 0x4321fedc

static long call6(long n, long a1, long a2, long a3, long a4, long a5, long a6) {
    register long a0 __asm__("a0") = a1;
    register long x1 __asm__("a1") = a2;
    register long x2 __asm__("a2") = a3;
    register long x3 __asm__("a3") = a4;
    register long x4 __asm__("a4") = a5;
    register long x5 __asm__("a5") = a6;
    register long a7 __asm__("a7") = n;
    __asm__ volatile(
        "ecall"
        : "+r"(a0)
        : "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5), "r"(a7)
        : "memory");
    return a0;
}

static size_t slen(const char *s) {
    size_t n = 0;
    while (s[n]) n++;
    return n;
}

static int mem_eq(const char *a, const char *b, size_t n) {
    for (size_t i = 0; i < n; i++)
        if (a[i] != b[i]) return 0;
    return 1;
}

static void emit(const char *s) {
    call6(NR_WRITE, 2, (long)s, (long)slen(s), 0, 0, 0);
}

static void emit_num(long v) {
    char rev[24];
    char out[24];
    long i = 0, j = 0;
    if (v < 0) {
        emit("-");
        v = -v;
    }
    do {
        rev[i++] = '0' + (v % 10);
        v /= 10;
    } while (v);
    while (i) out[j++] = rev[--i];
    out[j] = 0;
    emit(out);
}

static void poweroff(void) {
    call6(NR_REBOOT, REBOOT_MAGIC1, REBOOT_MAGIC2, REBOOT_POWER_OFF, 0, 0, 0);
    for (;;) call6(NR_SCHED_YIELD, 0, 0, 0, 0, 0, 0);
}

static void fail(const char *stage, long detail) {
    emit("JOURNAL_CRASH_FAIL stage=");
    emit(stage);
    emit(" detail=");
    emit_num(detail);
    emit("\n");
    poweroff();
}

static long write_file(const char *path, const char *text) {
    long fd = call6(NR_OPENAT, AT_FDCWD, (long)path, O_WRONLY | O_CREAT | O_TRUNC, 0644, 0, 0);
    if (fd < 0) return fd;
    long n = call6(NR_WRITE, fd, (long)text, (long)slen(text), 0, 0, 0);
    if (n != (long)slen(text)) {
        call6(NR_CLOSE, fd, 0, 0, 0, 0, 0);
        return -1000;
    }
    long frc = call6(NR_FSYNC, fd, 0, 0, 0, 0, 0);
    call6(NR_CLOSE, fd, 0, 0, 0, 0, 0);
    return frc;
}

static void mount_data(void) {
    char fstype[32];
    const char *fs_name = "ext4";
    long ffd = call6(NR_OPENAT, AT_FDCWD, (long)"/fstype", O_RDONLY, 0, 0, 0);
    if (ffd >= 0) {
        long fn = call6(NR_READ, ffd, (long)fstype, sizeof(fstype) - 1, 0, 0, 0);
        call6(NR_CLOSE, ffd, 0, 0, 0, 0, 0);
        if (fn > 0) {
            while (fn > 0 && (fstype[fn - 1] == '\n' || fstype[fn - 1] == '\r')) fn--;
            fstype[fn] = 0;
            if (fn > 0) fs_name = fstype;
        }
    }
    long mrc = call6(NR_MOUNT, (long)"/dev/vda", (long)"/mnt", (long)fs_name, 0, 0, 0);
    emit("JOURNAL_MOUNT_RC ");
    emit_num(mrc);
    emit("\n");
    if (mrc != 0) fail("mount_ext4", mrc);
}

static void check_keep(void) {
    long fd = call6(NR_OPENAT, AT_FDCWD, (long)"/mnt/keep.txt", O_RDONLY, 0, 0, 0);
    if (fd < 0) fail("open_keep", fd);
    char kb[64];
    long kn = call6(NR_READ, fd, (long)kb, 40, 0, 0, 0);
    call6(NR_CLOSE, fd, 0, 0, 0, 0, 0);
    if (kn != 17 || !mem_eq(kb, "KEEP_BASELINE_42\n", 17)) fail("keep_content", kn);
    emit("JOURNAL_KEEP_OK\n");
}

void _start(void) {
    long con = call6(NR_OPENAT, AT_FDCWD, (long)"/dev/console", O_WRONLY, 0, 0, 0);
    if (con >= 0) {
        call6(24, con, 1, 0, 0, 0, 0);
        call6(24, con, 2, 0, 0, 0, 0);
        if (con > 2) call6(NR_CLOSE, con, 0, 0, 0, 0, 0);
    }

    char mode[32];
    long mfd = call6(NR_OPENAT, AT_FDCWD, (long)"/mode", O_RDONLY, 0, 0, 0);
    long mn = mfd >= 0 ? call6(NR_READ, mfd, (long)mode, sizeof(mode) - 1, 0, 0, 0) : -1;
    if (mfd >= 0) call6(NR_CLOSE, mfd, 0, 0, 0, 0, 0);
    if (mn <= 0) fail("read_mode", mn);

    mount_data();

    if (mode[0] == 'b') {
        if (write_file("/mnt/keep.txt", "KEEP_BASELINE_42\n") != 0) fail("baseline_keep", 1);
        if (write_file("/mnt/victim_unlink", "TO_BE_UNLINKED\n") != 0) fail("baseline_victim", 2);
        if (call6(NR_UMOUNT, (long)"/mnt", 0, 0, 0, 0, 0) != 0) fail("baseline_umount", 3);
        emit("JOURNAL_BASELINE_OK\n");
        poweroff();
    } else if (mode[0] == 'r') {
        if (call6(NR_UNLINKAT, AT_FDCWD, (long)"/mnt/victim_unlink", 0, 0, 0, 0) != 0)
            fail("run_unlink", 4);
        long rc = write_file("/mnt/recover_me", "RECOVER_PAYLOAD_v1\n");
        emit("JOURNAL_FAULT_NOT_TRIGGERED rc=");
        emit_num(rc);
        emit("\n");
        call6(NR_UMOUNT, (long)"/mnt", 0, 0, 0, 0, 0);
        poweroff();
    } else {
        int stage = mode[6] - '0';
        check_keep();
        long rfd = call6(NR_OPENAT, AT_FDCWD, (long)"/mnt/recover_me", O_RDONLY, 0, 0, 0);
        long ufd = call6(NR_OPENAT, AT_FDCWD, (long)"/mnt/victim_unlink", O_RDONLY, 0, 0, 0);
        if (stage == 1) {
            if (rfd >= 0 || ufd < 0) fail("stage1_uncommitted_replayed", 1);
            if (ufd >= 0) call6(NR_CLOSE, ufd, 0, 0, 0, 0, 0);
            emit("JOURNAL_TXN_UNCOMMITTED_OK\n");
        } else {
            if (rfd < 0 || ufd >= 0) fail("stageN_missing_committed_txn", stage);
            char rb[64];
            long rn = call6(NR_READ, rfd, (long)rb, 40, 0, 0, 0);
            call6(NR_CLOSE, rfd, 0, 0, 0, 0, 0);
            if (rn != 19 || !mem_eq(rb, "RECOVER_PAYLOAD_v1\n", 19))
                fail("stageN_wrong_payload", rn);
            emit("JOURNAL_TXN_COMMITTED_EXACT\n");
        }

        if (write_file("/mnt/after_replay", "AFTER_REPLAY_OK\n") != 0)
            fail("post_replay_write", 5);
        if (call6(NR_UMOUNT, (long)"/mnt", 0, 0, 0, 0, 0) != 0) fail("verify_umount", 6);
        emit("JOURNAL_VERIFY_OK\n");
        poweroff();
    }
}
