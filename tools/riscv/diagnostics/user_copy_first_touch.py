# SPDX-License-Identifier: MPL-2.0
"""Check copies to untouched pages. Run under timeout 45 on a disposable guest."""

import concurrent.futures
import ctypes
import errno
import mmap
import os
import select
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


def check_nonblocking_read(sender, receiver, payload):
    # The queue is empty here. Exercise EAGAIN independently of packet timing.
    receiver.setblocking(False)
    try:
        with mmap.mmap(-1, 2 * PAGE, flags=mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS) as region:
            with memoryview(region)[PAGE - 48 : PAGE + 48] as out:
                try:
                    os.readv(receiver.fileno(), [out])
                except BlockingIOError as exc:
                    if exc.errno not in (errno.EAGAIN, errno.EWOULDBLOCK):
                        raise
                else:
                    raise RuntimeError("empty nonblocking TCP read did not report EAGAIN")

                sender.sendall(payload)
                if not select.select([receiver], [], [], 4)[0]:
                    raise TimeoutError("TCP data did not become readable")
                n = os.readv(receiver.fileno(), [out])
                if n != len(payload) or out != payload:
                    raise RuntimeError("nonblocking TCP copy changed data")
    finally:
        receiver.setblocking(True)
    print("TCP_NONBLOCKING_OK")


def check_partial_read(sender, receiver, payload):
    # A PROT_NONE mapping created directly by mmap is rejected by Python's
    # writable buffer check before readv. Change permissions after creation.
    flags = mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS
    with mmap.mmap(-1, PAGE, flags=flags) as invalid:
        addr = ctypes.addressof(ctypes.c_char.from_buffer(invalid))
        protect = ctypes.CDLL(None, use_errno=True).mprotect
        protect.argtypes = (ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int)
        if protect(addr, PAGE, 0) != 0:
            err = ctypes.get_errno()
            raise OSError(err, os.strerror(err))
        prefix = bytearray(8)
        sender.sendall(payload)
        try:
            n = os.readv(receiver.fileno(), [prefix, invalid])
        except OSError as exc:
            if exc.errno != errno.EFAULT:
                raise
            n = 0
        else:
            if n != len(prefix) or prefix != payload[:n]:
                raise RuntimeError("unexpected partial TCP read")
    # Both EFAULT and a committed prefix must leave the exact suffix queued.
    if receiver.recv(len(payload)) != payload[n:]:
        raise RuntimeError("TCP receive lost or repeated data")
    print(f"TCP_PARTIAL_READ_OK committed={n}")


def tcp_first_touch():
    flags = mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        with socket.create_connection(listener.getsockname(), timeout=4) as sender:
            receiver, _ = listener.accept()
            with receiver:
                # Socket timeouts leave the descriptor nonblocking. Raw readv
                # and writev don't use Python's socket timeout handling.
                sender.setblocking(True)
                receiver.setblocking(True)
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

                print("TCP_BLOCKING_OK")
                check_nonblocking_read(sender, receiver, payload)
                check_partial_read(sender, receiver, payload)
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
