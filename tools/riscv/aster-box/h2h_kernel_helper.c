// SPDX-License-Identifier: MPL-2.0
// H2H Suite 3B + Suite 5 Helper:
//   --m4-20x   : Tests PR_ASTER_VM_CHECKPOINT + 20x 4MiB-dirty rewind (32MiB warm heap).
//                Exits 42 if kernel does not support PR_ASTER_VM_CHECKPOINT (e.g. Linux).
//   --m5-rt    : Tests native kernel Agent-LSM (deny_path traversal, immutability, allow_ipv4).
//                Outputs JSON with individual pass/fail booleans.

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

static volatile int g_magic = 0;

static int run_m4_20x(void) {
    const size_t HEAP_SZ = 32 * 1024 * 1024;
    const int N = 20;
    uint8_t *buf = malloc(HEAP_SZ);
    if (!buf) return 1;
    memset(buf, 0xA5, HEAP_SZ);
    g_magic = 12345;

    uint32_t iter = 0;
    uint64_t t_start_all = now_us();
    uint64_t t_rs = 0;
    uint64_t lat[20] = {0};

    uint64_t t0 = now_us();
    long snap_id = prctl(PR_ASTER_VM_CHECKPOINT, 0, 0, 0, 0);
    uint64_t ckpt_us = now_us() - t0;
    if (snap_id < 0) {
        free(buf);
        return 42; // Unsupported on this kernel (Linux)
    }

    if (snap_id > 0) {
        FILE *f = fopen("/tmp/h2h_m4.bin", "wb");
        fwrite(&snap_id, sizeof(snap_id), 1, f);
        fwrite(&iter, sizeof(iter), 1, f);
        fwrite(&ckpt_us, sizeof(ckpt_us), 1, f);
        fwrite(&t_start_all, sizeof(t_start_all), 1, f);
        fclose(f);
    } else {
        uint64_t t_after = now_us();
        FILE *f = fopen("/tmp/h2h_m4.bin", "rb");
        fread(&snap_id, sizeof(snap_id), 1, f);
        fread(&iter, sizeof(iter), 1, f);
        fread(&ckpt_us, sizeof(ckpt_us), 1, f);
        fread(&t_start_all, sizeof(t_start_all), 1, f);
        fread(&t_rs, sizeof(t_rs), 1, f);
        fread(lat, sizeof(lat), 1, f);
        fclose(f);
        if (iter > 0 && iter <= (uint32_t)N) {
            lat[iter - 1] = t_after - t_rs;
        }
        if (g_magic != 12345 || buf[0] != 0xA5 || buf[HEAP_SZ - 1] != 0xA5) {
            fprintf(stderr, "M4 state mismatch!\n");
            return 2;
        }
    }

    if (iter < (uint32_t)N) {
        g_magic = 99999;
        memset(buf, 0x5A, 4 * 1024 * 1024);
        buf[HEAP_SZ - 1] = 0xFF;
        iter++;
        t_rs = now_us();
        FILE *f = fopen("/tmp/h2h_m4.bin", "wb");
        fwrite(&snap_id, sizeof(snap_id), 1, f);
        fwrite(&iter, sizeof(iter), 1, f);
        fwrite(&ckpt_us, sizeof(ckpt_us), 1, f);
        fwrite(&t_start_all, sizeof(t_start_all), 1, f);
        fwrite(&t_rs, sizeof(t_rs), 1, f);
        fwrite(lat, sizeof(lat), 1, f);
        fclose(f);
        if (prctl(PR_ASTER_VM_RESTORE, (unsigned long)snap_id, 0, 0, 0) != 0) return 3;
        return 4;
    }

    uint64_t total_us = now_us() - t_start_all;
    prctl(PR_ASTER_VM_DROP, (unsigned long)snap_id, 0, 0, 0);
    unlink("/tmp/h2h_m4.bin");
    uint64_t sum = 0;
    for (int i = 0; i < N; i++) sum += lat[i];
    printf("{\"supported\":true,\"checkpoint_ms\":%.3f,\"rewind_avg_ms\":%.3f,\"total_20x_ms\":%.2f}\n",
           ckpt_us / 1000.0, (sum / (double)N) / 1000.0, total_us / 1000.0);
    free(buf);
    return 0;
}

static int run_m5_rt(void) {
    const char *policy = "deny_path=/etc/passwd\nro_path=/tmp/h2h_ro\nallow_ipv4=127.0.0.1\n";
    int supported = (prctl(PR_ASTER_AGENT_POLICY, (unsigned long)policy, strlen(policy), 0, 0) == 0);
    int immut = 0, trav = 0, net_blk = 0;
    if (supported) {
        immut = (prctl(PR_ASTER_AGENT_POLICY, (unsigned long)"", 0, 0, 0) != 0 && errno == EPERM);
        int fd = open("/tmp/../etc/passwd", O_RDONLY);
        if (fd < 0 && errno == EACCES) trav = 1;
        if (fd >= 0) close(fd);
        int s = socket(AF_INET, SOCK_STREAM, 0);
        struct sockaddr_in sa;
        memset(&sa, 0, sizeof(sa));
        sa.sin_family = AF_INET;
        sa.sin_port = htons(80);
        inet_pton(AF_INET, "1.1.1.1", &sa.sin_addr);
        if (connect(s, (struct sockaddr *)&sa, sizeof(sa)) != 0 && errno == EACCES) net_blk = 1;
        close(s);
    }
    printf("{\"supported\":%s,\"traversal_blocked\":%s,\"immutable\":%s,\"egress_ipv4_blocked\":%s}\n",
           supported ? "true" : "false",
           trav ? "true" : "false",
           immut ? "true" : "false",
           net_blk ? "true" : "false");
    return 0;
}

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "--m4-20x") == 0) return run_m4_20x();
    if (argc > 1 && strcmp(argv[1], "--m5-rt") == 0) return run_m5_rt();
    fprintf(stderr, "Usage: %s --m4-20x | --m5-rt\n", argv[0]);
    return 2;
}
