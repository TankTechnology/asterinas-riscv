# SPDX-License-Identifier: MPL-2.0
"""Check concurrent copies to untouched pages on a disposable Debian guest."""

import concurrent.futures
import mmap
import os
import socket
import threading

PAGE = mmap.PAGESIZE
THREADS = 4
ROUNDS = 48


def worker(index, barrier):
    sender, receiver = socket.socketpair()
    with sender, receiver, open("/proc/self/status", "rb", buffering=0) as status:
        barrier.wait(timeout=12)
        for turn in range(ROUNDS):
            # Force a fresh two-page destination. Do not populate it in Python.
            flags = mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS
            with mmap.mmap(-1, 2 * PAGE, flags=flags) as region:
                with memoryview(region)[PAGE - 48 : PAGE + 48] as out:
                    if turn % 2 == 0:
                        data = bytes([index + turn + 1]) * len(out)
                        sender.sendall(data)
                        size = receiver.recv_into(out)
                        if size != len(out) or out != data:
                            raise RuntimeError("unexpected socket payload")
                    else:
                        status.seek(0)
                        size = os.readv(status.fileno(), [out])
                        if size != len(out) or not bytes(out).startswith(b"Name:"):
                            raise RuntimeError("unexpected process status")


def main():
    barrier = threading.Barrier(THREADS)
    with concurrent.futures.ThreadPoolExecutor(THREADS) as pool:
        jobs = [pool.submit(worker, i, barrier) for i in range(THREADS)]
        for job in jobs:
            job.result()
    count = THREADS * ROUNDS // 2
    print(f"FIRST_TOUCH_PASS threads={THREADS} recv={count} proc={count}")


if __name__ == "__main__":
    main()
