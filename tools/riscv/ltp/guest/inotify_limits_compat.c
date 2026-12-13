// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/inotify.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

static const char *const paths[] = {
    "/proc/sys/fs/inotify/max_user_instances",
    "/proc/sys/fs/inotify/max_user_watches",
    "/proc/sys/fs/inotify/max_queued_events",
};
static unsigned int saved[sizeof(paths) / sizeof(paths[0])];
static size_t changed;

static void write_limit(const char *path, unsigned int limit)
{
    FILE *file = fopen(path, "w");
    assert(file);
    assert(fprintf(file, "%u\n", limit) > 0);
    assert(fclose(file) == 0);
}

static void restore_limits(void)
{
    while (changed > 0) {
        --changed;
        write_limit(paths[changed], saved[changed]);
    }
}

static void expect_limit_error(int result, int expected_errno)
{
    assert(result == -1);
    assert(errno == expected_errno);
}

static void test_user(void)
{
    // A separate UID keeps any existing instances from consuming the test quota.
    assert(setgid(23821) == 0);
    assert(setuid(23821) == 0);
    char dir[] = "/tmp/inotify-limits.XXXXXX";
    assert(mkdtemp(dir));
    assert(chdir(dir) == 0);
    int a = open("a", O_WRONLY | O_CREAT | O_EXCL, 0600);
    int b = open("b", O_WRONLY | O_CREAT | O_EXCL, 0600);
    assert(a >= 0 && b >= 0);

    int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    assert(fd >= 0);
    int alias = dup(fd);
    assert(alias >= 0);
    assert(close(fd) == 0);
    expect_limit_error(inotify_init1(IN_NONBLOCK), EMFILE);
    assert(close(alias) == 0);
    fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    assert(fd >= 0);

    int first = inotify_add_watch(fd, "a", IN_MODIFY);
    assert(first > 0);
    assert(inotify_add_watch(fd, "a", IN_MODIFY | IN_MASK_ADD) == first);
    expect_limit_error(inotify_add_watch(fd, "b", IN_MODIFY), ENOSPC);
    assert(inotify_rm_watch(fd, first) == 0);
    assert(inotify_add_watch(fd, "b", IN_MODIFY) > 0);
    assert(close(fd) == 0);

    fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    assert(fd >= 0);
    assert(inotify_add_watch(fd, "b", IN_MODIFY) > 0);
    // A zero-sized queue keeps a single overflow notification and remains pollable.
    assert(write(b, "1", 1) == 1);
    assert(write(b, "2", 1) == 1);
    struct pollfd readiness = { .fd = fd, .events = POLLIN };
    assert(poll(&readiness, 1, 0) == 1 && (readiness.revents & POLLIN));
    struct inotify_event event;
    assert(read(fd, &event, sizeof(event)) == sizeof(event));
    assert(event.wd == -1 && event.mask == IN_Q_OVERFLOW && event.len == 0);
    expect_limit_error(read(fd, &event, sizeof(event)), EAGAIN);
    assert(write(b, "3", 1) == 1);
    assert(read(fd, &event, sizeof(event)) == sizeof(event));
    assert(event.wd == -1 && event.mask == IN_Q_OVERFLOW);

    assert(close(fd) == 0 && close(a) == 0 && close(b) == 0);
    assert(unlink("a") == 0 && unlink("b") == 0);
    assert(chdir("/") == 0 && rmdir(dir) == 0);
}

int main(void)
{
    assert(geteuid() == 0);
    assert(atexit(restore_limits) == 0);
    for (size_t i = 0; i < sizeof(paths) / sizeof(paths[0]); ++i) {
        FILE *file = fopen(paths[i], "r");
        assert(file);
        assert(fscanf(file, "%u", &saved[i]) == 1);
        assert(fclose(file) == 0);
        ++changed;
        write_limit(paths[i], i < 2);
    }
    pid_t child = fork();
    assert(child >= 0);
    if (child == 0) {
        test_user();
        _exit(0);
    }
    int status;
    assert(waitpid(child, &status, 0) == child);
    restore_limits();
    assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    puts("INOTIFY_LIMITS_COMPAT_PASS");
}
