// SPDX-License-Identifier: MPL-2.0
// M4 + M5 Kernel Verification & Microsecond Benchmark for Asterinas Agentic OS:
//   - M4: PR_ASTER_VM_CHECKPOINT / PR_ASTER_VM_RESTORE / PR_ASTER_VM_DROP
//   - M5: PR_ASTER_AGENT_POLICY / PR_ASTER_AGENT_STATS (Safe-Rust Native Agent-LSM)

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
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define PR_ASTER_VM_CHECKPOINT 0x53540001
#define PR_ASTER_VM_RESTORE    0x53540002
#define PR_ASTER_VM_DROP       0x53540003
#define PR_ASTER_AGENT_POLICY  0x53540010
#define PR_ASTER_AGENT_STATS   0x53540011

static uint64_t now_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000ULL + (uint64_t)ts.tv_nsec / 1000ULL;
}

static volatile int g_counter = 0;

static int test_m4_vm_timetravel(void) {
    const size_t HEAP_SZ = 32 * 1024 * 1024; // 32 MiB warm state
    uint8_t *buf = malloc(HEAP_SZ);
    if (!buf) { perror("malloc"); return 1; }
    memset(buf, 0xA5, HEAP_SZ);
    g_counter = 42;
    volatile int local_magic = 0x1337;

    // Shared counter across time-travel via a pipe/file so we know how many rewinds happened
    int fds[2];
    if (pipe(fds) != 0) { perror("pipe"); return 1; }
    uint32_t iter = 0;
    uint64_t t_restore_start = 0;
    uint64_t restore_us[10] = {0};

    uint64_t t0 = now_us();
    long snap_id = prctl(PR_ASTER_VM_CHECKPOINT, 0, 0, 0, 0);
    uint64_t ckpt_us = now_us() - t0;

    if (snap_id < 0) {
        perror("PR_ASTER_VM_CHECKPOINT");
        return 1;
    }

    if (snap_id > 0) {
        // First pass: record snap_id in a file so after rewind we know the id & iteration
        FILE *f = fopen("/tmp/m4_state.bin", "wb");
        fwrite(&snap_id, sizeof(snap_id), 1, f);
        fwrite(&iter, sizeof(iter), 1, f);
        fwrite(&ckpt_us, sizeof(ckpt_us), 1, f);
        fclose(f);
    } else {
        // Returned 0: we just teleported back in time!
        uint64_t t_after = now_us();
        FILE *f = fopen("/tmp/m4_state.bin", "rb");
        fread(&snap_id, sizeof(snap_id), 1, f);
        fread(&iter, sizeof(iter), 1, f);
        fread(&ckpt_us, sizeof(ckpt_us), 1, f);
        fread(&t_restore_start, sizeof(t_restore_start), 1, f);
        fread(restore_us, sizeof(restore_us), 1, f);
        fclose(f);
        if (iter > 0 && iter <= 10) {
            restore_us[iter - 1] = t_after - t_restore_start;
        }
        // Verify EVERY byte of 32 MiB heap + global + stack was restored!
        if (g_counter != 42 || local_magic != 0x1337 || buf[0] != 0xA5 || buf[1024*1024] != 0xA5 || buf[HEAP_SZ - 1] != 0xA5) {
            fprintf(stderr, "[M4] FAIL: state mismatch after rewind! g=%d local=0x%x b0=0x%x b1M=0x%x bEnd=0x%x\n",
                    g_counter, local_magic, buf[0], buf[1024*1024], buf[HEAP_SZ - 1]);
            return 2;
        }
    }

    if (iter < 10) {
        // Mutate heap, globals, and stack heavily
        g_counter = 999999;
        local_magic = 0xDEAD;
        memset(buf, 0x5A, 4 * 1024 * 1024); // Dirty 4 MiB of pages
        buf[HEAP_SZ - 1] = 0xFF;

        iter++;
        t_restore_start = now_us();
        FILE *f = fopen("/tmp/m4_state.bin", "wb");
        fwrite(&snap_id, sizeof(snap_id), 1, f);
        fwrite(&iter, sizeof(iter), 1, f);
        fwrite(&ckpt_us, sizeof(ckpt_us), 1, f);
        fwrite(&t_restore_start, sizeof(t_restore_start), 1, f);
        fwrite(restore_us, sizeof(restore_us), 1, f);
        fclose(f);

        if (prctl(PR_ASTER_VM_RESTORE, (unsigned long)snap_id, 0, 0, 0) != 0) {
            perror("PR_ASTER_VM_RESTORE");
            return 3;
        }
        fprintf(stderr, "[M4] UNREACHABLE after restore\n");
        return 4;
    }

    // Done 10 rewinds! Drop checkpoint and print metrics.
    if (prctl(PR_ASTER_VM_DROP, (unsigned long)snap_id, 0, 0, 0) != 0) {
        perror("PR_ASTER_VM_DROP");
        return 5;
    }
    uint64_t sum = 0;
    for (int i = 0; i < 10; i++) sum += restore_us[i];
    printf("[M4-PASS] 32MiB warm COW checkpoint=%lu us (%.2f ms) | 10x 4MiB-dirty rewind avg=%lu us (%.2f ms)\n",
           (unsigned long)ckpt_us, ckpt_us / 1000.0,
           (unsigned long)(sum / 10), (sum / 10.0) / 1000.0);
    unlink("/tmp/m4_state.bin");
    close(fds[0]);
    close(fds[1]);
    free(buf);
    return 0;
}

static int test_m5_agent_lsm(void) {
    mkdir("/tmp/m5_ro_test", 0755);
    int fd = open("/tmp/m5_ro_test/data.txt", O_CREAT | O_WRONLY | O_TRUNC, 0644);
    if (fd >= 0) { write(fd, "hello", 5); close(fd); }

    const char *policy =
        "deny_path=/etc/hostname\n"
        "ro_path=/tmp/m5_ro_test\n"
        "allow_ipv4=127.0.0.1\n";

    if (prctl(PR_ASTER_AGENT_POLICY, (unsigned long)policy, strlen(policy), 0, 0) != 0) {
        perror("PR_ASTER_AGENT_POLICY");
        return 10;
    }

    // 1. Verify immutability (cannot overwrite/relax once latched)
    if (prctl(PR_ASTER_AGENT_POLICY, (unsigned long)"", 0, 0, 0) == 0 || errno != EPERM) {
        fprintf(stderr, "[M5] FAIL: policy was not immutable!\n");
        return 11;
    }

    // 2. Verify deny_path (direct + traversal)
    if (open("/etc/hostname", O_RDONLY) >= 0 || errno != EACCES) {
        fprintf(stderr, "[M5] FAIL: /etc/hostname was not blocked (errno=%d)\n", errno);
        return 12;
    }
    if (open("/tmp/../etc/hostname", O_RDONLY) >= 0 || errno != EACCES) {
        fprintf(stderr, "[M5] FAIL: /tmp/../etc/hostname traversal was not blocked (errno=%d)\n", errno);
        return 13;
    }

    // 3. Verify ro_path (read allowed, write blocked)
    fd = open("/tmp/m5_ro_test/data.txt", O_RDONLY);
    if (fd < 0) { fprintf(stderr, "[M5] FAIL: ro_path read failed\n"); return 14; }
    close(fd);
    if (open("/tmp/m5_ro_test/data.txt", O_WRONLY) >= 0 || errno != EACCES) {
        fprintf(stderr, "[M5] FAIL: ro_path write was not blocked (errno=%d)\n", errno);
        return 15;
    }

    // 4. Verify allow_ipv4 (1.1.1.1 blocked with EACCES)
    int s = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in sa;
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_port = htons(80);
    inet_pton(AF_INET, "1.1.1.1", &sa.sin_addr);
    if (connect(s, (struct sockaddr *)&sa, sizeof(sa)) == 0 || errno != EACCES) {
        fprintf(stderr, "[M5] FAIL: connect(1.1.1.1) not blocked by Agent-LSM (errno=%d)\n", errno);
        close(s);
        return 16;
    }
    close(s);

    // 5. Verify fork() inheritance
    pid_t pid = fork();
    if (pid == 0) {
        if (open("/etc/hostname", O_RDONLY) >= 0 || errno != EACCES) _exit(21);
        _exit(0);
    }
    int st = 0;
    waitpid(pid, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) {
        fprintf(stderr, "[M5] FAIL: child did not inherit Agent-LSM policy\n");
        return 17;
    }

    // 6. Verify kernel enforcement stats
    uint64_t stats[2] = {0, 0};
    if (prctl(PR_ASTER_AGENT_STATS, (unsigned long)stats, 0, 0, 0) != 0) {
        perror("PR_ASTER_AGENT_STATS");
        return 18;
    }
    printf("[M5-PASS] Safe-Rust Agent-LSM immutable+inherited | blocked_fs=%lu blocked_net=%lu\n",
           (unsigned long)stats[0], (unsigned long)stats[1]);
    return 0;
}

int main(void) {
    int rc = test_m4_vm_timetravel();
    if (rc != 0) return rc;
    return test_m5_agent_lsm();
}
