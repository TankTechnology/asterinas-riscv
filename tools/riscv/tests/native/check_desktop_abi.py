# SPDX-License-Identifier: MPL-2.0
"""Run on a writable test filesystem with Python 3 under Linux or Asterinas."""

import ctypes
import errno
import mmap
import os
import re
import resource
import socket
import sys
import tempfile
import unittest
from contextlib import ExitStack
from pathlib import Path


class DesktopAbi(unittest.TestCase):
    def test_statm(self):
        def sample(path):
            fields = list(map(int, Path(path).read_text().split()))
            self.assertEqual(len(fields), 7)
            size, resident, shared, text, lib, data, dirty = fields
            self.assertGreaterEqual(resident, shared)
            self.assertGreater(text, 0)
            self.assertGreater(data, 0)
            self.assertLessEqual(data, size)
            self.assertEqual((lib, dirty), (0, 0))
            return size, resident

        sample(f"/proc/self/task/{os.getpid()}/statm")
        path = "/proc/self/statm"
        flags = mmap.MAP_ANONYMOUS | mmap.MAP_PRIVATE
        with mmap.mmap(-1, 8 * 1024 * 1024, flags=flags) as mapping:
            _, before = sample(path)
            for offset in range(0, len(mapping), mmap.PAGESIZE):
                mapping[offset] = 1
            size, after = sample(path)
            self.assertGreater(after, before)
        self.assertLess(sample(path)[0], size)

    def test_limits_follow_process(self):
        key = resource.RLIMIT_NOFILE
        soft, hard = resource.getrlimit(key)
        target = min(soft, 256)
        try:
            resource.setrlimit(key, (target, hard))
            for path in ("/proc/self/limits", f"/proc/self/task/{os.getpid()}/limits"):
                lines = Path(path).read_text().splitlines()
                self.assertEqual(len(lines), 17)
                line, = [s for s in lines if s.startswith("Max open files")]
                maximum = "unlimited" if hard == resource.RLIM_INFINITY else str(hard)
                self.assertEqual(line.split()[-3:], [str(target), maximum, "files"])
        finally:
            resource.setrlimit(key, (soft, hard))

    def test_rollup_tracks_resident_pages(self):
        def rss():
            record = Path("/proc/self/smaps_rollup").read_text()
            self.assertIn("[rollup]", record)
            return int(re.search(r"^Rss:\s+(\d+) kB", record, re.M)[1])

        size = 4 * 1024 * 1024
        before = rss()
        with mmap.mmap(-1, size, flags=mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS) as pages:
            for offset in range(0, size, mmap.PAGESIZE):
                pages[offset] = 1
            during = rss()
        self.assertGreaterEqual(during - before, 3072)
        self.assertGreaterEqual(during - rss(), 3072)

    def test_socket_summary(self):
        def gauge():
            rows = [s.split() for s in Path("/proc/net/snmp").read_text().splitlines()
                    if s.startswith("Tcp:")]
            return int(rows[1][rows[0].index("CurrEstab")])

        with ExitStack() as stack:
            listener = stack.enter_context(socket.socket())
            listener.settimeout(3)
            listener.bind(("127.0.0.1", 0))
            listener.listen()
            for _ in range(3):
                stack.enter_context(socket.create_connection(listener.getsockname(), 3))
                stack.enter_context(listener.accept()[0])
            self.assertGreaterEqual(gauge(), 6)
            record = Path("/proc/net/sockstat").read_text()
            self.assertGreaterEqual(int(re.search(r"TCP:\s+inuse\s+(\d+)", record)[1]), 7)
            self.assertIn("TCP6:", Path("/proc/net/sockstat6").read_text())

    def test_anonymous_publication(self):
        # Exercise the caller-selected filesystem, including persistent volumes.
        libc = ctypes.CDLL(None, use_errno=True)
        at_empty_path = 0x1000
        with tempfile.TemporaryDirectory(dir=BASE) as temp, ExitStack() as stack:
            directory = os.open(temp, os.O_RDONLY | os.O_DIRECTORY)
            stack.callback(os.close, directory)

            def publish(fd):
                return libc.linkat(fd, b"", directory, b"published", at_empty_path)

            for i in range(12):
                flags = os.O_TMPFILE | os.O_RDWR
                if i % 2:
                    flags |= os.O_EXCL
                with os.fdopen(os.open(temp, flags, 0o600), "w+b") as f:
                    fd = f.fileno()
                    self.assertEqual(os.fstat(fd).st_nlink, 0)
                    data = bytes([i]) * 65536
                    f.write(data)
                    f.flush()
                    os.fsync(fd)
                    self.assertEqual(os.listdir(temp), [])
                    if not i % 2:
                        self.assertEqual(publish(fd), 0, os.strerror(ctypes.get_errno()))
                        os.fsync(fd)
                        os.fsync(directory)
                        path = Path(temp) / "published"
                        self.assertEqual(path.stat().st_ino, os.fstat(fd).st_ino)
                        self.assertEqual(path.read_bytes(), data)
                        path.unlink()
                    self.assertEqual(publish(fd), -1)
                    self.assertEqual(ctypes.get_errno(), errno.ENOENT)
                    self.assertEqual(os.pread(fd, len(data), 0), data)
            os.fsync(directory)


if __name__ == "__main__":
    BASE = sys.argv.pop(1)
    unittest.main(verbosity=2)
