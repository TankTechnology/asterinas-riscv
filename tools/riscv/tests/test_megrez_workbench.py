# SPDX-License-Identifier: MPL-2.0

"""User-session and launcher checks for the Debian desktop image."""

import errno
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from tools.riscv.debian.rootfs.workstation import workbench

ROOTFS = Path(__file__).resolve().parents[1] / "debian/rootfs"


class WorkbenchTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.stage = Path(directory.name)
        environment = patch.dict(os.environ, XDG_RUNTIME_DIR=directory.name)
        environment.start()
        self.addCleanup(environment.stop)

    def test_logind_unmasks_only_the_disabling_link(self):
        system = self.stage / "etc/systemd/system"
        system.mkdir(parents=True)
        unit = system / "systemd-logind.service"
        unit.symlink_to("/dev/null")

        def install():
            subprocess.run(
                ["bash", "-ec", 'source "$1"; configure_online_logind "$2"',
                 "test", ROOTFS / "build_rootfs.sh", self.stage],
                check=True,
            )

        install()
        self.assertFalse(unit.is_symlink())
        wanted = system / "asterinas-debug-console.target.wants" / unit.name
        self.assertEqual(os.readlink(wanted), "/usr/lib/systemd/system/systemd-logind.service")
        unit.write_text("site override")
        install()
        self.assertEqual(unit.read_text(), "site override")

    def test_launch_keeps_secret_out_of_command_line(self):
        token = "a" * 32
        directory = workbench.runtime()
        (directory / "browser-token").write_text(token)
        with patch.object(workbench, "command") as command, \
             patch.object(workbench.shutil, "which", return_value="/usr/bin/firefox-esr"), \
             patch.object(workbench.socket, "create_connection"), \
             patch.object(workbench.os, "execv") as execute:
            workbench.launch()
        command.assert_called_once_with("systemctl", "--user", "start", workbench.WORKBENCH_UNIT)
        page = directory / "start.html"
        self.assertEqual(page.stat().st_mode & 0o777, 0o600)
        self.assertIn(f"{workbench.URL}/#{token}", page.read_text())
        arguments = execute.call_args.args[1]
        self.assertEqual(arguments[-1], page.as_uri())
        self.assertNotIn(token, " ".join(arguments))
        unit = (ROOTFS / "workstation/asterinas-workbench.service").read_text()
        self.assertIn("browser-token %t/asterinas-workbench/start.html", unit)

    def test_resources_when_dynamic_cpu_clocks_are_unavailable(self):
        bench = workbench.Workbench()
        with patch.object(workbench.time, "clock_gettime_ns",
                          side_effect=OSError(errno.EINVAL, "unsupported")):
            first, memory = bench.resources(os.getpid())
            second, _ = bench.resources(os.getpid())
        self.assertIsNone(first)
        self.assertGreater(memory, 0)
        self.assertGreaterEqual(second, 0)
