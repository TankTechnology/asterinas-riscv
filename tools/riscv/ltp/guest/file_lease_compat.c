// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static char path[PATH_MAX];
static sigset_t break_signals;

#define CHECK(condition)                                                      \
    do {                                                                      \
        if (!(condition)) {                                                   \
            fprintf(stderr, "%s:%d: %s (errno=%d)\n", __func__, __LINE__,      \
                    #condition, errno);                                       \
            exit(1);                                                          \
        }                                                                     \
    } while (0)

static int open_file(int flags)
{
    int fd = open(path, flags | O_CLOEXEC);
    CHECK(fd >= 0);
    return fd;
}

static void expect_break(void)
{
    struct timespec timeout = {.tv_sec = 2};
    CHECK(sigtimedwait(&break_signals, NULL, &timeout) == SIGIO);
}

static void expect_no_break(void)
{
    struct timespec timeout = {0};
    CHECK(sigtimedwait(&break_signals, NULL, &timeout) == -1 && errno == EAGAIN);
}

static void expect_child_success(pid_t child)
{
    int status;
    CHECK(waitpid(child, &status, 0) == child);
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static void read_lease_lifetime(void)
{
    int fd = open_file(O_RDONLY);
    CHECK(fcntl(fd, F_GETLEASE) == F_UNLCK);
    CHECK(fcntl(fd, F_SETLEASE, F_RDLCK) == 0);
    CHECK(fcntl(fd, F_GETLEASE) == F_RDLCK);

    int alias = dup(fd);
    CHECK(alias >= 0 && fcntl(alias, F_GETLEASE) == F_RDLCK);
    CHECK(close(fd) == 0);

    int independent = open_file(O_RDONLY | O_NONBLOCK);
    CHECK(fcntl(independent, F_GETLEASE) == F_UNLCK);
    CHECK(fcntl(alias, F_GETLEASE) == F_RDLCK);
    expect_no_break();
    CHECK(close(independent) == 0 && close(alias) == 0);

    int writer = open_file(O_WRONLY | O_NONBLOCK);
    CHECK(fcntl(writer, F_GETLEASE) == F_UNLCK);
    CHECK(close(writer) == 0);
}

static void lease_admission_conflicts(void)
{
    int writer = open_file(O_WRONLY);
    CHECK(fcntl(writer, F_SETLEASE, F_RDLCK) == -1 && errno == EAGAIN);
    int reader = open_file(O_RDONLY);
    CHECK(fcntl(reader, F_SETLEASE, F_RDLCK) == -1 && errno == EAGAIN);
    CHECK(fcntl(writer, F_SETLEASE, F_WRLCK) == -1 && errno == EAGAIN);
    CHECK(close(reader) == 0);
    CHECK(fcntl(writer, F_SETLEASE, F_WRLCK) == 0);
    CHECK(fcntl(writer, F_GETLEASE) == F_WRLCK);
    CHECK(fcntl(writer, F_SETLEASE, F_UNLCK) == 0);
    CHECK(close(writer) == 0);
}

static void write_lease_downgrade(void)
{
    int fd = open_file(O_RDONLY);
    CHECK(fcntl(fd, F_SETLEASE, F_WRLCK) == 0);
    CHECK(open(path, O_RDONLY | O_NONBLOCK) == -1 && errno == EAGAIN);
    expect_break();
    CHECK(fcntl(fd, F_GETLEASE) == F_RDLCK);
    CHECK(open(path, O_RDONLY | O_NONBLOCK) == -1 && errno == EAGAIN);
    expect_no_break();
    CHECK(fcntl(fd, F_SETLEASE, F_RDLCK) == 0);
    int other = open_file(O_RDONLY | O_NONBLOCK);
    CHECK(close(other) == 0);
    CHECK(fcntl(fd, F_SETLEASE, F_UNLCK) == 0);
    CHECK(fcntl(fd, F_GETLEASE) == F_UNLCK);
    CHECK(close(fd) == 0);
}

static void open_truncate_waits_for_lease(void)
{
    int fd = open_file(O_RDONLY);
    struct stat info;
    CHECK(fstat(fd, &info) == 0 && info.st_size == 1);
    CHECK(fcntl(fd, F_SETLEASE, F_RDLCK) == 0);

    CHECK(open(path, O_WRONLY | O_TRUNC | O_NONBLOCK) == -1 &&
          errno == EAGAIN);
    expect_break();
    CHECK(fstat(fd, &info) == 0 && info.st_size == 1);
    CHECK(fcntl(fd, F_GETLEASE) == F_UNLCK);
    CHECK(fcntl(fd, F_SETLEASE, F_UNLCK) == 0);
    CHECK(close(fd) == 0);
}

static void blocking_writer_resumes(void)
{
    int fd = open_file(O_RDONLY);
    CHECK(fcntl(fd, F_SETLEASE, F_RDLCK) == 0);
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
        alarm(5);
        CHECK(close(fd) == 0);
        int writer = open_file(O_WRONLY);
        CHECK(close(writer) == 0);
        _exit(0);
    }
    expect_break();
    int status;
    CHECK(waitpid(child, &status, WNOHANG) == 0);
    CHECK(fcntl(fd, F_SETLEASE, F_UNLCK) == 0);
    expect_child_success(child);
    CHECK(close(fd) == 0);
}

static void on_signal(int sig)
{
    (void)sig;
}

static void blocking_writer_interrupted(void)
{
    int fd = open_file(O_RDONLY);
    CHECK(fcntl(fd, F_SETLEASE, F_RDLCK) == 0);
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
        alarm(5);
        struct sigaction action = {.sa_handler = on_signal};
        CHECK(sigemptyset(&action.sa_mask) == 0);
        CHECK(sigaction(SIGUSR1, &action, NULL) == 0);
        CHECK(close(fd) == 0);
        CHECK(open(path, O_WRONLY) == -1 && errno == EINTR);
        _exit(0);
    }
    expect_break();
    CHECK(kill(child, SIGUSR1) == 0);
    expect_child_success(child);
    CHECK(fcntl(fd, F_SETLEASE, F_UNLCK) == 0);
    CHECK(close(fd) == 0);
}

static void truncate_syscall_waits_for_release(void)
{
    int fd = open_file(O_RDONLY);
    CHECK(fcntl(fd, F_SETLEASE, F_RDLCK) == 0);
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
        alarm(5);
        CHECK(close(fd) == 0);
        CHECK(truncate(path, 0) == 0);
        _exit(0);
    }
    expect_break();
    struct stat info;
    CHECK(fstat(fd, &info) == 0 && info.st_size == 1);
    CHECK(fcntl(fd, F_SETLEASE, F_UNLCK) == 0);
    expect_child_success(child);
    CHECK(fstat(fd, &info) == 0 && info.st_size == 0);
    CHECK(close(fd) == 0);
}

static void remove_test_file(void)
{
    if (path[0] != '\0')
        (void)unlink(path);
}

int main(void)
{
    const char *tmp = getenv("TMPDIR");
    if (!tmp)
        tmp = "/tmp";
    int len = snprintf(path, sizeof(path), "%s/ltp-file-lease-XXXXXX", tmp);
    CHECK(len > 0 && (size_t)len < sizeof(path));
    int fd = mkstemp(path);
    CHECK(fd >= 0);
    CHECK(atexit(remove_test_file) == 0);
    CHECK(write(fd, "L", 1) == 1 && close(fd) == 0);
    CHECK(sigemptyset(&break_signals) == 0);
    CHECK(sigaddset(&break_signals, SIGIO) == 0);
    CHECK(sigprocmask(SIG_BLOCK, &break_signals, NULL) == 0);
    alarm(14);
    read_lease_lifetime();
    lease_admission_conflicts();
    write_lease_downgrade();
    open_truncate_waits_for_lease();
    blocking_writer_resumes();
    blocking_writer_interrupted();
    truncate_syscall_waits_for_release();
    puts("FILE_LEASE_COMPAT_PASS cases=7");
    return 0;
}
