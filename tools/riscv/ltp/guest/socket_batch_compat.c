// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>

#ifndef F_DUPFD_QUERY
#define F_DUPFD_QUERY 1027
#endif

#define CHECK(condition)                                                     \
    do {                                                                     \
        if (!(condition)) {                                                  \
            fprintf(stderr, "%s:%d: %s (errno=%d)\n", __func__, __LINE__,     \
                    #condition, errno);                                      \
            exit(1);                                                         \
        }                                                                    \
    } while (0)

static void receive_available_batch(void)
{
    int sv[2];
    char data[3] = {0};
    struct mmsghdr batch[3] = {0};
    struct iovec iov[3];
    struct timespec timeout = {.tv_sec = 2};

    CHECK(socketpair(AF_UNIX, SOCK_DGRAM, 0, sv) == 0);
    for (size_t i = 0; i < 3; ++i) {
        iov[i] = (struct iovec){.iov_base = &data[i], .iov_len = 1};
        batch[i].msg_hdr.msg_iov = &iov[i];
        batch[i].msg_hdr.msg_iovlen = 1;
        batch[i].msg_len = 123;
    }

    CHECK(recvmmsg(sv[1], batch, 3, MSG_DONTWAIT, NULL) == -1 &&
          errno == EAGAIN);
    CHECK(send(sv[0], "A", 1, 0) == 1);
    CHECK(send(sv[0], "B", 1, 0) == 1);
    CHECK(recvmmsg(sv[1], batch, 3, MSG_WAITFORONE, &timeout) == 2);
    CHECK(batch[0].msg_len == 1 && batch[1].msg_len == 1);
    CHECK(batch[2].msg_len == 123 && memcmp(data, "AB", 2) == 0);
    CHECK(timeout.tv_sec >= 0 && timeout.tv_sec < 2 &&
          timeout.tv_nsec >= 0 && timeout.tv_nsec < 1000000000L);

    CHECK(fcntl(sv[1], F_SETFL, O_NONBLOCK) == 0);
    CHECK(send(sv[0], "C", 1, 0) == 1);
    CHECK(recvmmsg(sv[1], batch, 3, 0, NULL) == 1 && data[0] == 'C');
    CHECK(recvmmsg(sv[1], batch, 3, 0, NULL) == -1 && errno == EAGAIN);
    CHECK(close(sv[0]) == 0 && close(sv[1]) == 0);
}

static void send_success_before_invalid_entry(void)
{
    int sv[2];
    char output;
    struct iovec first = {.iov_base = "X", .iov_len = 1};
    struct iovec last = {.iov_base = "Y", .iov_len = 1};
    struct mmsghdr batch[3] = {
        {.msg_hdr = {.msg_iov = &first, .msg_iovlen = 1}},
        {.msg_hdr = {.msg_iov = NULL, .msg_iovlen = 1}, .msg_len = 123},
        {.msg_hdr = {.msg_iov = &last, .msg_iovlen = 1}, .msg_len = 123},
    };

    CHECK(socketpair(AF_UNIX, SOCK_DGRAM, 0, sv) == 0);
    CHECK(sendmmsg(sv[0], batch, 3, MSG_DONTWAIT) == 1);
    CHECK(batch[0].msg_len == 1 && batch[1].msg_len == 123 &&
          batch[2].msg_len == 123);
    CHECK(recv(sv[1], &output, 1, MSG_DONTWAIT) == 1 && output == 'X');
    CHECK(recv(sv[1], &output, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);
    CHECK(close(sv[0]) == 0 && close(sv[1]) == 0);
}

static void stop_at_short_stream_write(void)
{
    int sv[2];
    int sndbuf = 4096;
    size_t size = 1024 * 1024;
    void *data = calloc(1, size);
    struct iovec iov = {.iov_base = data, .iov_len = size};
    struct mmsghdr batch[2] = {
        {.msg_hdr = {.msg_iov = &iov, .msg_iovlen = 1}},
        {.msg_len = 123},
    };

    CHECK(data != NULL);
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
    CHECK(setsockopt(sv[0], SOL_SOCKET, SO_SNDBUF, &sndbuf, sizeof(sndbuf)) ==
          0);
    CHECK(sendmmsg(sv[0], batch, 2, MSG_DONTWAIT) == 1);
    CHECK(batch[0].msg_len > 0 && batch[0].msg_len < size);
    CHECK(batch[1].msg_len == 123);
    free(data);
    CHECK(close(sv[0]) == 0 && close(sv[1]) == 0);
}

static void receive_descriptor(int flags)
{
    int sv[2], pipefd[2], received_fd = -1;
    char sent = 'F', received = 0;
    union {
        struct cmsghdr align;
        char bytes[CMSG_SPACE(sizeof(int))];
    } send_control = {0}, recv_control = {0};
    struct iovec send_iov = {.iov_base = &sent, .iov_len = 1};
    struct iovec recv_iov = {.iov_base = &received, .iov_len = 1};
    struct msghdr send_header = {
        .msg_iov = &send_iov,
        .msg_iovlen = 1,
        .msg_control = send_control.bytes,
        .msg_controllen = sizeof(send_control.bytes),
    };
    struct mmsghdr batch = {.msg_hdr = {
        .msg_iov = &recv_iov,
        .msg_iovlen = 1,
        .msg_control = recv_control.bytes,
        .msg_controllen = sizeof(recv_control.bytes),
    }};

    CHECK(socketpair(AF_UNIX, SOCK_DGRAM, 0, sv) == 0);
    CHECK(pipe(pipefd) == 0);
    struct cmsghdr *cmsg = CMSG_FIRSTHDR(&send_header);
    CHECK(cmsg != NULL);
    cmsg->cmsg_level = SOL_SOCKET;
    cmsg->cmsg_type = SCM_RIGHTS;
    cmsg->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(cmsg), &pipefd[0], sizeof(int));
    CHECK(sendmsg(sv[0], &send_header, 0) == 1);
    CHECK(recvmmsg(sv[1], &batch, 1, flags, NULL) == 1);
    CHECK(batch.msg_len == 1 && received == sent);
    cmsg = CMSG_FIRSTHDR(&batch.msg_hdr);
    CHECK(cmsg && cmsg->cmsg_level == SOL_SOCKET &&
          cmsg->cmsg_type == SCM_RIGHTS && cmsg->cmsg_len == CMSG_LEN(sizeof(int)));
    memcpy(&received_fd, CMSG_DATA(cmsg), sizeof(received_fd));
    CHECK(fcntl(received_fd, F_GETFD) ==
          ((flags & MSG_CMSG_CLOEXEC) ? FD_CLOEXEC : 0));
    CHECK(close(received_fd) == 0);
    CHECK(close(pipefd[0]) == 0 && close(pipefd[1]) == 0);
    CHECK(close(sv[0]) == 0 && close(sv[1]) == 0);
}

static void distinguish_path_only_fd(void)
{
    int path = open("/", O_PATH | O_CLOEXEC);
    int dir = open("/", O_RDONLY | O_DIRECTORY | O_CLOEXEC);

    CHECK(path >= 0 && dir >= 0);
    CHECK(accept(path, NULL, NULL) == -1 && errno == EBADF);
    CHECK(accept(dir, NULL, NULL) == -1 && errno == ENOTSOCK);
    CHECK(close(path) == 0 && close(dir) == 0);
}

static void query_open_file_description(void)
{
    int fd = open("/", O_PATH | O_CLOEXEC);
    int separate = open("/", O_PATH | O_CLOEXEC);
    CHECK(fd >= 0 && separate >= 0);
    int alias = fcntl(fd, F_DUPFD_CLOEXEC, 0);
    CHECK(alias >= 0);
    CHECK(fcntl(alias, F_GETFD) == FD_CLOEXEC);
    CHECK(fcntl(fd, F_DUPFD_QUERY, alias) == 1);
    CHECK(fcntl(fd, F_DUPFD_QUERY, separate) == 0);
    CHECK(fcntl(alias, F_DUPFD_QUERY, alias) == 1);
    CHECK(close(alias) == 0);
    CHECK(fcntl(fd, F_DUPFD_QUERY, alias) == -1 && errno == EBADF);
    CHECK(fcntl(-1, F_DUPFD_QUERY, fd) == -1 && errno == EBADF);
    CHECK(close(fd) == 0 && close(separate) == 0);
}

int main(void)
{
    alarm(8);
    receive_available_batch();
    send_success_before_invalid_entry();
    stop_at_short_stream_write();
    receive_descriptor(0);
    receive_descriptor(MSG_CMSG_CLOEXEC);
    distinguish_path_only_fd();
    query_open_file_description();
    puts("SOCKET_BATCH_COMPAT_PASS cases=7");
    return 0;
}
