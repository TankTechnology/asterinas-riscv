#!/bin/sh

# SPDX-License-Identifier: MPL-2.0

set -e

./pipe/pipe_err
./pipe/process_pipe_available
./pipe/short_rw
./pipe/packet

./sem/sem

./shm/posix_shm
./shm/sysv_shm
