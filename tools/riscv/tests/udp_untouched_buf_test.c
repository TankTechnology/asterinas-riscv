// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/uio.h>
#include <unistd.h>

static int bind_loopback(int fd, struct sockaddr_in *addr) {
    struct timeval tv = {.tv_sec = 2, .tv_usec = 0};
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
    memset(addr, 0, sizeof(*addr));
    addr->sin_family = AF_INET;
    addr->sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    addr->sin_port = 0;
    if (bind(fd, (struct sockaddr *)addr, sizeof(*addr)) != 0) {
        perror("bind");
        return -1;
    }
    socklen_t alen = sizeof(*addr);
    if (getsockname(fd, (struct sockaddr *)addr, &alen) != 0) {
        perror("getsockname");
        return -1;
    }
    return 0;
}

static int run_recv_case(size_t payload_len, int use_peek, int use_msgrecv) {
    int rx = socket(AF_INET, SOCK_DGRAM, 0);
    int tx = socket(AF_INET, SOCK_DGRAM, 0);
    if (rx < 0 || tx < 0) {
        perror("socket");
        return 1;
    }
    struct sockaddr_in addr;
    if (bind_loopback(rx, &addr) != 0) {
        return 1;
    }

    size_t cap = 131072;
    unsigned char *sendbuf = mmap(NULL, cap, PROT_READ | PROT_WRITE,
                                  MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    unsigned char *recvbuf = mmap(NULL, cap, PROT_READ | PROT_WRITE,
                                  MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (sendbuf == MAP_FAILED || recvbuf == MAP_FAILED) {
        perror("mmap");
        return 1;
    }
    for (size_t off = 0; off < cap; off += 4096) {
        sendbuf[off] = 0;
    }
    for (size_t i = 0; i < payload_len; i++) {
        sendbuf[i] = (unsigned char)(i % 251);
    }

    ssize_t sn = sendto(tx, sendbuf, payload_len, 0,
                        (struct sockaddr *)&addr, sizeof(addr));
    if (sn != (ssize_t)payload_len) {
        printf("FAIL sendto returned %zd errno=%d (%s)\n", sn, errno, strerror(errno));
        return 1;
    }

    int flags = use_peek ? MSG_PEEK : 0;
    ssize_t rn;
    if (use_msgrecv) {
        struct iovec iov = {.iov_base = recvbuf, .iov_len = cap};
        struct msghdr msg;
        memset(&msg, 0, sizeof(msg));
        msg.msg_iov = &iov;
        msg.msg_iovlen = 1;
        rn = recvmsg(rx, &msg, flags);
    } else {
        rn = recvfrom(rx, recvbuf, cap, flags, NULL, NULL);
    }
    if (rn != (ssize_t)payload_len) {
        printf("FAIL recv len=%zu peek=%d msgrecv=%d -> %zd errno=%d (%s)\n",
               payload_len, use_peek, use_msgrecv, rn, errno, strerror(errno));
        return 1;
    }
    for (size_t i = 0; i < payload_len; i++) {
        if (recvbuf[i] != (unsigned char)(i % 251)) {
            printf("FAIL payload mismatch at %zu\n", i);
            return 1;
        }
    }
    if (use_peek) {
        memset(recvbuf, 0, 64);
        ssize_t rn2 = recvfrom(rx, recvbuf, cap, 0, NULL, NULL);
        if (rn2 != (ssize_t)payload_len) {
            printf("FAIL MSG_PEEK consumed datagram, second recv=%zd\n", rn2);
            return 1;
        }
    }
    munmap(sendbuf, cap);
    munmap(recvbuf, cap);
    close(rx);
    close(tx);
    return 0;
}

static int run_send_from_untouched_case(size_t payload_len) {
    int rx = socket(AF_INET, SOCK_DGRAM, 0);
    int tx = socket(AF_INET, SOCK_DGRAM, 0);
    if (rx < 0 || tx < 0) {
        perror("socket");
        return 1;
    }
    struct sockaddr_in addr;
    if (bind_loopback(rx, &addr) != 0) {
        return 1;
    }

    size_t cap = 131072;
    unsigned char *sendbuf = mmap(NULL, cap, PROT_READ | PROT_WRITE,
                                  MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    unsigned char *recvbuf = mmap(NULL, cap, PROT_READ | PROT_WRITE,
                                  MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (sendbuf == MAP_FAILED || recvbuf == MAP_FAILED) {
        perror("mmap");
        return 1;
    }
    for (size_t i = 0; i < payload_len; i++) {
        sendbuf[i] = (unsigned char)((i * 7 + 13) % 256);
    }
    for (size_t off = 4096; off < cap; off += 4096) {
        recvbuf[off] = 0;
    }
    recvbuf[0] = 0;

    ssize_t sn = sendto(tx, sendbuf, payload_len, 0,
                        (struct sockaddr *)&addr, sizeof(addr));
    if (sn != (ssize_t)payload_len) {
        printf("FAIL send from untouched len=%zu -> %zd errno=%d (%s)\n",
               payload_len, sn, errno, strerror(errno));
        return 1;
    }
    ssize_t rn = recvfrom(rx, recvbuf, cap, 0, NULL, NULL);
    if (rn != (ssize_t)payload_len || memcmp(sendbuf, recvbuf, payload_len) != 0) {
        printf("FAIL send/recv payload mismatch len=%zu recv=%zd errno=%d\n",
               payload_len, rn, errno);
        return 1;
    }
    munmap(sendbuf, cap);
    munmap(recvbuf, cap);
    close(rx);
    close(tx);
    return 0;
}

int main(void) {
    int fails = 0;
    size_t sizes[] = {64, 4096, 8192, 16384, 32768};
    for (size_t i = 0; i < sizeof(sizes) / sizeof(sizes[0]); i++) {
        fails += run_recv_case(sizes[i], 0, 0);
        fails += run_recv_case(sizes[i], 0, 1);
        fails += run_send_from_untouched_case(sizes[i]);
    }
    fails += run_recv_case(4096, 1, 0);
    fails += run_recv_case(16384, 1, 1);
    if (fails == 0) {
        printf("UDP_UNTOUCHED_BUF_TEST_ALL_PASS\n");
        return 0;
    }
    printf("UDP_UNTOUCHED_BUF_TEST_FAILS=%d\n", fails);
    return 1;
}
