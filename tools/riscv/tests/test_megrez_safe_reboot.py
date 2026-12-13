# SPDX-License-Identifier: MPL-2.0

"""Check shutdown ordering with a private PATH and no real system services."""

from pathlib import Path
import socket
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "debian/rootfs/megrez_safe_reboot.sh"


class RebootJournalTests(unittest.TestCase):
    def simulate(self, failure=""):
        with tempfile.TemporaryDirectory() as temp, socket.socket(socket.AF_UNIX) as sock:
            root = Path(temp)
            sock.bind(str(root / "journal"))
            (root / "cmdline").write_text("console=ttyS0\n")
            (root / "uptime").write_text("10.00 5.00\n")
            (root / "asterinas-desktop-m5.service").touch()
            for name in ("systemctl", "pgrep", "journalctl", "boot-state", "sync", "reboot"):
                stub = root / name
                stub.write_text(
                    "#!/bin/sh\n"
                    'name=${0##*/}\n'
                    'echo "$name $*" >> "$LOG"\n'
                    '[ "$name" != pgrep ] || exit 1\n'
                    '[ "$name" != "$FAILURE" ]\n'
                )
                stub.chmod(0o700)
            paths = {
                "CONSOLE": "console", "CMDLINE_PATH": "cmdline", "UPTIME_FILE": "uptime",
                "UNIT_DIR": ".", "DESKTOP_READY_FILE": "absent",
                "JOURNAL_SOCKET": "journal", "BOOT_STATE_SCRIPT": "boot-state",
            }
            env = {f"ASTERINAS_SAFE_REBOOT_{k}": str(root / v) for k, v in paths.items()}
            env.update(PATH=temp, LOG=str(root / "log"), FAILURE=failure,
                       ASTERINAS_SAFE_REBOOT_AFTER="10")
            result = subprocess.run(
                ["/bin/bash", str(SCRIPT)], env=env, capture_output=True, text=True, timeout=10
            )
            console = (root / "console").read_text()
            self.assertEqual(result.returncode, int(failure in ("sync", "systemctl")),
                             console + result.stderr)
            calls = [line.rstrip() for line in (root / "log").read_text().splitlines()]
            return calls, console

    def test_shutdown_order(self):
        calls, log = self.simulate()
        self.assertEqual(calls, [
            "systemctl stop asterinas-desktop-m5.service", "pgrep -u 1000",
            "journalctl --sync", "journalctl --relinquish-var",
            "boot-state prepare-reboot", "sync", "reboot -f",
        ])
        self.assertIn("REBOOT_JOURNAL_DONE", log)
        self.assertIn("REBOOT_SYNC_DONE", log)

    def test_evidence_errors_do_not_skip_disk_sync(self):
        for command, marker in (("journalctl", "JOURNAL"), ("boot-state", "EVIDENCE")):
            with self.subTest(command=command):
                calls, log = self.simulate(command)
                self.assertIn(f"REBOOT_{marker}_INCOMPLETE", log)
                self.assertEqual(calls[-2:], ["sync", "reboot -f"])

    def test_stop_and_sync_failures_block_reboot(self):
        for command, reason in (("systemctl", "unit-quiesce"), ("sync", "sync")):
            with self.subTest(command=command):
                calls, log = self.simulate(command)
                self.assertIn(f"REBOOT_FAIL reason={reason}", log)
                self.assertNotIn("reboot -f", calls)
                self.assertNotIn("REBOOT_SYNC_DONE", log)
                self.assertEqual("sync" in calls, command == "sync")
