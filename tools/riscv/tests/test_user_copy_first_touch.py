# SPDX-License-Identifier: MPL-2.0

import errno
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import Mock, patch

from tools.riscv.diagnostics import user_copy_first_touch as probe


class FirstTouchTests(unittest.TestCase):
    def test_linux_reference(self):
        run = subprocess.run(
            [sys.executable, "-IB", Path(probe.__file__)],
            capture_output=True,
            text=True,
            timeout=45,
        )
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertRegex(
            run.stdout,
            r"^TCP_BLOCKING_OK\nTCP_NONBLOCKING_OK\n"
            r"TCP_PARTIAL_READ_OK committed=(0|8)\nTCP_FIRST_TOUCH_OK\n"
            r"FIRST_TOUCH_PASS threads=4 recv=96 proc=96\n$",
        )

    def test_partial_read_accounting(self):
        # A given host may only ever return EFAULT. Exercise both outcomes.
        data = bytes(range(96))

        def check(count, remaining, prefix=data[:8]):
            def readv(fd, buffers):
                if count is None:
                    raise OSError(errno.EFAULT, "bad address")
                buffers[0][:] = prefix
                return count

            receiver = Mock()
            receiver.recv.return_value = remaining
            with patch.object(probe.os, "readv", readv), patch("builtins.print"):
                probe.check_partial_read(Mock(), receiver, data)

        check(None, data)
        check(8, data[8:])
        invalid = ((None, data[8:]), (8, data), (8, data[9:]), (0, data), (9, data[9:]))
        for count, remaining in invalid:
            with self.subTest(count=count, remaining=len(remaining)):
                with self.assertRaises(RuntimeError):
                    check(count, remaining)
        with self.assertRaises(RuntimeError):
            check(8, data[8:], prefix=bytes(8))
