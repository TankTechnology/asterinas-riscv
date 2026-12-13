// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { fprintf(stderr, "line=%d errno=%d\n", __LINE__, errno); return 1; } } while (0)
#define ERROR(call, err) do { errno = 0; CHECK((call) == -1 && errno == (err)); } while (0)
struct attr { uint32_t size, policy; uint64_t flags; int32_t nice; uint32_t priority; uint64_t runtime, deadline, period; };

static int scheduler_ownership(void)
{
    struct sched_param p = {0};
    struct attr a = {.size = sizeof(a)};
    CHECK(seteuid(65534) == 0);
    ERROR(sched_setparam(getppid(), &p), EPERM);
    ERROR(sched_setscheduler(getppid(), SCHED_OTHER, &p), EPERM);
    ERROR(syscall(SYS_sched_setattr, getppid(), &a, 0), EPERM);
    CHECK(sched_setparam(0, &p) == 0);
    CHECK(sched_setscheduler(0, SCHED_OTHER, &p) == 0);
    return 0;
}

static int realtime_denied(void)
{
    struct sched_param p = {.sched_priority = 1};
    struct attr a = {.size = sizeof(a), .policy = SCHED_FIFO, .priority = 1};
    CHECK(setuid(65534) == 0);
    errno = 0;
    int rc = sched_setscheduler(0, SCHED_FIFO, &p), err = errno;
    // Restore immediately on a buggy kernel; never leave a spinning RT child.
    if (rc == 0) { p.sched_priority = 0; sched_setscheduler(0, SCHED_OTHER, &p); }
    CHECK(rc == -1 && err == EPERM);
    ERROR(syscall(SYS_sched_setattr, 0, &a, 0), EPERM);
    return 0;
}

static int realtime_roundtrip(void)
{
    struct sched_param p = {.sched_priority = 2}, got;
    CHECK(sched_setscheduler(0, SCHED_FIFO, &p) == 0);
    p.sched_priority = 3;
    CHECK(sched_setparam(0, &p) == 0);
    CHECK(sched_getparam(0, &got) == 0 && got.sched_priority == 3);
    p.sched_priority = 0;
    ERROR(sched_setparam(0, &p), EINVAL);
    CHECK(sched_setscheduler(0, SCHED_OTHER, &p) == 0);
    return 0;
}

static int realtime_limit(void)
{
    struct rlimit limit = {2, 2};
    struct sched_param p = {.sched_priority = 2}, got;
    CHECK(setrlimit(RLIMIT_RTPRIO, &limit) == 0 && setuid(65533) == 0);
    CHECK(sched_setscheduler(0, SCHED_RR, &p) == 0);
    CHECK(sched_getparam(0, &got) == 0 && got.sched_priority == 2);
    limit.rlim_cur = 0;
    CHECK(setrlimit(RLIMIT_RTPRIO, &limit) == 0);
    p.sched_priority = 1;
    CHECK(sched_setparam(0, &p) == 0);
    p.sched_priority = 2;
    ERROR(sched_setparam(0, &p), EPERM);
    p.sched_priority = 1;
    ERROR(sched_setscheduler(0, SCHED_FIFO, &p), EPERM);
    p.sched_priority = 0;
    CHECK(sched_setscheduler(0, SCHED_OTHER, &p) == 0);
    return 0;
}

static int pidfd_directory(void)
{
    sigset_t mask;
    sigemptyset(&mask); sigaddset(&mask, SIGUSR1);
    CHECK(sigprocmask(SIG_BLOCK, &mask, NULL) == 0);
    int fd = open("/proc/self", O_DIRECTORY | O_CLOEXEC);
    CHECK(fd >= 0);
    siginfo_t info = {.si_signo = SIGUSR1, .si_code = SI_QUEUE}, received;
    info.si_pid = getpid(); info.si_uid = getuid(); info.si_value.sival_int = 777;
    CHECK(syscall(SYS_pidfd_send_signal, fd, SIGUSR1, &info, 0) == 0);
    struct timespec zero = {0};
    CHECK(sigtimedwait(&mask, &received, &zero) == SIGUSR1);
    CHECK(received.si_code == SI_QUEUE && received.si_pid == getpid() &&
          received.si_uid == getuid() && received.si_value.sival_int == 777);
    ERROR(syscall(SYS_pidfd_send_signal, fd, 257, NULL, 0), EINVAL);
    ERROR(syscall(SYS_pidfd_send_signal, fd, SIGUSR2, &info, 0), EINVAL);
    CHECK(close(fd) == 0);
    return 0;
}

static int pidfd_lifetime(void)
{
    int pipefd[2]; CHECK(pipe(pipefd) == 0);
    pid_t child = fork(); CHECK(child >= 0);
    if (child == 0) { close(pipefd[1]); char c; _exit(read(pipefd[0], &c, 1) < 0); }
    close(pipefd[0]);
    char path[64]; snprintf(path, sizeof(path), "/proc/%d", child);
    int fd = open(path, O_DIRECTORY | O_CLOEXEC);
    int realfd = syscall(SYS_pidfd_open, child, 0);
    CHECK(fd >= 0 && realfd >= 0);
    CHECK(syscall(SYS_pidfd_send_signal, fd, 0, NULL, 0) == 0);
    close(pipefd[1]); int status; siginfo_t info;
    CHECK(waitid(P_PID, child, &info, WEXITED | WNOWAIT) == 0);
    CHECK(syscall(SYS_pidfd_send_signal, fd, 0, NULL, 0) == 0);
    CHECK(syscall(SYS_pidfd_send_signal, realfd, 0, NULL, 0) == 0);
    CHECK(waitpid(child, &status, 0) == child && status == 0);
    ERROR(syscall(SYS_pidfd_send_signal, fd, SIGUSR1, NULL, 0), ESRCH);
    ERROR(syscall(SYS_pidfd_send_signal, realfd, SIGUSR1, NULL, 0), ESRCH);
    close(fd); close(realfd); return 0;
}

static int queue_release(void)
{
    CHECK(setuid(65532) == 0);
    struct rlimit limit = {2, 2}; CHECK(setrlimit(RLIMIT_SIGPENDING, &limit) == 0);
    sigset_t mask; sigemptyset(&mask); sigaddset(&mask, SIGRTMIN);
    CHECK(sigprocmask(SIG_BLOCK, &mask, NULL) == 0);
    union sigval value = {.sival_int = 41};
    CHECK(sigqueue(getpid(), SIGRTMIN, value) == 0);
    CHECK(sigqueue(getpid(), SIGRTMIN, value) == 0);
    ERROR(sigqueue(getpid(), SIGRTMIN, value), EAGAIN);
    struct timespec zero = {0}; siginfo_t info;
    CHECK(sigtimedwait(&mask, &info, &zero) == SIGRTMIN && info.si_value.sival_int == 41);
    CHECK(sigqueue(getpid(), SIGRTMIN, value) == 0);
    CHECK(sigtimedwait(&mask, &info, &zero) == SIGRTMIN);
    CHECK(sigtimedwait(&mask, &info, &zero) == SIGRTMIN);
    ERROR(sigtimedwait(&mask, &info, &zero), EAGAIN);
    return 0;
}

static int queue_shared_process(void)
{
    CHECK(setuid(65531) == 0);
    struct rlimit limit = {2, 2}; CHECK(setrlimit(RLIMIT_SIGPENDING, &limit) == 0);
    sigset_t mask; sigemptyset(&mask); sigaddset(&mask, SIGRTMIN);
    CHECK(sigprocmask(SIG_BLOCK, &mask, NULL) == 0);
    int command[2], reply[2]; CHECK(pipe(command) == 0 && pipe(reply) == 0);
    pid_t child = fork(); CHECK(child >= 0);
    if (child == 0) {
        close(command[1]); close(reply[0]); char c;
        CHECK(read(command[0], &c, 1) == 1);
        struct timespec zero = {0}; siginfo_t info;
        CHECK(sigtimedwait(&mask, &info, &zero) == SIGRTMIN);
        CHECK(write(reply[1], "x", 1) == 1);
        CHECK(read(command[0], &c, 1) == 1);
        _exit(0); // Exit with one charged signal still pending.
    }
    close(command[0]); close(reply[1]);
    union sigval value = {.sival_int = 17};
    CHECK(sigqueue(child, SIGRTMIN, value) == 0);
    CHECK(sigqueue(child, SIGRTMIN, value) == 0);
    ERROR(sigqueue(getpid(), SIGRTMIN, value), EAGAIN);
    CHECK(write(command[1], "x", 1) == 1); char c;
    CHECK(read(reply[0], &c, 1) == 1);
    CHECK(sigqueue(getpid(), SIGRTMIN, value) == 0);
    CHECK(write(command[1], "x", 1) == 1);
    int status; CHECK(waitpid(child, &status, 0) == child && status == 0);
    CHECK(sigqueue(getpid(), SIGRTMIN, value) == 0);
    ERROR(sigqueue(getpid(), SIGRTMIN, value), EAGAIN);
    close(command[1]); close(reply[0]);
    return 0;
}

static pthread_barrier_t begin, end;
static int outcomes[4];
static void *queue_thread(void *arg)
{
    unsigned index = (unsigned)(uintptr_t)arg;
    pthread_barrier_wait(&begin);
    errno = 0;
    int rc = syscall(SYS_tgkill, getpid(), syscall(SYS_gettid), SIGRTMIN);
    outcomes[index] = rc == 0 ? 0 : (errno == EAGAIN ? 1 : 2);
    pthread_barrier_wait(&end);
    // pthread_join observes clear_child_tid, which can precede the kernel's
    // final pending-signal cleanup. Drain explicitly so this test measures
    // concurrent quota admission, not an undocumented exit ordering.
    if (rc == 0) {
        sigset_t mask; sigemptyset(&mask); sigaddset(&mask, SIGRTMIN);
        struct timespec zero = {0};
        if (sigtimedwait(&mask, NULL, &zero) != SIGRTMIN) outcomes[index] = 2;
    }
    return NULL;
}
static int queue_shared_threads(void)
{
    CHECK(setuid(65530) == 0);
    struct rlimit limit = {3, 3}; CHECK(setrlimit(RLIMIT_SIGPENDING, &limit) == 0);
    sigset_t mask; sigemptyset(&mask); sigaddset(&mask, SIGRTMIN);
    CHECK(sigprocmask(SIG_BLOCK, &mask, NULL) == 0);
    CHECK(pthread_barrier_init(&begin, NULL, 4) == 0 && pthread_barrier_init(&end, NULL, 4) == 0);
    pthread_t workers[4];
    for (unsigned i = 0; i < 4; i++) CHECK(pthread_create(&workers[i], NULL, queue_thread, (void *)(uintptr_t)i) == 0);
    for (unsigned i = 0; i < 4; i++) CHECK(pthread_join(workers[i], NULL) == 0);
    int success = 0, again = 0;
    for (unsigned i = 0; i < 4; i++) { success += outcomes[i] == 0; again += outcomes[i] == 1; }
    CHECK(success == 3 && again == 1);
    union sigval value = {0};
    for (unsigned i = 0; i < 3; i++) CHECK(sigqueue(getpid(), SIGRTMIN, value) == 0);
    ERROR(sigqueue(getpid(), SIGRTMIN, value), EAGAIN);
    CHECK(pthread_barrier_destroy(&begin) == 0 && pthread_barrier_destroy(&end) == 0);
    return 0;
}

static int ignored_signal(void)
{
    struct rlimit limit = {0, 0}; CHECK(setrlimit(RLIMIT_SIGPENDING, &limit) == 0);
    CHECK(signal(SIGRTMIN, SIG_IGN) != SIG_ERR);
    CHECK(syscall(SYS_tgkill, getpid(), syscall(SYS_gettid), SIGRTMIN) == 0);
    return 0;
}

int main(int argc, char **argv)
{
    (void)argv;
    int (*cases[])(void) = {scheduler_ownership, realtime_denied, realtime_roundtrip,
        realtime_limit, pidfd_directory, pidfd_lifetime, queue_release, queue_shared_process, queue_shared_threads, ignored_signal};
    // Native tests avoid granting RT privileges and filling signal queues.
    int failed = 0, total = 0;
    setbuf(stdout, NULL);
    for (unsigned i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
        if (argc > 1 && (i == 2 || i == 3 || i == 6 || i == 7 || i == 8)) continue;
        pid_t child = fork(); if (child < 0) return 2;
        if (child == 0) { alarm(8); _exit(cases[i]()); }
        int status; if (waitpid(child, &status, 0) != child) return 2;
        printf("SIGNAL_SCHED_CASE index=%u status=%d passed=%d\n", i, status, status == 0);
        total++; failed += status != 0;
    }
    printf("SIGNAL_SCHED_DONE total=%d failed=%d\n", total, failed);
    return failed != 0;
}
