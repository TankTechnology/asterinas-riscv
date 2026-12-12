#!/bin/sh

# SPDX-License-Identifier: MPL-2.0

set -e

./futex/futex_requeue

./pipe/pipe_err
./pipe/process_pipe_available
./pipe/short_rw
./pipe/packet

./sem/sem
./sem/undo_errors

./shm/posix_shm
