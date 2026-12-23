#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Check Linux POSIX record locks on sockets. Run under timeout on a 64-bit guest."""

import errno
import fcntl
import os
import socket
import struct


def query(sock):
    layout = struct.Struct("@hhqqi4x")
    request = layout.pack(fcntl.F_WRLCK, os.SEEK_SET, 0, 0, 0)
    reply = fcntl.fcntl(sock, fcntl.F_GETLK, request)
    return layout.unpack(reply)


def check(kind):
    left, right = socket.socketpair(socket.AF_UNIX, kind | socket.SOCK_CLOEXEC)
    with left, right:
        fcntl.lockf(left, fcntl.LOCK_EX)
        assert query(left)[0] == fcntl.F_UNLCK
        owner = os.getpid()
        duplicate = os.dup(left.fileno())
        pid = os.fork()
        if not pid:
            # The other endpoint has its own inode, even though both sockets
            # belong to the same pair.
            fcntl.lockf(right, fcntl.LOCK_EX | fcntl.LOCK_NB)
            assert query(left) == (fcntl.F_WRLCK, os.SEEK_SET, 0, 0, owner)
            try:
                fcntl.lockf(left, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError as exc:
                assert exc.errno in (errno.EACCES, errno.EAGAIN)
            else:
                raise AssertionError("child acquired parent's lock")
            right.sendall(b"ready")
            assert right.recv(1) == b"x"
            assert query(left)[0] == fcntl.F_UNLCK
            fcntl.lockf(left, fcntl.LOCK_EX, 0, 0, os.SEEK_CUR)
            os._exit(0)

        assert left.recv(5) == b"ready"
        os.close(duplicate)
        left.sendall(b"x")
        assert os.waitpid(pid, 0) == (pid, 0)
        assert query(left)[0] == fcntl.F_UNLCK
        fcntl.lockf(left, fcntl.LOCK_EX | fcntl.LOCK_NB)
        fcntl.lockf(left, fcntl.LOCK_UN)
        print("SOCKET_LOCKS_OK", kind.name, flush=True)


if __name__ == "__main__":
    check(socket.SOCK_DGRAM)
    check(socket.SOCK_STREAM)
