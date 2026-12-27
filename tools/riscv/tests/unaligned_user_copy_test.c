// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <unistd.h>

static void fill(unsigned char *p, size_t n, unsigned int seed) {
    for (size_t i = 0; i < n; i++) {
        p[i] = (unsigned char)((i * 131 + seed) & 0xff);
    }
}

static int drain_nonblock(int fd) {
    unsigned char buf[256];
    for (;;) {
        ssize_t r = recv(fd, buf, sizeof(buf), MSG_DONTWAIT);
        if (r <= 0) {
            return 0;
        }
    }
}

int main(void) {
    const size_t page = 4096;
    unsigned char *smap = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE,
                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    unsigned char *dmap = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE,
                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (smap == MAP_FAILED || dmap == MAP_FAILED) {
        perror("mmap");
        return 2;
    }
    // Page 1 is a PROT_NONE guard immediately after page 0 to catch overruns.
    if (mprotect(smap + page, page, PROT_NONE) != 0 ||
        mprotect(dmap + page, page, PROT_NONE) != 0) {
        perror("mprotect");
        return 3;
    }

    int sp[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, sp) != 0) {
        perror("socketpair");
        return 4;
    }

    const size_t lens[] = {1, 2, 3, 7, 8, 9, 15, 16, 17, 31, 32, 33,
                           63, 64, 65, 127, 128, 255, 1023, 2047, 4095};
    const size_t nl = sizeof(lens) / sizeof(lens[0]);
    unsigned long cases = 0;

    // 1) Aligned and misaligned (src, dst) offset pairs inside page 0.
    for (int so = 0; so < 16; so++) {
        for (int doff = 0; doff < 16; doff++) {
            for (size_t li = 0; li < nl; li++) {
                size_t len = lens[li];
                if ((size_t)so + len > page || (size_t)doff + len > page) {
                    continue;
                }
                unsigned char *s = smap + so;
                unsigned char *d = dmap + doff;
                memset(d, 0xaa, len);
                fill(s, len, (unsigned int)(so * 16 + doff + (int)li));
                if (write(sp[0], s, len) != (ssize_t)len) {
                    printf("FAIL write so=%d do=%d len=%zu errno=%d\n", so, doff, len, errno);
                    return 10;
                }
                size_t got = 0;
                while (got < len) {
                    ssize_t r = read(sp[1], d + got, len - got);
                    if (r <= 0) {
                        printf("FAIL read len=%zu got=%zu\n", len, got);
                        return 11;
                    }
                    got += (size_t)r;
                }
                if (memcmp(s, d, len) != 0) {
                    printf("FAIL memcmp so=%d do=%d len=%zu\n", so, doff, len);
                    return 12;
                }
                cases++;
            }
        }
    }

    // 2) Source ends exactly at the guard page boundary (must never read ahead).
    for (size_t li = 0; li < nl; li++) {
        size_t len = lens[li];
        unsigned char *s = smap + page - len;
        memset(dmap, 0x55, page);
        fill(s, len, (unsigned int)len);
        if (write(sp[0], s, len) != (ssize_t)len) {
            printf("FAIL boundary write len=%zu errno=%d\n", len, errno);
            return 20;
        }
        size_t got = 0;
        while (got < len) {
            ssize_t r = read(sp[1], dmap + got, len - got);
            if (r <= 0) {
                return 21;
            }
            got += (size_t)r;
        }
        if (memcmp(s, dmap, len) != 0) {
            printf("FAIL boundary memcmp len=%zu\n", len);
            return 22;
        }
        cases++;
    }

    // 3) Source extends into the guard page: if a partial write commits, the
    //    committed bytes must match the valid prefix and never exceed it.
    for (size_t valid = 1; valid <= 128; valid += 1) {
        for (size_t extra_i = 0; extra_i < 4; extra_i++) {
            const size_t extras[] = {1, 7, 16, 33};
            size_t total = valid + extras[extra_i];
            unsigned char *s = smap + page - valid;
            fill(s, valid, (unsigned int)(valid * 7));
            ssize_t w = write(sp[0], s, total);
            if (w < 0 && errno != EFAULT) {
                printf("FAIL fault-src write w=%zd errno=%d\n", w, errno);
                return 30;
            }
            if (w > (ssize_t)valid) {
                printf("FAIL fault-src overcommitted w=%zd valid=%zu\n", w, valid);
                return 31;
            }
            if (w > 0) {
                unsigned char tmp[256];
                size_t got = 0;
                while (got < (size_t)w) {
                    ssize_t r = read(sp[1], tmp + got, (size_t)w - got);
                    if (r <= 0) {
                        return 32;
                    }
                    got += (size_t)r;
                }
                if (memcmp(s, tmp, (size_t)w) != 0) {
                    printf("FAIL fault-src prefix content w=%zd\n", w);
                    return 33;
                }
            }
            drain_nonblock(sp[1]);
            cases++;
        }
    }

    // 4) Destination extends into the guard page: any bytes read into the
    //    valid portion must match what was sent, and invalid addresses return EFAULT.
    for (size_t valid = 1; valid <= 128; valid += 3) {
        unsigned char *d = dmap + page - valid;
        size_t total = valid + 41;
        fill(smap, total, (unsigned int)(valid * 13));
        ssize_t w = write(sp[0], smap, total);
        if (w != (ssize_t)total) {
            printf("FAIL fault-dst prep write w=%zd total=%zu\n", w, total);
            return 40;
        }
        ssize_t r = read(sp[1], d, total);
        if (r >= 0) {
            if (r > (ssize_t)valid) {
                printf("FAIL fault-dst overcommitted r=%zd valid=%zu\n", r, valid);
                return 41;
            }
            if (r > 0 && memcmp(smap, d, (size_t)r) != 0) {
                printf("FAIL fault-dst content r=%zd\n", r);
                return 42;
            }
        } else if (errno != EFAULT) {
            printf("FAIL fault-dst read errno=%d\n", errno);
            return 43;
        }
        drain_nonblock(sp[1]);
        cases++;
    }

    printf("UNALIGNED_USER_COPY_TEST_ALL_PASS cases=%lu\n", cases);
    return 0;
}
