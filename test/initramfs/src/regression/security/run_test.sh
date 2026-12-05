#!/bin/sh

# SPDX-License-Identifier: MPL-2.0

set -e

./bpf/maps

./capability/ambient
./capability/capabilities
./capability/capset
./capability/execve
./capability/kill
./capability/reboot
./capability/setgroups
./capability/trusted_xattr

./lsm/module_selection
./lsm/yama

./namespace/cgroup_ns
./namespace/ipc_ns_sem
./namespace/mnt_ns
./namespace/procfs_pid_mount
./namespace/sysv_pid_view
./namespace/pid_init_signals
./namespace/proc_nsfs
./namespace/task_nlink
./namespace/setns
./namespace/unshare
./namespace/user_ns_ids

./seccomp/tsync
