#!/bin/sh

# SPDX-License-Identifier: MPL-2.0

set -e

./clock_nanosleep/nanosleep_err

./gettimeofday/gettimeofday

./itimer/cpu_clock
./itimer/profile_cadence
./itimer/setitimer
./itimer/timer_create
./itimer/sigev_thread
./times_accounting

./timerfd/timerfd_clockid
./timerfd/timerfd_readiness
