// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { fprintf(stderr, "line=%d errno=%d\n", __LINE__, errno); return 1; } } while (0)
#define ERROR(call, err) do { errno = 0; CHECK((call) == -1 && errno == (err)); } while (0)

static sigset_t signals;
static int receive(int sig, int fd)
{
    siginfo_t info; struct timespec deadline = {2, 0};
    CHECK(sigtimedwait(&signals, &info, &deadline) == sig);
    if (sig != SIGIO) CHECK(info.si_code == POLL_IN && info.si_fd == fd && (info.si_band & POLLIN));
    return 0;
}

static int ownership(void)
{
    int fds[2]; CHECK(pipe2(fds, O_CLOEXEC) == 0);
    CHECK(fcntl(fds[0], F_GETSIG) == 0);
    struct f_owner_ex owner;
    CHECK(fcntl(fds[0], F_GETOWN_EX, &owner) == 0 && owner.type == F_OWNER_TID && owner.pid == 0);
    CHECK(fcntl(fds[0], F_SETFL, O_ASYNC | O_NONBLOCK) == 0);
    CHECK(fcntl(fds[0], F_SETSIG, SIGUSR1) == 0);
    for (int kind = F_OWNER_TID; kind <= F_OWNER_PGRP; kind++) {
        owner = (struct f_owner_ex){kind, kind == F_OWNER_PGRP ? getpgrp() : getpid()};
        CHECK(fcntl(fds[0], F_SETOWN_EX, &owner) == 0);
        struct f_owner_ex got;
        CHECK(fcntl(fds[0], F_GETOWN_EX, &got) == 0 && got.type == owner.type && got.pid == owner.pid);
        CHECK(fcntl(fds[0], F_GETOWN) == (kind == F_OWNER_PGRP ? -owner.pid : owner.pid));
        CHECK(write(fds[1], "x", 1) == 1 && receive(SIGUSR1, fds[0]) == 0);
        char c; CHECK(read(fds[0], &c, 1) == 1);
    }
    CHECK(fcntl(fds[0], F_SETOWN, getpid()) == 0);
    CHECK(fcntl(fds[0], F_SETSIG, 0) == 0);
    CHECK(write(fds[1], "x", 1) == 1 && receive(SIGIO, fds[0]) == 0);
    close(fds[0]); close(fds[1]); return 0;
}

static int duplicate_and_disable(void)
{
    int fds[2]; CHECK(pipe(fds) == 0); int duplicate = dup(fds[0]); CHECK(duplicate >= 0);
    CHECK(fcntl(fds[0], F_SETFL, O_ASYNC | O_NONBLOCK) == 0);
    CHECK(fcntl(duplicate, F_SETOWN, getpid()) == 0);
    CHECK(fcntl(duplicate, F_SETSIG, SIGUSR1) == 0 && fcntl(fds[0], F_GETSIG) == SIGUSR1);
    CHECK(fcntl(duplicate, F_SETFL, O_ASYNC | O_NONBLOCK) == 0);
    CHECK(write(fds[1], "x", 1) == 1 && receive(SIGUSR1, fds[0]) == 0);
    char c; CHECK(read(fds[0], &c, 1) == 1);
    CHECK(fcntl(duplicate, F_SETFL, O_NONBLOCK) == 0);
    CHECK(write(fds[1], "x", 1) == 1);
    struct timespec deadline = {0, 100000000};
    ERROR(sigtimedwait(&signals, NULL, &deadline), EAGAIN);
    CHECK(read(fds[0], &c, 1) == 1);
    close(fds[0]); close(duplicate); close(fds[1]); return 0;
}

static int invalid_owner(void)
{
    int fds[2]; CHECK(pipe(fds) == 0);
    struct f_owner_ex owner = {.type = -1, .pid = getpid()};
    ERROR(fcntl(fds[0], F_SETOWN_EX, &owner), EINVAL);
    owner.type = F_OWNER_PID; owner.pid = -1;
    ERROR(fcntl(fds[0], F_SETOWN_EX, &owner), ESRCH);
    owner.pid = 0x3fffffff;
    ERROR(fcntl(fds[0], F_SETOWN_EX, &owner), ESRCH);
    ERROR(fcntl(fds[0], F_SETSIG, 65), EINVAL);
    ERROR(fcntl(fds[0], F_SETSIG, -1), EINVAL);
    ERROR(fcntl(fds[0], F_GETOWN_EX, NULL), EFAULT);
    ERROR(fcntl(fds[0], F_SETOWN_EX, NULL), EFAULT);
    CHECK(fcntl(fds[0], F_GETOWN) == 0 && fcntl(fds[0], F_GETSIG) == 0);
    close(fds[0]); close(fds[1]); return 0;
}

static int owner_credentials(void)
{
    int fds[2]; CHECK(pipe(fds) == 0); pid_t parent = getpid();
    pid_t child = fork(); CHECK(child >= 0);
    if (child == 0) {
        CHECK(setuid(65534) == 0);
        struct f_owner_ex owner = {.type = F_OWNER_PID, .pid = parent};
        CHECK(fcntl(fds[0], F_SETOWN_EX, &owner) == 0);
        CHECK(fcntl(fds[0], F_SETSIG, SIGUSR1) == 0);
        CHECK(fcntl(fds[0], F_SETFL, O_ASYNC) == 0);
        CHECK(write(fds[1], "x", 1) == 1); _exit(0);
    }
    int status; CHECK(waitpid(child, &status, 0) == child && status == 0);
    char c; CHECK(read(fds[0], &c, 1) == 1);
    struct timespec deadline = {0, 100000000};
    ERROR(sigtimedwait(&signals, NULL, &deadline), EAGAIN);
    close(fds[0]); close(fds[1]); return 0;
}

static pthread_barrier_t ready, send_event;
static pid_t owner_tid;
static int thread_result, async_fd;
static void *owner_thread(void *unused)
{
    (void)unused; owner_tid = syscall(SYS_gettid);
    pthread_barrier_wait(&ready); pthread_barrier_wait(&send_event);
    thread_result = receive(SIGUSR1, async_fd); return NULL;
}
static int thread_delivery(void)
{
    int fds[2]; CHECK(pipe(fds) == 0); async_fd = fds[0];
    CHECK(pthread_barrier_init(&ready, NULL, 2) == 0 && pthread_barrier_init(&send_event, NULL, 2) == 0);
    pthread_t thread; CHECK(pthread_create(&thread, NULL, owner_thread, NULL) == 0);
    pthread_barrier_wait(&ready);
    struct f_owner_ex owner = {.type = F_OWNER_TID, .pid = owner_tid};
    CHECK(fcntl(fds[0], F_SETOWN_EX, &owner) == 0 && fcntl(fds[0], F_SETSIG, SIGUSR1) == 0);
    CHECK(fcntl(fds[0], F_SETFL, O_ASYNC) == 0 && write(fds[1], "x", 1) == 1);
    pthread_barrier_wait(&send_event);
    struct timespec zero = {0}; ERROR(sigtimedwait(&signals, NULL, &zero), EAGAIN);
    CHECK(pthread_join(thread, NULL) == 0 && thread_result == 0);
    pthread_barrier_destroy(&ready); pthread_barrier_destroy(&send_event);
    close(fds[0]); close(fds[1]); return 0;
}

static int realtime_fallback(void)
{
    int fds[2]; CHECK(pipe(fds) == 0);
    struct rlimit limit = {0, 0}; CHECK(setrlimit(RLIMIT_SIGPENDING, &limit) == 0);
    CHECK(fcntl(fds[0], F_SETOWN, getpid()) == 0 && fcntl(fds[0], F_SETSIG, SIGRTMIN) == 0);
    CHECK(fcntl(fds[0], F_SETFL, O_ASYNC) == 0 && write(fds[1], "x", 1) == 1);
    CHECK(receive(SIGIO, fds[0]) == 0);
    close(fds[0]); close(fds[1]); return 0;
}

static int lock_fd(int fd, int command, int type, int offset)
{
    struct flock lock = {.l_type = type, .l_whence = SEEK_SET, .l_start = offset, .l_len = 1};
    return fcntl(fd, command, &lock);
}
static int temporary_file(void)
{
    char name[] = "/tmp/fd-lock-XXXXXX"; int fd = mkstemp(name);
    if (fd >= 0) { unlink(name); }
    return fd;
}

static int cycle(int files, int participants)
{
    int fd[3], start[2][2], result[2][2];
    for (int i = 0; i < files; i++) { fd[i] = temporary_file(); CHECK(fd[i] >= 0); }
    for (int i = 0; i < participants - 1; i++) CHECK(pipe(start[i]) == 0 && pipe(result[i]) == 0);
    CHECK(lock_fd(fd[0], F_SETLK, F_WRLCK, 0) == 0);
    pid_t children[2];
    for (int i = 1; i < participants; i++) {
        children[i - 1] = fork(); CHECK(children[i - 1] >= 0);
        if (children[i - 1] == 0) {
            CHECK(lock_fd(fd[files == 1 ? 0 : i], F_SETLK, F_WRLCK, files == 1 ? i : 0) == 0);
            CHECK(write(result[i - 1][1], "x", 1) == 1); char c;
            CHECK(read(start[i - 1][0], &c, 1) == 1);
            int next = (i + 1) % participants;
            int rc = lock_fd(fd[files == 1 ? 0 : next], F_SETLKW, F_WRLCK, files == 1 ? next : 0);
            int error = rc == 0 ? 0 : errno;
            for (int j = 0; j < files; j++) close(fd[j]);
            CHECK(write(result[i - 1][1], &error, sizeof(error)) == sizeof(error));
            _exit(error == 0 || error == EDEADLK ? 0 : 1);
        }
    }
    for (int i = 0; i < participants - 1; i++) { char c; CHECK(read(result[i][0], &c, 1) == 1); }
    for (int i = 0; i < participants - 1; i++) CHECK(write(start[i][1], "x", 1) == 1);
    int rc = lock_fd(fd[files == 1 ? 0 : 1], F_SETLKW, F_WRLCK, files == 1 ? 1 : 0);
    int error = rc == 0 ? 0 : errno, deadlocks = error == EDEADLK;
    CHECK(error == 0 || error == EDEADLK);
    for (int i = 0; i < files; i++) close(fd[i]);
    for (int i = 0; i < participants - 1; i++) {
        CHECK(read(result[i][0], &error, sizeof(error)) == sizeof(error)); deadlocks += error == EDEADLK;
        int status; CHECK(waitpid(children[i], &status, 0) == children[i] && status == 0);
        close(start[i][0]); close(start[i][1]); close(result[i][0]); close(result[i][1]);
    }
    CHECK(deadlocks == 1); return 0;
}
static int same_file_cycle(void) { return cycle(1, 2); }
static int cross_file_cycle(void) { return cycle(2, 2); }
static int three_owner_cycle(void) { return cycle(3, 3); }

static int ordinary_wait(void)
{
    int fd = temporary_file(), pipefd[2]; CHECK(fd >= 0 && pipe(pipefd) == 0);
    CHECK(lock_fd(fd, F_SETLK, F_WRLCK, 0) == 0);
    pid_t child = fork(); CHECK(child >= 0);
    if (child == 0) {
        CHECK(write(pipefd[1], "x", 1) == 1);
        CHECK(lock_fd(fd, F_SETLKW, F_WRLCK, 0) == 0); close(fd); _exit(0);
    }
    char c; CHECK(read(pipefd[0], &c, 1) == 1);
    CHECK(lock_fd(fd, F_SETLK, F_UNLCK, 0) == 0);
    int status; CHECK(waitpid(child, &status, 0) == child && status == 0);
    close(fd); close(pipefd[0]); close(pipefd[1]); return 0;
}

static void interrupt_handler(int signal_number) { (void)signal_number; }
static int interrupted_wait_cleanup(void)
{
    int first = temporary_file(), second = temporary_file(), ready_pipe[2], release_pipe[2];
    CHECK(first >= 0 && second >= 0 && pipe(ready_pipe) == 0 && pipe(release_pipe) == 0);
    CHECK(lock_fd(first, F_SETLK, F_WRLCK, 0) == 0);
    pid_t child = fork(); CHECK(child >= 0);
    if (child == 0) {
        struct sigaction action = {.sa_handler = interrupt_handler};
        sigemptyset(&action.sa_mask); CHECK(sigaction(SIGUSR2, &action, NULL) == 0);
        CHECK(lock_fd(second, F_SETLK, F_WRLCK, 0) == 0);
        CHECK(write(ready_pipe[1], "x", 1) == 1);
        int rc = lock_fd(first, F_SETLKW, F_WRLCK, 0), error = errno;
        CHECK(rc == -1 && error == EINTR);
        CHECK(write(ready_pipe[1], &error, sizeof(error)) == sizeof(error));
        char c; ssize_t bytes;
        do { bytes = read(release_pipe[0], &c, 1); } while (bytes == -1 && errno == EINTR);
        CHECK(bytes == 1);
        close(first); close(second); _exit(0);
    }
    char c; CHECK(read(ready_pipe[0], &c, 1) == 1);
    CHECK(fcntl(ready_pipe[0], F_SETFL, O_NONBLOCK) == 0);
    int error = 0, received = 0;
    for (int attempt = 0; attempt < 100 && !received; attempt++) {
        CHECK(kill(child, SIGUSR2) == 0);
        ssize_t bytes = read(ready_pipe[0], &error, sizeof(error));
        if (bytes == sizeof(error)) received = 1;
        else CHECK(bytes == -1 && errno == EAGAIN);
        if (!received) usleep(5000);
    }
    CHECK(received && error == EINTR);
    pid_t helper = fork(); CHECK(helper >= 0);
    if (helper == 0) { usleep(30000); _exit(write(release_pipe[1], "x", 1) != 1); }
    // A stale dependency from the interrupted child would falsely report
    // EDEADLK here. This must be an ordinary wait followed by successful wake.
    CHECK(lock_fd(second, F_SETLKW, F_WRLCK, 0) == 0);
    close(first); close(second);
    int status; CHECK(waitpid(child, &status, 0) == child && status == 0);
    CHECK(waitpid(helper, &status, 0) == helper && status == 0);
    close(ready_pipe[0]); close(ready_pipe[1]); close(release_pipe[0]); close(release_pipe[1]);
    return 0;
}

int main(int argc, char **argv)
{
    (void)argv; setbuf(stdout, NULL);
    sigemptyset(&signals); sigaddset(&signals, SIGUSR1); sigaddset(&signals, SIGIO); sigaddset(&signals, SIGRTMIN);
    CHECK(sigprocmask(SIG_BLOCK, &signals, NULL) == 0);
    int (*cases[])(void) = {ownership, duplicate_and_disable, invalid_owner, owner_credentials,
        thread_delivery, realtime_fallback, ordinary_wait, same_file_cycle, cross_file_cycle, three_owner_cycle, interrupted_wait_cleanup};
    int failed = 0, total = 0;
    for (unsigned i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
        if (argc > 1 && i == 5) continue;
        pid_t child = fork(); CHECK(child >= 0);
        if (child == 0) { CHECK(setsid() >= 0); alarm(8); _exit(cases[i]()); }
        int status; CHECK(waitpid(child, &status, 0) == child);
        kill(-child, SIGKILL); // Bound cleanup of descendants even if a case failed.
        printf("FD_LOCK_CASE index=%u status=%d passed=%d\n", i, status, status == 0);
        failed += status != 0; total++;
    }
    printf("FD_LOCK_DONE total=%d failed=%d\n", total, failed);
    return failed != 0;
}
