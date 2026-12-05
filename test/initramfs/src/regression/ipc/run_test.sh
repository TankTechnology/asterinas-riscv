#!/bin/sh

# SPDX-License-Identifier: MPL-2.0

set -e

./futex/requeue

./mqueue/lifetime
./mqueue/handoff
./mqueue/sysv_messages

./pipe/pipe_err
./pipe/process_pipe_available
./pipe/short_rw
./pipe/packet

./sem/sem
./sem/undo
./sem/undo_errors

./shm/posix_shm
./shm/sysv_shm
