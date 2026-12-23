# SPDX-License-Identifier: MPL-2.0
"""Check concurrent copies to untouched pages on a disposable Debian guest."""

import concurrent.futures
import errno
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


def tcp_first_touch():
    flags = mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        with socket.create_connection(listener.getsockname(), timeout=4) as sender:
            receiver, _ = listener.accept()
            with receiver:
                receiver.settimeout(4)
                payload = bytes(range(96))
                for warm in (False, True):
                    with mmap.mmap(-1, 2 * PAGE, flags=flags) as region:
                        if warm:
                            region[PAGE - 1] = 0
                        with memoryview(region)[PAGE - 48 : PAGE + 48] as out:
                            sender.sendall(payload)
                            n = receiver.recv_into(out, len(out), socket.MSG_PEEK)
                            if n != len(out) or out != payload:
                                raise RuntimeError("bad TCP peek")
                            if receiver.recv(len(out)) != payload:
                                raise RuntimeError("TCP peek consumed data")

                with mmap.mmap(-1, 4 * PAGE, flags=flags) as region:
                    with memoryview(region) as view:
                        sender.sendall(payload)
                        n = os.readv(receiver.fileno(), [view[:11], view[PAGE : PAGE + 85]])
                        if n != 96 or region[:11] + region[PAGE : PAGE + 85] != payload:
                            raise RuntimeError("TCP scatter copy changed data")
                        n = os.writev(sender.fileno(), [b"X", view[3 * PAGE - 48 : 3 * PAGE + 48]])
                        if n != 97 or receiver.recv(97) != b"X" + bytes(96):
                            raise RuntimeError("TCP gather copy changed data")

                sender.sendall(payload)
                with mmap.mmap(-1, PAGE, flags=flags, prot=0) as invalid:
                    try:
                        os.readv(receiver.fileno(), [bytearray(8), invalid])
                    except OSError as exc:
                        if exc.errno != errno.EFAULT:
                            raise
                    else:
                        raise RuntimeError("TCP accepted an inaccessible destination")
                if receiver.recv(96) != payload:
                    raise RuntimeError("failed TCP receive consumed data")
    print("TCP_FIRST_TOUCH_OK")


def main():
    tcp_first_touch()
    barrier = threading.Barrier(THREADS)
    with concurrent.futures.ThreadPoolExecutor(THREADS) as pool:
        jobs = [pool.submit(worker, i, barrier) for i in range(THREADS)]
        for job in jobs:
            job.result()
    count = THREADS * ROUNDS // 2
    print(f"FIRST_TOUCH_PASS threads={THREADS} recv={count} proc={count}")


if __name__ == "__main__":
    main()
