// SPDX-License-Identifier: MPL-2.0

/* Freestanding guest init for the cgroup memory.max OOM QEMU gate. */

typedef unsigned long size_t;

#define AT_FDCWD (-100L)
#define NR_MKDIRAT 34
#define NR_MOUNT 40
#define NR_OPENAT 56
#define NR_CLOSE 57
#define NR_PIPE2 59
#define NR_READ 63
#define NR_WRITE 64
#define NR_EXIT_GROUP 94
#define NR_SCHED_YIELD 124
#define NR_REBOOT 142
#define NR_GETPID 172
#define NR_CLONE 220
#define NR_MMAP 222
#define NR_WAIT4 260
#define O_RDONLY 0
#define O_WRONLY 1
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
    emit("CGROUP_OOM_FAIL stage=");
    emit(stage);
    emit(" detail=");
    emit_num(detail);
    emit("\n");
    poweroff();
}

static long write_text_file(const char *path, const char *text) {
    long fd = call6(NR_OPENAT, AT_FDCWD, (long)path, O_WRONLY, 0, 0, 0);
    if (fd < 0) return fd;
    long n = call6(NR_WRITE, fd, (long)text, (long)slen(text), 0, 0, 0);
    call6(NR_CLOSE, fd, 0, 0, 0, 0, 0);
    return n;
}

static long write_dec_file(const char *path, long val) {
    char rev[24];
    char out[24];
    long i = 0, j = 0;
    do {
        rev[i++] = '0' + (val % 10);
        val /= 10;
    } while (val);
    while (i) out[j++] = rev[--i];
    long fd = call6(NR_OPENAT, AT_FDCWD, (long)path, O_WRONLY, 0, 0, 0);
    if (fd < 0) return fd;
    long n = call6(NR_WRITE, fd, (long)out, j, 0, 0, 0);
    call6(NR_CLOSE, fd, 0, 0, 0, 0, 0);
    return n;
}

static long read_file(const char *path, char *buf, long cap) {
    long fd = call6(NR_OPENAT, AT_FDCWD, (long)path, O_RDONLY, 0, 0, 0);
    if (fd < 0) return fd;
    long n = call6(NR_READ, fd, (long)buf, cap, 0, 0, 0);
    call6(NR_CLOSE, fd, 0, 0, 0, 0, 0);
    return n;
}

static long read_key_value(const char *buf, long len, const char *key) {
    size_t klen = slen(key);
    for (long i = 0; i + (long)klen < len; i++) {
        long j = 0;
        while (j < (long)klen && buf[i + j] == key[j]) j++;
        if (j == (long)klen) {
            long v = 0;
            for (long k = i + klen; k < len && buf[k] >= '0' && buf[k] <= '9'; k++)
                v = v * 10 + (buf[k] - '0');
            return v;
        }
    }
    return -1;
}

__attribute__((noinline)) static long raw_fork(void) {
    return call6(NR_CLONE, 17, 0, 0, 0, 0, 0);
}

static void alloc_and_touch(long chunks) {
    const long mb = 1048576;
    for (long i = 0; i < chunks; i++) {
        long p = call6(NR_MMAP, 0, mb, 3, 0x22, -1, 0);
        if (p < 0 && p >= -4095) {
            emit("CGROUP_OOM_MMAP_ERROR ");
            emit_num(p);
            emit("\n");
            call6(NR_EXIT_GROUP, 5, 0, 0, 0, 0, 0);
        }
        volatile unsigned char *vp = (volatile unsigned char *)p;
        for (long off = 0; off < mb; off += 4096) vp[off] = (unsigned char)(i + 1);
    }
}

void _start(void) {
    long con = call6(NR_OPENAT, AT_FDCWD, (long)"/dev/console", O_WRONLY, 0, 0, 0);
    if (con >= 0) {
        call6(24, con, 1, 0, 0, 0, 0);
        call6(24, con, 2, 0, 0, 0, 0);
        if (con > 2) call6(NR_CLOSE, con, 0, 0, 0, 0, 0);
    }

    if (call6(NR_MOUNT, (long)"cgroup2", (long)"/sys/fs/cgroup", (long)"cgroup2", 0, 0, 0) != 0)
        fail("mount_cgroup2", 1);
    if (write_text_file("/sys/fs/cgroup/cgroup.subtree_control", "+memory") <= 0)
        fail("subtree_control", 2);
    if (call6(NR_MKDIRAT, AT_FDCWD, (long)"/sys/fs/cgroup/oomtest", 0755, 0, 0, 0) != 0)
        fail("mkdir", 3);
    if (write_text_file("/sys/fs/cgroup/oomtest/memory.max", "16777216") != 8)
        fail("write_memory_max", 4);

    int fds[2] = {-1, -1};
    if (call6(NR_PIPE2, (long)fds, 0, 0, 0, 0, 0) < 0) fail("pipe2", 5);
    long pid = raw_fork();
    if (pid < 0) fail("fork_victim", pid);
    if (pid == 0) {
        char b;
        (void)call6(NR_READ, (long)fds[0], (long)&b, 1, 0, 0, 0);
        alloc_and_touch(128);
        fail("victim_survived_128mib", 6);
    }

    if (write_dec_file("/sys/fs/cgroup/oomtest/cgroup.procs", pid) <= 0)
        fail("move_victim", 7);
    call6(NR_WRITE, (long)fds[1], (long)"g", 1, 0, 0, 0);
    call6(NR_CLOSE, (long)fds[0], 0, 0, 0, 0, 0);
    call6(NR_CLOSE, (long)fds[1], 0, 0, 0, 0, 0);

    int status = -1;
    long wr = call6(NR_WAIT4, pid, (long)&status, 0, 0, 0, 0);
    if (wr != pid || (status & 0x7f) != 9) fail("victim_not_sigkill", status);
    emit("CGROUP_OOM_VICTIM_SIGKILL\n");

    char buf[1024];
    long en = read_file("/sys/fs/cgroup/oomtest/memory.events", buf, 1000);
    if (en <= 0) fail("read_events", en);
    long oom = read_key_value(buf, en, "oom ");
    long oom_kill = read_key_value(buf, en, "oom_kill ");
    if (oom < 1 || oom_kill < 1) fail("oom_counters_zero", oom * 1000000 + oom_kill);
    emit("CGROUP_OOM_EVENTS_OK oom=");
    emit_num(oom);
    emit(" oom_kill=");
    emit_num(oom_kill);
    emit("\n");

    long pid2 = raw_fork();
    if (pid2 < 0) fail("fork_survivor", pid2);
    if (pid2 == 0) {
        long mypid = call6(NR_GETPID, 0, 0, 0, 0, 0, 0);
        if (write_dec_file("/sys/fs/cgroup/oomtest/cgroup.procs", mypid) <= 0)
            fail("move_survivor", 8);
        alloc_and_touch(8);
        call6(NR_EXIT_GROUP, 0, 0, 0, 0, 0, 0);
        for (;;) {}
    }
    int status2 = -1;
    long wr2 = call6(NR_WAIT4, pid2, (long)&status2, 0, 0, 0, 0);
    if (wr2 != pid2 || status2 != 0) fail("survivor_failed", status2);
    emit("CGROUP_OOM_SURVIVOR_OK\n");

    for (int i = 0; i < 2000; i++) call6(NR_SCHED_YIELD, 0, 0, 0, 0, 0, 0);
    long cn = read_file("/sys/fs/cgroup/oomtest/memory.current", buf, 100);
    if (cn <= 0) fail("read_current", cn);
    long v = 0;
    for (long i = 0; i < cn && buf[i] >= '0' && buf[i] <= '9'; i++)
        v = v * 10 + (buf[i] - '0');
    emit("CGROUP_OOM_CURRENT ");
    emit_num(v);
    emit("\n");
    if (v >= 4194304) fail("current_not_released", v);

    emit("CGROUP_OOM_GATE_PASS\n");
    poweroff();
}
