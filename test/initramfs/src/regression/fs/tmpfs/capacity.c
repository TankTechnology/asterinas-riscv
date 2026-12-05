// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/wait.h>
#include <unistd.h>

#ifdef NDEBUG
#error "tmpfs capacity checks require assertions"
#endif

static char page[4096];

static size_t free_pages(void)
{
    struct statvfs info;
    assert(statvfs(".", &info) == 0);
    assert(info.f_frsize == sizeof(page) && info.f_blocks == 16);
    return info.f_bavail;
}

static int scratch(const char *name)
{
    int fd = open(name, O_CREAT | O_EXCL | O_RDWR, 0600);
    assert(fd >= 0);
    assert(unlink(name) == 0);
    return fd;
}

static void test_sparse(void)
{
    int fd = scratch("sparse");
    assert(ftruncate(fd, (off_t)(4 * sizeof(page))) == 0);
    memset(page, 'x', sizeof(page));
    assert(pread(fd, page, sizeof(page), 0) == sizeof(page));
    for (size_t i = 0; i < sizeof(page); ++i)
        assert(page[i] == 0);
    assert(free_pages() == 16);
    assert(lseek(fd, 0, SEEK_HOLE) == 0);
    assert(lseek(fd, 0, SEEK_DATA) == -1 && errno == ENXIO);
    assert(pwrite(fd, "x", 1, (off_t)sizeof(page)) == 1);
    assert(lseek(fd, 0, SEEK_DATA) == (off_t)sizeof(page));
    assert(lseek(fd, (off_t)sizeof(page), SEEK_HOLE) == (off_t)(2 * sizeof(page)));
    assert(free_pages() == 15);
    assert(close(fd) == 0 && free_pages() == 16);
}

static void test_reservation(void)
{
    int fd = scratch("reserved");
    assert(fallocate(fd, FALLOC_FL_KEEP_SIZE, 0, sizeof(page)) == 0);
    assert(free_pages() == 15);
    assert(ftruncate(fd, 0) == 0 && free_pages() == 16);
    assert(fallocate(fd, FALLOC_FL_KEEP_SIZE, 0, (off_t)(2 * sizeof(page))) == 0);
    struct stat info;
    assert(fstat(fd, &info) == 0);
    assert(info.st_size == 0 && info.st_blocks == 16);
    assert(free_pages() == 14);

    int other = scratch("other");
    assert(fallocate(other, 0, 0, (off_t)(15 * sizeof(page))) == -1 && errno == ENOSPC);
    assert(fstat(other, &info) == 0 && info.st_size == 0 && info.st_blocks == 0);
    assert(free_pages() == 14);

    assert(ftruncate(fd, (off_t)(2 * sizeof(page))) == 0);
    memset(page, 'x', sizeof(page));
    assert(pwrite(fd, page, sizeof(page), 0) == sizeof(page));
    assert(fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE,
                     (off_t)(sizeof(page) - 1), (off_t)(sizeof(page) + 1)) == 0);
    assert(free_pages() == 15);
    char bytes[2] = { 0, 'x' };
    assert(pread(fd, bytes, sizeof(bytes), (off_t)(sizeof(page) - 2)) == sizeof(bytes));
    assert(bytes[0] == 'x' && bytes[1] == 0);
    assert(ftruncate(fd, 0) == 0 && free_pages() == 16);
    assert(close(fd) == 0 && close(other) == 0);
}

static void test_mmap(void)
{
    int fd = scratch("mapped");
    int limit = scratch("limit");
    assert(ftruncate(fd, (off_t)(2 * sizeof(page))) == 0);
    assert(fallocate(limit, 0, 0, (off_t)(15 * sizeof(page))) == 0);
    volatile char *mapping = mmap(NULL, 2 * sizeof(page), PROT_READ | PROT_WRITE,
                                 MAP_SHARED, fd, 0);
    assert(mapping != MAP_FAILED);
    assert(mapping[0] == 0);
    assert(free_pages() == 0);

    pid_t child = fork();
    assert(child >= 0);
    if (child == 0) {
        mapping[sizeof(page)] = 'x';
        _exit(1);
    }
    int status;
    assert(waitpid(child, &status, 0) == child);
    assert(WIFSIGNALED(status) && WTERMSIG(status) == SIGBUS);
    assert(close(limit) == 0 && free_pages() == 15);
    mapping[sizeof(page)] = 'y';
    assert(free_pages() == 14);
    volatile char *private_mapping = mmap(NULL, sizeof(page), PROT_READ | PROT_WRITE,
                                          MAP_PRIVATE, fd, 0);
    assert(private_mapping != MAP_FAILED);
    private_mapping[0] = 'p';
    mapping[0] = 's';
    volatile char *private_reader = mmap(NULL, 2 * sizeof(page), PROT_READ,
                                         MAP_PRIVATE, fd, 0);
    assert(private_reader != MAP_FAILED && private_reader[0] == 's');
    assert(fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 0, sizeof(page)) == 0);
    assert(free_pages() == 15);
    assert(private_mapping[0] == 'p');
    assert(private_reader[0] == 0 && mapping[0] == 0);
    assert(free_pages() == 14);
    assert(private_reader[sizeof(page)] == 'y');
    assert(ftruncate(fd, (off_t)sizeof(page)) == 0 && free_pages() == 15);
    child = fork();
    assert(child >= 0);
    if (child == 0) {
        (void)private_reader[sizeof(page)];
        _exit(1);
    }
    assert(waitpid(child, &status, 0) == child);
    assert(WIFSIGNALED(status) && WTERMSIG(status) == SIGBUS);
    assert(close(fd) == 0 && free_pages() == 15);
    assert(munmap((void *)private_reader, 2 * sizeof(page)) == 0);
    assert(munmap((void *)private_mapping, sizeof(page)) == 0);
    assert(munmap((void *)mapping, 2 * sizeof(page)) == 0 && free_pages() == 16);
}

static void test_short_write(void)
{
    int fd = scratch("short");
    void *inaccessible = mmap(NULL, sizeof(page), PROT_NONE,
                              MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(inaccessible != MAP_FAILED);
    assert(write(fd, inaccessible, 1) == -1 && errno == EFAULT);
    assert(munmap(inaccessible, sizeof(page)) == 0 && free_pages() == 16);
    int limit = scratch("limit");
    assert(fallocate(limit, 0, 0, (off_t)(15 * sizeof(page))) == 0);
    char data[8192] = { 0 };
    assert(write(fd, data, sizeof(data)) == sizeof(page));
    assert(write(fd, data, 1) == -1 && errno == ENOSPC);
    struct stat info;
    assert(fstat(fd, &info) == 0 && info.st_size == (off_t)sizeof(page));
    assert(free_pages() == 0);
    assert(close(fd) == 0 && close(limit) == 0 && free_pages() == 16);
}

static void test_short_read(void)
{
    int fd = scratch("short-read");
    assert(ftruncate(fd, (off_t)(2 * sizeof(page))) == 0);
    assert(pwrite(fd, "ab", 2, 0) == 2);
    char *buffer = mmap(NULL, 2 * sizeof(page), PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(buffer != MAP_FAILED);
    assert(mprotect(buffer + sizeof(page), sizeof(page), PROT_NONE) == 0);
    char *last = buffer + sizeof(page) - 1;
    assert(pread(fd, last, 2, 0) == 1 && *last == 'a');
    assert(pread(fd, last, 2, (off_t)sizeof(page)) == 1 && *last == 0);
    assert(munmap(buffer, 2 * sizeof(page)) == 0);
    assert(close(fd) == 0 && free_pages() == 16);
}

static void test_shared_page_allocation(void)
{
    int fd = scratch("same-page");
    int limit = scratch("limit");
    assert(fallocate(limit, 0, 0, (off_t)(15 * sizeof(page))) == 0);
    assert(ftruncate(fd, (off_t)sizeof(page)) == 0);
    char *mapping = mmap(NULL, sizeof(page), PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    assert(mapping != MAP_FAILED);
    /* Copying from the destination page can itself fault in that page. */
    assert(pwrite(fd, mapping, 1, 0) == 1);
    assert(free_pages() == 0);
    for (size_t i = 0; i < 12; ++i) {
        assert(fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 0, sizeof(page)) == 0);
        assert(free_pages() == 1);
        int start[2];
        assert(pipe(start) == 0);
        pid_t child = fork();
        assert(child >= 0);
        if (child == 0) {
            char ready;
            assert(close(start[1]) == 0);
            assert(read(start[0], &ready, 1) == 1);
            ((volatile char *)mapping)[1] = 'm';
            _exit(0);
        }
        assert(close(start[0]) == 0);
        assert(write(start[1], "g", 1) == 1 && close(start[1]) == 0);
        if (i % 2 == 0)
            assert(fallocate(fd, FALLOC_FL_KEEP_SIZE, 0, sizeof(page)) == 0);
        else
            assert(pwrite(fd, "w", 1, 0) == 1);
        int status;
        assert(waitpid(child, &status, 0) == child);
        assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
        assert(mapping[1] == 'm' && free_pages() == 0);
    }
    assert(munmap(mapping, sizeof(page)) == 0);
    assert(close(fd) == 0 && close(limit) == 0 && free_pages() == 16);
}

static void test_dev_shm(void)
{
    char file[] = "/dev/shm/asterinas-capacity-XXXXXX";
    struct statvfs before, during, after;
    assert(statvfs("/dev/shm", &before) == 0 && before.f_bavail > 0);
    int fd = mkstemp(file);
    assert(fd >= 0 && unlink(file) == 0);
    assert(write(fd, page, sizeof(page)) == sizeof(page));
    assert(fstatvfs(fd, &during) == 0 && during.f_bavail == before.f_bavail - 1);
    assert(close(fd) == 0);
    assert(statvfs("/dev/shm", &after) == 0 && after.f_bavail == before.f_bavail);
}

static void test_concurrent_allocation(void)
{
    int files[] = { scratch("first"), scratch("second") };
    int start[2];
    assert(pipe(start) == 0);
    pid_t children[2];

    for (size_t writer = 0; writer < 2; ++writer) {
        children[writer] = fork();
        assert(children[writer] >= 0);
        if (children[writer] == 0) {
            char ready;
            assert(close(start[1]) == 0);
            assert(read(start[0], &ready, 1) == 1);
            for (size_t i = 0; i <= 16; ++i) {
                ssize_t n = write(files[writer], page, sizeof(page));
                if (n == -1 && errno == ENOSPC)
                    _exit(0);
                assert(n == sizeof(page));
            }
            _exit(1);
        }
    }
    assert(close(start[0]) == 0);
    assert(write(start[1], "go", 2) == 2 && close(start[1]) == 0);
    for (size_t writer = 0; writer < 2; ++writer) {
        int status;
        assert(waitpid(children[writer], &status, 0) == children[writer]);
        assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    }
    struct stat first, second;
    assert(fstat(files[0], &first) == 0 && fstat(files[1], &second) == 0);
    assert(first.st_size + second.st_size == (off_t)(16 * sizeof(page)));
    assert(free_pages() == 0);
    assert(close(files[0]) == 0 && close(files[1]) == 0 && free_pages() == 16);
}

int main(int argc, char **argv)
{
    assert(argc == 2 && chdir(argv[1]) == 0);
    test_sparse();
    puts("TMPFS_SPARSE_PASS");
    test_reservation();
    puts("TMPFS_RESERVATION_PASS");
    test_mmap();
    puts("TMPFS_MMAP_PASS");
    test_short_write();
    puts("TMPFS_SHORT_WRITE_PASS");
    test_short_read();
    puts("TMPFS_SHORT_READ_PASS");
    test_shared_page_allocation();
    puts("TMPFS_SHARED_PAGE_PASS");
    for (size_t i = 0; i < 12; ++i)
        test_concurrent_allocation();
    puts("TMPFS_CONCURRENT_PASS");
    test_dev_shm();
    puts("TMPFS_DEV_SHM_PASS");
    return 0;
}
