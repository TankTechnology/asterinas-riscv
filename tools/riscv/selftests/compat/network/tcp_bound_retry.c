// SPDX-License-Identifier: MPL-2.0
// Localhost-only smoke check. The retry mode requires a QEMU-only fault build.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <linux/rtnetlink.h>
#include <net/if.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(cond)                                                                      \
    do {                                                                                 \
        if (!(cond)) {                                                                   \
            fprintf(stderr, "line %d: %s errno=%d\n", __LINE__, #cond, errno);           \
            exit(1);                                                                     \
        }                                                                                \
    } while (0)

static struct sockaddr_in endpoint(int fd)
{
    struct sockaddr_in name = {0};
    socklen_t len = sizeof(name);
    CHECK(getsockname(fd, (struct sockaddr *)&name, &len) == 0);
    CHECK(len == sizeof(name) && name.sin_family == AF_INET &&
          name.sin_addr.s_addr == htonl(INADDR_LOOPBACK) && name.sin_port != 0);
    return name;
}

static int bound_socket(unsigned short port)
{
    const struct sockaddr_in local = {.sin_family = AF_INET,
                                      .sin_port = port,
                                      .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    int fd = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
    CHECK(fd >= 0);
    CHECK(bind(fd, (const struct sockaddr *)&local, sizeof(local)) == 0);
    return fd;
}

static void private_loopback(void)
{
    CHECK(unshare(CLONE_NEWNET) == 0);
    struct ifreq req = {.ifr_name = "lo"};
    int fd = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    CHECK(fd >= 0);
    CHECK(ioctl(fd, SIOCGIFFLAGS, &req) == 0);
    CHECK(!(req.ifr_flags & IFF_UP));
    CHECK(ioctl(fd, SIOCGIFINDEX, &req) == 0);
    CHECK(req.ifr_ifindex == 1);
    int rtnl = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_ROUTE);
    CHECK(rtnl >= 0);
    struct sockaddr_nl kernel = {.nl_family = AF_NETLINK};
    CHECK(bind(rtnl, (struct sockaddr *)&kernel, sizeof(kernel)) == 0);
    struct {
        struct nlmsghdr header;
        struct ifinfomsg link;
    } change = {.header = {.nlmsg_len = sizeof(change),
                           .nlmsg_type = RTM_NEWLINK,
                           .nlmsg_flags = NLM_F_REQUEST | NLM_F_ACK,
                           .nlmsg_seq = 1},
                .link = {.ifi_index = req.ifr_ifindex,
                         .ifi_flags = IFF_UP,
                         .ifi_change = IFF_UP}};
    CHECK(sendto(rtnl, &change, sizeof(change), 0, (struct sockaddr *)&kernel,
                 sizeof(kernel)) == sizeof(change));
    struct {
        struct nlmsghdr header;
        struct nlmsgerr error;
    } reply;
    CHECK(recv(rtnl, &reply, sizeof(reply), 0) == sizeof(reply));
    CHECK(reply.header.nlmsg_type == NLMSG_ERROR &&
          reply.header.nlmsg_seq == change.header.nlmsg_seq && reply.error.error == 0);
    CHECK(close(rtnl) == 0);
    CHECK(ioctl(fd, SIOCGIFFLAGS, &req) == 0 && (req.ifr_flags & IFF_UP));
    CHECK(close(fd) == 0);
}

int main(int argc, char **argv)
{
    const char *mode = argc > 1 ? argv[1] : "normal";
    int inject = !strcmp(mode, "retry");
    int isolated = !strcmp(mode, "netns");
    CHECK(argc <= 2 && (!strcmp(mode, "normal") || inject || isolated));
    alarm(12);
    for (int i = 0; i < 8; ++i) {
        if (isolated) {
            pid_t pid = fork();
            CHECK(pid >= 0);
            if (pid) {
                int status;
                CHECK(waitpid(pid, &status, 0) == pid);
                CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
                continue;
            }
            alarm(6);
            private_loopback();
        }
        int listener = bound_socket(0);
        struct sockaddr_in target = endpoint(listener);
        if (i == 0 && inject) {
            CHECK(listen(listener, 2) == -1 && errno == ENOBUFS);
            CHECK(endpoint(listener).sin_port == target.sin_port);
        }
        CHECK(listen(listener, 2) == 0);
        int c = bound_socket(0);
        struct sockaddr_in client = endpoint(c);
        if (i == 0 && inject) {
            CHECK(connect(c, (struct sockaddr *)&target, sizeof(target)) == -1 &&
                  errno == ENOBUFS);
            CHECK(endpoint(c).sin_port == client.sin_port);
        }
        CHECK(connect(c, (struct sockaddr *)&target, sizeof(target)) == 0);
        CHECK(endpoint(c).sin_port == client.sin_port);
        struct sockaddr_in peer;
        socklen_t len = sizeof(peer);
        int s = accept(listener, (struct sockaddr *)&peer, &len);
        CHECK(s >= 0 && peer.sin_port == client.sin_port);
        unsigned char out = i + 1, in = 0;
        CHECK(write(c, &out, 1) == 1 && read(s, &in, 1) == 1 && in == out);
        CHECK(shutdown(c, SHUT_WR) == 0 && read(s, &in, 1) == 0);
        CHECK(close(s) == 0 && read(c, &in, 1) == 0);
        CHECK(close(c) == 0 && close(listener) == 0);
        int again = bound_socket(target.sin_port);
        CHECK(listen(again, 2) == 0 && close(again) == 0);
        if (isolated)
            _exit(0);
    }
    alarm(0);
    printf("TCP_BIND_RETRY_PASS mode=%s rounds=8\n", mode);
    return 0;
}
