# SPDX-License-Identifier: MPL-2.0

"""Exercise the raw RX index with a real pseudo-terminal and a split serial line."""

import os
from pathlib import Path
import pty
import select
import subprocess
import sys
import tempfile
import time
import unittest


BRIDGE = Path(__file__).resolve().parents[1] / "board" / "paced_serial_bridge.py"


class TestRxTiming(unittest.TestCase):
    def test_split_line_in_appended_log(self):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory, "serial.log")
            timing = Path(directory, "reads.tsv")
            previous = b"prior session\n"
            log.write_bytes(previous)
            master, slave = pty.openpty()
            self.addCleanup(os.close, master)
            self.addCleanup(os.close, slave)
            with subprocess.Popen(
                [sys.executable, BRIDGE, os.ttyname(slave), log, "--rx-timing", timing],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            ) as bridge:
                try:
                    self.assertTrue(select.select([bridge.stderr], [], [], 5)[0])
                    self.assertIn(b"[bridge]", bridge.stderr.readline())
                    for fragment in (b"last", b" line\n", b"pll config ok\n"):
                        os.write(master, fragment)
                        self.assertTrue(select.select([bridge.stdout], [], [], 5)[0])
                        self.assertEqual(bridge.stdout.read(len(fragment)), fragment)
                        time.sleep(0.03)
                    bridge.stdin.write(b"\x1d")
                    bridge.stdin.flush()
                    self.assertEqual(bridge.wait(timeout=5), 0)
                finally:
                    if bridge.poll() is None:
                        bridge.kill()

            raw = log.read_bytes()
            self.assertEqual(raw, previous + b"last line\npll config ok\n")
            rows = [tuple(map(int, line.split())) for line in timing.read_text().splitlines()]
            offset = len(previous)
            end_times = {}
            for stamp, start, count in rows:
                self.assertEqual(offset, start)
                self.assertGreater(count, 0)
                offset += count
                for pos in range(start, offset):
                    end_times[pos] = stamp
            self.assertEqual(offset, len(raw))
            self.assertLess(end_times[len(previous)], end_times[raw.index(b"line\n") + 4])
            self.assertLess(end_times[raw.index(b"line\n") + 4], end_times[len(raw) - 1])


if __name__ == "__main__":
    unittest.main()
