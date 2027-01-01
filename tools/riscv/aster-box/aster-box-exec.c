// SPDX-License-Identifier: MPL-2.0
// aster-box-exec: Lightweight native sandbox executor for Asterinas & Linux.
// Enters cgroup v2, unshares PID/MNT/UTS/IPC namespaces, optionally joins netns,
// mounts private /proc + read-only /usr, applies Seccomp-BPF policy, and execs.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/audit.h>
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <net/if.h>
#include <sched.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#define PR_ASTER_AGENT_POLICY 0x53540010

static void die(const char *msg) {
    perror(msg);
    _exit(125);
}

static void write_file_str(const char *path, const char *val) {
    int fd = open(path, O_WRONLY);
    if (fd < 0) die(path);
    size_t len = strlen(val);
    if (write(fd, val, len) != (ssize_t)len) die("write");
    close(fd);
}

static void install_seccomp(void) {
    // Block host-impacting dangerous syscalls with EPERM while allowing normal dev/agent workloads.
    struct sock_filter filter[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
#ifdef __NR_reboot
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_reboot, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | (EPERM & SECCOMP_RET_DATA)),
#endif
#ifdef __NR_kexec_load
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_kexec_load, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | (EPERM & SECCOMP_RET_DATA)),
#endif
#ifdef __NR_init_module
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_init_module, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | (EPERM & SECCOMP_RET_DATA)),
#endif
#ifdef __NR_finit_module
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_finit_module, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | (EPERM & SECCOMP_RET_DATA)),
#endif
#ifdef __NR_delete_module
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_delete_module, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | (EPERM & SECCOMP_RET_DATA)),
#endif
#ifdef __NR_swapon
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_swapon, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | (EPERM & SECCOMP_RET_DATA)),
#endif
#ifdef __NR_swapoff
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_swapoff, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | (EPERM & SECCOMP_RET_DATA)),
#endif
#ifdef __NR_mount
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_mount, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | (EPERM & SECCOMP_RET_DATA)),
#endif
#ifdef __NR_umount2
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_umount2, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | (EPERM & SECCOMP_RET_DATA)),
#endif
#ifdef __NR_fsopen
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_fsopen, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | (EPERM & SECCOMP_RET_DATA)),
#endif
#ifdef __NR_fsconfig
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_fsconfig, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | (EPERM & SECCOMP_RET_DATA)),
#endif
#ifdef __NR_fsmount
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_fsmount, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | (EPERM & SECCOMP_RET_DATA)),
#endif
#ifdef __NR_move_mount
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_move_mount, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | (EPERM & SECCOMP_RET_DATA)),
#endif
#ifdef __NR_open_tree
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_open_tree, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | (EPERM & SECCOMP_RET_DATA)),
#endif
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog prog = {
        .len = (unsigned short)(sizeof(filter) / sizeof(filter[0])),
        .filter = filter,
    };
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) die("prctl(NO_NEW_PRIVS)");
    if (prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &prog) != 0) die("prctl(SECCOMP)");
}

static void bind_ro(const char *src, const char *dst) {
    mkdir(dst, 0755);
    if (mount(src, dst, NULL, MS_BIND | MS_REC, NULL) != 0) die(dst);
    // Best-effort remount read-only
    mount(NULL, dst, NULL, MS_BIND | MS_REMOUNT | MS_RDONLY | MS_NOSUID | MS_NODEV, NULL);
}

static void bring_up_loopback(void) {
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) return;
    struct ifreq ifr;
    memset(&ifr, 0, sizeof(ifr));
    strncpy(ifr.ifr_name, "lo", IFNAMSIZ - 1);
    if (ioctl(fd, SIOCGIFFLAGS, &ifr) == 0) {
        ifr.ifr_flags |= IFF_UP | IFF_RUNNING;
        ioctl(fd, SIOCSIFFLAGS, &ifr);
    }
    close(fd);
}

int main(int argc, char **argv) {
    const char *rootfs = NULL;
    const char *cgroup = NULL;
    const char *hostname = "aster-box";
    const char *netns_path = NULL;
    const char *workdir = "/work";
    const char *policy_file = NULL;
    int enable_seccomp = 0;
    int bind_dsh = 0;
    int bind_usr = 1;
    int isolate_net = 0;
    int cmd_idx = -1;

    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--rootfs") == 0 && i + 1 < argc) {
            rootfs = argv[++i];
        } else if (strcmp(argv[i], "--cgroup") == 0 && i + 1 < argc) {
            cgroup = argv[++i];
        } else if (strcmp(argv[i], "--hostname") == 0 && i + 1 < argc) {
            hostname = argv[++i];
        } else if (strcmp(argv[i], "--netns") == 0 && i + 1 < argc) {
            netns_path = argv[++i];
        } else if (strcmp(argv[i], "--workdir") == 0 && i + 1 < argc) {
            workdir = argv[++i];
        } else if (strcmp(argv[i], "--policy") == 0 && i + 1 < argc) {
            policy_file = argv[++i];
        } else if (strcmp(argv[i], "--seccomp") == 0) {
            enable_seccomp = 1;
        } else if (strcmp(argv[i], "--bind-dsh") == 0) {
            bind_dsh = 1;
        } else if (strcmp(argv[i], "--no-bind-usr") == 0) {
            bind_usr = 0;
        } else if (strcmp(argv[i], "--isolate-net") == 0) {
            isolate_net = 1;
        } else if (strcmp(argv[i], "--") == 0) {
            cmd_idx = i + 1;
            break;
        }
    }

    if (!rootfs || cmd_idx < 0 || cmd_idx >= argc) {
        fprintf(stderr, "Usage: aster-box-exec --rootfs DIR [--cgroup DIR] [--hostname NAME] [--netns PATH] [--workdir DIR] [--seccomp] [--bind-dsh] -- CMD [ARGS...]\n");
        return 2;
    }

    char policy_buf[8192];
    ssize_t policy_len = 0;
    if (policy_file) {
        int pfd = open(policy_file, O_RDONLY);
        if (pfd < 0) die("open policy");
        policy_len = read(pfd, policy_buf, sizeof(policy_buf) - 1);
        close(pfd);
        if (policy_len < 0) die("read policy");
        policy_buf[policy_len] = '\0';
    }

    if (cgroup) {
        char procs_path[512];
        snprintf(procs_path, sizeof(procs_path), "%s/cgroup.procs", cgroup);
        char pid_str[32];
        snprintf(pid_str, sizeof(pid_str), "%d\n", getpid());
        write_file_str(procs_path, pid_str);
    }

    if (netns_path) {
        int nsfd = open(netns_path, O_RDONLY);
        if (nsfd < 0) die("open netns");
        if (setns(nsfd, CLONE_NEWNET) != 0) die("setns(CLONE_NEWNET)");
        close(nsfd);
    }

    int flags = CLONE_NEWPID | CLONE_NEWNS | CLONE_NEWUTS | CLONE_NEWIPC;
    if (isolate_net && !netns_path) {
        flags |= CLONE_NEWNET;
    }
    if (unshare(flags) != 0) die("unshare");

    pid_t pid = fork();
    if (pid < 0) die("fork");

    if (pid == 0) {
        // Inside isolated PID 1
        if (isolate_net && !netns_path) {
            bring_up_loopback();
        }
        if (sethostname(hostname, strlen(hostname)) != 0) {
            perror("sethostname");
        }
        // Make mount tree private so host mounts are never disturbed
        mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL);

        char dst[512];
        if (bind_usr) {
            snprintf(dst, sizeof(dst), "%s/usr", rootfs);
            bind_ro("/usr", dst);
        }

        if (bind_dsh) {
            struct stat st;
            if (stat("/tmp/asterinas-dsh-runtime", &st) == 0) {
                snprintf(dst, sizeof(dst), "%s/app", rootfs);
                bind_ro("/tmp/asterinas-dsh-runtime", dst);
            }
        }

        snprintf(dst, sizeof(dst), "%s/proc", rootfs);
        mkdir(dst, 0755);

        if (chroot(rootfs) != 0) die("chroot");
        if (chdir(workdir) != 0) {
            if (chdir("/") != 0) die("chdir");
        }

        if (mount("proc", "/proc", "proc", MS_NOSUID | MS_NOEXEC | MS_NODEV, NULL) != 0) {
            perror("mount /proc");
        }

        if (policy_len > 0) {
            if (prctl(PR_ASTER_AGENT_POLICY, (unsigned long)policy_buf, (unsigned long)policy_len, 0, 0) != 0) {
                perror("PR_ASTER_AGENT_POLICY");
            }
        }

        if (enable_seccomp) {
            install_seccomp();
        }

        execvp(argv[cmd_idx], &argv[cmd_idx]);
        die("execvp");
    }

    int status = 0;
    while (waitpid(pid, &status, 0) < 0) {
        if (errno == EINTR) continue;
        die("waitpid");
    }
    if (WIFEXITED(status)) return WEXITSTATUS(status);
    if (WIFSIGNALED(status)) return 128 + WTERMSIG(status);
    return 1;
}
