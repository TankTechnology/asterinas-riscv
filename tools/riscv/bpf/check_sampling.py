#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Run as root in an isolated RV64 Asterinas guest with no other tracers."""

import ctypes
import mmap
import os
import signal
import struct

import bpftool_lite as bpf

EVENT = "syscall:sys_enter"
SYS_GETPID = 172
SYS_CLONE3 = 435
WORK = ((500000, 101), (501024, 203))


def workload():
    # Request two unused PIDs sharing the low ten bits. Each child only calls
    # getpid and exit_group. No namespace or persistent state is changed.
    for pid, count in WORK:
        value = ctypes.c_int(pid)
        args = (ctypes.c_uint64 * 11)()
        args[4] = signal.SIGCHLD
        args[8] = ctypes.addressof(value)
        args[9] = 1
        child = bpf.libc.syscall(SYS_CLONE3, ctypes.byref(args), ctypes.sizeof(args))
        if child == 0:
            for _ in range(count):
                os.getpid()
            os._exit(0)
        if child < 0:
            raise OSError(ctypes.get_errno(), "clone3(set_tid)")
        status = os.waitpid(child, 0)
        assert status == (pid, 0), status


def check_counts(kind):
    with bpf.owned_fd(bpf.map_create(bpf.BPF_MAP_TYPE_PERCPU_HASH, 8, 8, 128)) as fd:
        size = bpf.map_stat(fd, "bpf_element_size")
        assert size and size % 8 == 0, size
        with bpf.owned_fd(bpf.prog_load(bpf.histogram_program(fd, kind))) as prog:
            with bpf.owned_fd(bpf.raw_tracepoint_open(EVENT, prog)):
                workload()
        rows = dict(bpf.read_counts(fd))
        for pid, count in WORK:
            key = pid if kind == "pid" else (pid << 32) | SYS_GETPID
            expected = count + (kind == "pid")
            assert rows.get(key) == expected, (key, expected, rows)
            print(f"BPF_COUNT {kind} pid={pid} events={expected} slots={size // 8}")


def check_ring():
    rows = {}
    with bpf.owned_fd(bpf.map_create(bpf.BPF_MAP_TYPE_RINGBUF, 0, 0, 4096)) as fd:
        assert bpf.map_stat(fd, "bpf_ring_dropped") == 0
        with mmap.mmap(fd, bpf.RING_DATA + 4096) as ring:
            with bpf.owned_fd(bpf.prog_load(bpf.ringbuf_program(fd))) as prog:
                with bpf.owned_fd(bpf.raw_tracepoint_open(EVENT, prog)):
                    for _ in range(512):
                        os.getpid()
                bpf.drain_ring(ring, rows)
                lost = bpf.map_stat(fd, "bpf_ring_dropped")
                assert sum(rows.values()) == 170 and lost >= 512 - 170, (rows, lost)
                # Cross the 16-byte tail and verify no records are read twice.
                rows.clear()
                with bpf.owned_fd(bpf.raw_tracepoint_open(EVENT, prog)):
                    for _ in range(8):
                        os.getpid()
                bpf.drain_ring(ring, rows)
                bpf.drain_ring(ring, rows)
                assert rows[os.getpid(), SYS_GETPID] == 8, rows
                consumer, producer = struct.unpack_from("<QQ", ring)
                assert consumer == producer > 4096
                assert bpf.map_stat(fd, "bpf_ring_dropped") == lost
                print(f"BPF_RING records=170 dropped={lost} wrap=8")


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run with assertions enabled")
    check_counts("pid")
    check_counts("syscall")
    check_ring()
    print("BPF_SAMPLING_PASS")
