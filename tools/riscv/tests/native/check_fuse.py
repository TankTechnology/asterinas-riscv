# SPDX-License-Identifier: MPL-2.0
"""Exercise /dev/fuse with a private in-memory daemon. Run as root with python3 -IBu."""

import ctypes
import errno
import fcntl
import os
from pathlib import Path
import signal
import stat
from struct import pack, unpack_from
import sys
import tempfile
import time
import traceback


class Fixture:
    def __init__(self):
        self.names = {b"hello": 2}
        self.files = {1: (stat.S_IFDIR | 0o755, b""), 2: (stat.S_IFREG | 0o644, b"hello")}
        self.next_id = 3
        self.seen = set()
        self.truncated = False

    def attr(self, node):
        mode, data = self.files[node]
        return pack("<6Q10I", node, len(data), 1, 1, 1, 1, 0, 0, 0, mode, 1, 0, 0, 0, 4096, 0)

    def entry(self, name):
        node = self.names[name]
        return pack("<QQQQII", node, 1, 0, 0, 0, 0) + self.attr(node)

    def directory(self, offset, size):
        result = b""
        for index, (name, node) in enumerate(self.names.items(), start=1):
            if index <= offset:
                continue
            kind = self.files[node][0] >> 12
            item = pack("<QQII", node, index, len(name), kind) + name
            result += item + bytes(-len(item) % 8)
        assert len(result) <= size
        return result

    def handle(self, op, node, body):
        self.seen.add(op)
        if op == 26:  # INIT
            major, minor, _, flags = unpack_from("<4I", body)
            assert major == 7 and minor >= 23 and flags & 8
            # libfuse 3.17 reports its own maximum minor even for older kernels.
            return pack("<4IHHI", 7, 40, 0, flags & 40, 12, 9, 4096) + bytes(40)
        if op == 1:  # LOOKUP
            name = body.rstrip(b"\0")
            if name == b"disconnect":
                assert self.truncated
                assert {1, 3, 9, 10, 11, 14, 15, 16, 20, 28, 35} <= self.seen, self.seen
                return None
            return self.entry(name)
        if op in (3, 4):  # GETATTR, SETATTR
            if op == 4 and unpack_from("<I", body)[0] & 8:
                length = unpack_from("<Q", body, 16)[0]
                mode, data = self.files[node]
                self.files[node] = mode, data[:length].ljust(length, b"\0")
            return bytes(16) + self.attr(node)
        if op in (9, 35):  # MKDIR, CREATE
            name = body[8 if op == 9 else 16:].rstrip(b"\0")
            assert name and name not in self.names
            self.names[name] = self.next_id
            self.files[self.next_id] = (0o40755 if op == 9 else 0o100644, b"")
            self.next_id += 1
            return self.entry(name) + (b"" if op == 9 else pack("<QII", 42, 1, 0))
        if op in (10, 11):  # UNLINK, RMDIR
            # Like SSHFS, retire the object immediately. A later GETATTR
            # cannot turn a committed removal into a failed syscall.
            removed = self.names.pop(body.rstrip(b"\0"))
            del self.files[removed]
            return b""
        if op in (12, 45):  # RENAME, RENAME2
            old, new = body[8 if op == 12 else 16:].rstrip(b"\0").split(b"\0")
            self.names[new] = self.names.pop(old)
            return b""
        if op in (14, 27):  # OPEN, OPENDIR
            if op == 14 and unpack_from("<I", body)[0] & os.O_TRUNC:
                self.files[node] = self.files[node][0], b""
                self.truncated = True
            return pack("<QII", 42, int(op == 14), 0)
        if op in (15, 16, 28):  # READ, WRITE, READDIR
            handle, offset, size = unpack_from("<QQI", body)
            assert handle == 42
            if op == 28:
                return self.directory(offset, size)
            mode, data = self.files[node]
            if op == 15:
                return data[offset:offset + size]
            assert len(body) == 40 + size
            self.files[node] = mode, data[:offset] + body[40:] + data[offset + size:]
            return pack("<II", size, 0)
        if op in (18, 20, 25, 29, 30, 38):
            return b""
        raise OSError(errno.ENOSYS, "unsupported")

    def serve(self, fd, ready):
        read_end, write_end = os.pipe()
        capacity = fcntl.fcntl(write_end, fcntl.F_GETPIPE_SZ)
        assert capacity >= 8192
        # INIT is pending. A nonblocking splice to a full pipe must leave
        # the request available for the subsequent plain read.
        assert os.write(write_end, bytes(capacity)) == capacity
        try:
            os.splice(fd, write_end, capacity, flags=os.SPLICE_F_NONBLOCK)
        except BlockingIOError:
            pass
        else:
            raise AssertionError("splice to a full pipe did not report EAGAIN")
        assert os.read(read_end, capacity) == bytes(capacity)
        print("FUSE_SPLICE_BACKPRESSURE_OK")
        # libfuse uses a blocking device and a nonblocking output pipe.
        # Wait for the next request even when it is not already queued.
        os.set_blocking(write_end, False)
        while True:
            if not self.seen:
                request = os.read(fd, 131072)
            else:
                moved = os.splice(fd, write_end, capacity)
                request = os.read(read_end, moved)
                assert len(request) == moved
            size, op, unique, node = unpack_from("<IIQQ", request)
            assert size == len(request) and unique
            if op in (2, 42):  # FORGET has no reply
                continue
            try:
                result = self.handle(op, node, request[40:])
                if result is None:
                    return
                error = 0
            except KeyError:
                error, result = -errno.ENOENT, b""
            except OSError as exc:
                error, result = -exc.errno, b""
            total = len(result) + 16
            assert os.writev(fd, [pack("<IiQ", total, error, unique), result]) == total
            if op == 26:
                os.write(ready, b"1")
                os.close(ready)


def exercise(root):
    assert (root / "hello").read_bytes() == b"hello"
    with (root / "hello").open("wb") as stream:
        stream.write(b"x")
    assert (root / "hello").read_bytes() == b"x"
    assert not (root / "absent").exists()
    print("FUSE_LOOKUP_OK")
    (root / "dir").mkdir()
    sample = root / "中文"
    data = bytes(range(251)) * 47
    with sample.open("xb") as stream:
        stream.write(data)
        stream.flush()
        os.fsync(stream.fileno())
    assert set(os.listdir(root)) == {"hello", "dir", "中文"}
    dest = root / "saved"
    sample.rename(dest)
    assert not sample.exists() and dest.read_bytes() == data
    print("FUSE_IO_OK")
    readers = []
    for _ in range(3):
        pid = os.fork()
        if not pid:
            os._exit(int(dest.read_bytes() != data))
        readers.append(pid)
    for pid in readers:
        assert os.waitpid(pid, 0)[1] == 0
    dest.unlink()
    (root / "dir").rmdir()
    assert os.listdir(root) == ["hello"]
    print("FUSE_CONCURRENT_OK")
    try:
        os.stat(root / "disconnect")
    except OSError as exc:
        assert exc.errno in (errno.ENOTCONN, errno.EIO, errno.ECONNABORTED), exc
    else:
        raise AssertionError("daemon close did not fail the pending lookup")


def main():
    if not __debug__ or os.getuid() != 0:
        raise SystemExit("requires assertions and root")
    libc = ctypes.CDLL(None, use_errno=True)
    with tempfile.TemporaryDirectory(dir=sys.argv[1]) as path:
        root = Path(path)
        fd = os.open("/dev/fuse", os.O_RDWR)
        opts = f"fd={fd},rootmode=40000,user_id=0,group_id=0,default_permissions"
        if libc.mount(b"fixture", os.fsencode(path), b"fuse.fixture", 6, opts.encode()):
            raise OSError(ctypes.get_errno(), "mount")
        print("FUSE_MOUNT_OK")
        start, ready = os.pipe()
        pid = os.fork()
        if not pid:
            try:
                os.close(start)
                Fixture().serve(fd, ready)
            except BaseException:
                traceback.print_exc()
                os._exit(1)
            os._exit(0)
        os.close(fd)
        os.close(ready)
        try:
            assert os.read(start, 1) == b"1"
            os.close(start)
            time.sleep(0.15)
            exercise(root)
            print("FUSE_BLOCKING_INPUT_OK")
            assert os.waitpid(pid, 0)[1] == 0
            pid = None
        finally:
            if pid:
                try:
                    os.kill(pid, signal.SIGKILL)
                    os.waitpid(pid, 0)
                except ProcessLookupError:
                    pass
            if libc.umount2(os.fsencode(path), 2):
                raise OSError(ctypes.get_errno(), "umount")
        assert not os.listdir(root)
        print("P1_FUSE_OK")


if __name__ == "__main__":
    main()
