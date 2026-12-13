#!/bin/sh

# SPDX-License-Identifier: MPL-2.0

set -e

./futex/futex_requeue
./futex/requeue

./mqueue/handoff
./mqueue/lifetime
./mqueue/sysv_messages

./pipe/pipe_err
./pipe/process_pipe_available
./pipe/short_rw
./pipe/packet
./pipe/capacity
./poll/dup_fd_mask

./sem/sem
./sem/permissions
./sem/undo_errors

./shm/posix_shm
