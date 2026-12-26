// SPDX-License-Identifier: MPL-2.0
// Single-sample microbenchmarks for the Megrez workstation baseline.

#define _GNU_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static long long now_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        perror("clock_gettime");
        exit(1);
    }
    return (long long)ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

static double bench_getpid(void) {
    const int iters = 50000;
    volatile long sink = 0;
    long long t0 = now_ns();
    for (int i = 0; i < iters; i++) {
        sink += syscall(SYS_getpid);
    }
    long long t1 = now_ns();
    if (sink == -1) return -1;
    return (double)(t1 - t0) / iters;
}

static double bench_stat(void) {
    const char *path = "/tmp/wsb_stat_probe";
    int fd = open(path, O_CREAT | O_RDWR | O_TRUNC, 0600);
    if (fd < 0) { perror("open stat"); exit(1); }
    if (write(fd, "x", 1) != 1) { perror("write stat"); exit(1); }
    close(fd);
    const int iters = 50000;
    struct stat st;
    long long t0 = now_ns();
    for (int i = 0; i < iters; i++) {
        if (stat(path, &st) != 0) { perror("stat"); exit(1); }
    }
    long long t1 = now_ns();
    unlink(path);
    return (double)(t1 - t0) / iters;
}

static double bench_fork_exec_wait(void) {
    const int iters = 30;
    long long t0 = now_ns();
    for (int i = 0; i < iters; i++) {
        pid_t pid = fork();
        if (pid < 0) { perror("fork"); exit(1); }
        if (pid == 0) {
            execl("/bin/true", "true", (char *)NULL);
            _exit(127);
        }
        int status = 0;
        if (waitpid(pid, &status, 0) != pid) { perror("waitpid"); exit(1); }
        if (status != 0) { fprintf(stderr, "child status %d\n", status); exit(1); }
    }
    long long t1 = now_ns();
    return (double)(t1 - t0) / iters;
}

static double bench_pipe_pingpong(void) {
    int a[2], b[2];
    if (pipe(a) != 0 || pipe(b) != 0) { perror("pipe"); exit(1); }
    pid_t pid = fork();
    if (pid < 0) { perror("fork pipe"); exit(1); }
    const int iters = 20000;
    if (pid == 0) {
        close(a[1]); close(b[0]);
        char c;
        for (int i = 0; i < iters; i++) {
            if (read(a[0], &c, 1) != 1) _exit(2);
            if (write(b[1], &c, 1) != 1) _exit(3);
        }
        _exit(0);
    }
    close(a[0]); close(b[1]);
    char c = 'x';
    long long t0 = now_ns();
    for (int i = 0; i < iters; i++) {
        if (write(a[1], &c, 1) != 1) { perror("pipe write"); exit(1); }
        if (read(b[0], &c, 1) != 1) { perror("pipe read"); exit(1); }
    }
    long long t1 = now_ns();
    int status = 0;
    waitpid(pid, &status, 0);
    close(a[1]); close(b[0]);
    if (status != 0) { fprintf(stderr, "pipe child status %d\n", status); exit(1); }
    return (double)(t1 - t0) / iters;
}

static double bench_mmap_fault(void) {
    const size_t size = 8UL * 1024 * 1024;
    const size_t pages = size / 4096;
    const int iters = 20;
    long long faults = (long long)iters * pages;
    long long t0 = now_ns();
    volatile unsigned char sink = 0;
    for (int i = 0; i < iters; i++) {
        unsigned char *p = mmap(NULL, size, PROT_READ | PROT_WRITE,
                                MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (p == MAP_FAILED) { perror("mmap"); exit(1); }
        for (size_t off = 0; off < size; off += 4096) {
            p[off] = (unsigned char)(i + off);
        }
        sink += p[0];
        if (munmap(p, size) != 0) { perror("munmap"); exit(1); }
    }
    long long t1 = now_ns();
    if (sink == 255) return -1;
    return (double)(t1 - t0) / faults;
}

int main(void) {
    double getpid_ns = bench_getpid();
    double stat_ns = bench_stat();
    double few_ns = bench_fork_exec_wait();
    double pipe_ns = bench_pipe_pingpong();
    double mmap_ns = bench_mmap_fault();
    printf("{\"getpid_ns\": %.2f, \"stat_ns\": %.2f, \"fork_exec_wait_ns\": %.2f, "
           "\"pipe_pingpong_ns\": %.2f, \"mmap_fault_ns\": %.2f}\n",
           getpid_ns, stat_ns, few_ns, pipe_ns, mmap_ns);
    return 0;
}
