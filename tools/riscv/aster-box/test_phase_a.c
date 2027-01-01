// SPDX-License-Identifier: MPL-2.0
// Phase A Kernel Verification:
//   1. Linux Landlock ABI v1-v4 (create_ruleset, add_rule PATH_BENEATH + NET_PORT, restrict_self)
//   2. cgroup.freeze (freeze -> verify process paused -> thaw -> verify resumed)

#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef __NR_landlock_create_ruleset
#define __NR_landlock_create_ruleset 444
#define __NR_landlock_add_rule       445
#define __NR_landlock_restrict_self  446
#endif

#define LANDLOCK_CREATE_RULESET_VERSION (1U << 0)
#define LANDLOCK_RULE_PATH_BENEATH 1
#define LANDLOCK_RULE_NET_PORT     2

#define LANDLOCK_ACCESS_FS_EXECUTE     (1ULL << 0)
#define LANDLOCK_ACCESS_FS_WRITE_FILE  (1ULL << 1)
#define LANDLOCK_ACCESS_FS_READ_FILE   (1ULL << 2)
#define LANDLOCK_ACCESS_FS_READ_DIR    (1ULL << 3)
#define LANDLOCK_ACCESS_FS_REMOVE_DIR  (1ULL << 4)
#define LANDLOCK_ACCESS_FS_REMOVE_FILE (1ULL << 5)
#define LANDLOCK_ACCESS_FS_MAKE_DIR    (1ULL << 7)
#define LANDLOCK_ACCESS_FS_MAKE_REG    (1ULL << 8)
#define LANDLOCK_ACCESS_FS_TRUNCATE    (1ULL << 14)

#define LANDLOCK_ACCESS_NET_CONNECT_TCP (1ULL << 1)

struct ll_ruleset_attr {
    uint64_t handled_access_fs;
    uint64_t handled_access_net;
};

struct __attribute__((packed)) ll_path_beneath_attr {
    uint64_t allowed_access;
    int32_t parent_fd;
};

struct ll_net_port_attr {
    uint64_t allowed_access;
    uint64_t port;
};

static int test_landlock(void) {
    long abi = syscall(__NR_landlock_create_ruleset, NULL, 0, LANDLOCK_CREATE_RULESET_VERSION);
    if (abi < 4) {
        fprintf(stderr, "[PHASE-A] FAIL: expected Landlock ABI >= 4, got %ld (errno=%d)\n", abi, errno);
        return 1;
    }

    mkdir("/tmp/ll_work", 0755);
    mkdir("/tmp/ll_secret", 0755);
    int fd = open("/tmp/ll_secret/keep.txt", O_CREAT | O_WRONLY | O_TRUNC, 0644);
    if (fd >= 0) { write(fd, "secret", 6); close(fd); }

    pid_t pid = fork();
    if (pid == 0) {
        struct ll_ruleset_attr attr = {
            .handled_access_fs = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE |
                                 LANDLOCK_ACCESS_FS_MAKE_REG | LANDLOCK_ACCESS_FS_REMOVE_FILE |
                                 LANDLOCK_ACCESS_FS_MAKE_DIR | LANDLOCK_ACCESS_FS_TRUNCATE,
            .handled_access_net = LANDLOCK_ACCESS_NET_CONNECT_TCP,
        };
        int rs = (int)syscall(__NR_landlock_create_ruleset, &attr, sizeof(attr), 0);
        if (rs < 0) { perror("landlock_create_ruleset"); _exit(10); }

        int wfd = open("/tmp/ll_work", O_PATH | O_CLOEXEC);
        if (wfd < 0) wfd = open("/tmp/ll_work", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
        if (wfd < 0) { perror("open /tmp/ll_work"); _exit(11); }

        struct ll_path_beneath_attr pba = {
            .allowed_access = attr.handled_access_fs,
            .parent_fd = wfd,
        };
        if (syscall(__NR_landlock_add_rule, rs, LANDLOCK_RULE_PATH_BENEATH, &pba, 0) != 0) {
            perror("landlock_add_rule PATH_BENEATH"); _exit(12);
        }
        close(wfd);

        struct ll_net_port_attr npa = {
            .allowed_access = LANDLOCK_ACCESS_NET_CONNECT_TCP,
            .port = 18080,
        };
        if (syscall(__NR_landlock_add_rule, rs, LANDLOCK_RULE_NET_PORT, &npa, 0) != 0) {
            perror("landlock_add_rule NET_PORT"); _exit(13);
        }

        if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) { perror("no_new_privs"); _exit(14); }
        if (syscall(__NR_landlock_restrict_self, rs, 0) != 0) {
            perror("landlock_restrict_self"); _exit(15);
        }
        close(rs);

        // 1. Writing inside /tmp/ll_work MUST SUCCEED
        int okfd = open("/tmp/ll_work/ok.txt", O_CREAT | O_WRONLY | O_TRUNC, 0644);
        if (okfd < 0) { perror("allowed write failed"); _exit(16); }
        write(okfd, "ok", 2);
        close(okfd);

        // 2. Reading/writing/unlinking inside /tmp/ll_secret MUST FAIL with EACCES
        if (open("/tmp/ll_secret/keep.txt", O_RDONLY) >= 0 || errno != EACCES) _exit(17);
        if (open("/tmp/ll_secret/new.txt", O_CREAT | O_WRONLY, 0644) >= 0 || errno != EACCES) _exit(18);
        if (unlink("/tmp/ll_secret/keep.txt") == 0 || errno != EACCES) _exit(19);
        if (mkdir("/tmp/ll_secret/sub", 0755) == 0 || errno != EACCES) _exit(20);

        // 3. Connecting to TCP port 80 MUST FAIL with EACCES (only 18080 allowed)
        int s = socket(AF_INET, SOCK_STREAM, 0);
        struct sockaddr_in sa;
        memset(&sa, 0, sizeof(sa));
        sa.sin_family = AF_INET;
        sa.sin_port = htons(80);
        inet_pton(AF_INET, "127.0.0.1", &sa.sin_addr);
        if (connect(s, (struct sockaddr *)&sa, sizeof(sa)) == 0 || errno != EACCES) _exit(21);
        close(s);

        _exit(0);
    }

    int st = 0;
    waitpid(pid, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) {
        fprintf(stderr, "[PHASE-A] FAIL: Landlock child exited status=%d\n", WIFEXITED(st) ? WEXITSTATUS(st) : -1);
        return 2;
    }
    printf("[PHASE-A1 PASS] Landlock ABI v%ld enforced (PATH_BENEATH + NET_PORT + unlink/mkdir + fork)\n", abi);
    return 0;
}

static int test_cgroup_freeze(void) {
    const char *cg = "/sys/fs/cgroup/phase-a-freeze";
    mkdir(cg, 0755);
    char procs_p[128], freeze_p[128], events_p[128];
    snprintf(procs_p, sizeof(procs_p), "%s/cgroup.procs", cg);
    snprintf(freeze_p, sizeof(freeze_p), "%s/cgroup.freeze", cg);
    snprintf(events_p, sizeof(events_p), "%s/cgroup.events", cg);

    unlink("/tmp/cg_freeze_tick");
    pid_t pid = fork();
    if (pid == 0) {
        FILE *f = fopen(procs_p, "w");
        if (f) { fprintf(f, "%d\n", getpid()); fclose(f); }
        uint64_t n = 0;
        for (;;) {
            n++;
            FILE *tf = fopen("/tmp/cg_freeze_tick", "w");
            if (tf) { fprintf(tf, "%lu\n", (unsigned long)n); fclose(tf); }
            usleep(10000);
        }
    }

    usleep(80000);
    // Freeze cgroup
    FILE *ff = fopen(freeze_p, "w");
    if (!ff) { perror("open cgroup.freeze"); kill(pid, 9); return 3; }
    fputs("1\n", ff);
    fclose(ff);
    usleep(50000);

    // Read frozen counter twice 120ms apart: must NOT advance!
    long v1 = 0, v2 = 0, v3 = 0;
    FILE *tf = fopen("/tmp/cg_freeze_tick", "r");
    if (tf) { fscanf(tf, "%ld", &v1); fclose(tf); }
    usleep(120000);
    tf = fopen("/tmp/cg_freeze_tick", "r");
    if (tf) { fscanf(tf, "%ld", &v2); fclose(tf); }

    // Thaw cgroup
    ff = fopen(freeze_p, "w");
    fputs("0\n", ff);
    fclose(ff);
    usleep(120000);
    tf = fopen("/tmp/cg_freeze_tick", "r");
    if (tf) { fscanf(tf, "%ld", &v3); fclose(tf); }

    kill(pid, 9);
    waitpid(pid, NULL, 0);
    usleep(30000);
    rmdir(cg);
    unlink("/tmp/cg_freeze_tick");

    if (v1 == 0 || v1 != v2 || v3 <= v2) {
        fprintf(stderr, "[PHASE-A] FAIL: cgroup.freeze mismatch v1=%ld v2=%ld v3=%ld\n", v1, v2, v3);
        return 4;
    }
    printf("[PHASE-A2 PASS] cgroup.freeze verified (running=%ld -> frozen=%ld -> thawed=%ld)\n", v1, v2, v3);
    return 0;
}

int main(void) {
    if (test_landlock() != 0) return 1;
    if (test_cgroup_freeze() != 0) return 2;
    return 0;
}
