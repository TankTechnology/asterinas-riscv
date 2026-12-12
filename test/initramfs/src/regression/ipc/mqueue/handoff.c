// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <mqueue.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { perror(#x); exit(2); } } while (0)

static void wait_for_sleep(pid_t pid)
{
    char path[80], buf[1024];
    snprintf(path, sizeof(path), "/proc/%d/stat", pid);
    for (int i = 0; i < 1000; i++) {
        FILE *fp = fopen(path, "r");
        CHECK(fp && fgets(buf, sizeof(buf), fp));
        fclose(fp);
        char *after = strrchr(buf, ')');
        CHECK(after);
        if (after[2] == 'S')
            return;
        usleep(1000);
    }
    fputs("child did not reach interruptible sleep\n", stderr);
    exit(2);
}

int main(void)
{
    char name[60];
    struct mq_attr attr = { .mq_maxmsg = 1, .mq_msgsize = 1 };
    cpu_set_t set;
    CHECK(!sched_getaffinity(0, sizeof(set), &set));
    int cpu = 0;
    while (cpu < CPU_SETSIZE && !CPU_ISSET(cpu, &set))
        cpu++;
    CHECK(cpu < CPU_SETSIZE);
    CPU_ZERO(&set);
    CPU_SET(cpu, &set);
    CHECK(!sched_setaffinity(0, sizeof(set), &set));
    snprintf(name, sizeof(name), "/mq-handoff-%d", getpid());
    mqd_t block = mq_open(name, O_CREAT | O_EXCL | O_RDWR, 0600, &attr);
    CHECK(block != -1);
    mqd_t other = mq_open(name, O_NONBLOCK | O_RDWR);
    CHECK(other != -1 && !mq_unlink(name));
    unsigned stolen[2] = {0};
    for (int writer = 0; writer <= 1; writer++) {
        for (int i = 0; i < 12; i++) {
            int ready[2], status;
            char data;
            CHECK(!pipe(ready));
            if (writer)
                CHECK(!mq_send(other, "X", 1, 0));
            pid_t pid = fork();
            CHECK(pid >= 0);
            if (!pid) {
                alarm(4);
                if (write(ready[1], ".", 1) != 1)
                    _exit(3);
                if (writer)
                    _exit(mq_send(block, "C", 1, 0) != 0);
                _exit(mq_receive(block, &data, 1, NULL) != 1 || (data != 'A' && data != 'R'));
            }
            close(ready[1]);
            CHECK(read(ready[0], &data, 1) == 1);
            close(ready[0]);
            wait_for_sleep(pid);
            if (!writer) {
                CHECK(!mq_send(other, "A", 1, 0));
                if (mq_receive(other, &data, 1, NULL) == 1) {
                    CHECK(data == 'A');
                    stolen[0]++;
                    CHECK(!mq_send(other, "R", 1, 0));
                } else {
                    CHECK(errno == EAGAIN);
                }
            } else {
                CHECK(mq_receive(other, &data, 1, NULL) == 1 && data == 'X');
                if (!mq_send(other, "B", 1, 0)) {
                    stolen[1]++;
                    CHECK(mq_receive(block, &data, 1, NULL) == 1 && data == 'B');
                } else {
                    CHECK(errno == EAGAIN);
                }
                CHECK(mq_receive(block, &data, 1, NULL) == 1 && data == 'C');
            }
            CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
        }
    }
    printf("uid=%d cpu=%d trials=12 receiver_stolen=%u sender_slot_stolen=%u\n",
           getuid(), cpu, stolen[0], stolen[1]);
    return !!(stolen[0] || stolen[1]);
}
