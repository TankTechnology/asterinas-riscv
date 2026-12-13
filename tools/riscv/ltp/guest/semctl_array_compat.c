// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/sem.h>
#include <sys/wait.h>
#include <unistd.h>

union semun {
    int val;
    unsigned short *array;
};

static int id = -1;

static void remove_set(void)
{
    if (id >= 0)
        assert(semctl(id, 0, IPC_RMID) == 0);
}

static void expect_values(unsigned short first, unsigned short second)
{
    unsigned short values[2] = { 0xffff, 0xffff };
    assert(semctl(id, 0, GETALL, (union semun){ .array = values }) == 0);
    assert(values[0] == first && values[1] == second);
}

int main(void)
{
    assert(atexit(remove_set) == 0);
    id = semget(IPC_PRIVATE, 2, 0600);
    assert(id >= 0);
    expect_values(0, 0);
    unsigned short invalid[2] = { 1, 32768 };
    assert(semctl(id, 0, SETALL, (union semun){ .array = invalid }) == -1);
    assert(errno == ERANGE);
    expect_values(0, 0);

    pid_t child = fork();
    assert(child >= 0);
    if (child == 0) {
        struct sembuf operations[2] = {
            { .sem_num = 0, .sem_op = -1 },
            { .sem_num = 1, .sem_op = -2 },
        };
        _exit(semop(id, operations, 2) != 0);
    }
    int waiters = 0;
    for (int i = 0; i < 300 && !waiters; ++i) {
        assert((waiters = semctl(id, 0, GETNCNT)) >= 0);
        if (!waiters)
            usleep(10000);
    }
    assert(waiters == 1);
    unsigned short values[2] = { 1, 3 };
    assert(semctl(id, 0, SETALL, (union semun){ .array = values }) == 0);
    int status;
    assert(waitpid(child, &status, 0) == child);
    assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    expect_values(0, 1);
    assert(semctl(id, 0, GETPID) == child);
    assert(semctl(id, 1, GETPID) == child);
    puts("SEMCTL_ARRAY_COMPAT_PASS");
}
