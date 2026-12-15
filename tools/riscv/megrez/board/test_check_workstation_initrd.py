# SPDX-License-Identifier: MPL-2.0
"""Regression tests for the two rejected Megrez desktop trial images."""

from dataclasses import replace
import stat
import unittest

from tools.riscv.debian.rootfs.megrez_installer import NewcEntry
from tools.riscv.megrez.board.check_workstation_initrd import check_workstation


class DesktopTrialTests(unittest.TestCase):
    def setUp(self):
        root = "usr/lib/asterinas"
        self.control = root + "/physical-graphics-control"
        self.session = root + "/workstation/desktop-m5-session"
        self.entries = {}

        def add(name, data=b"", mode=stat.S_IFREG | 0o755):
            self.entries[name] = NewcEntry(name, mode, 1, 1, 0, 0, 0, 0, data)

        for name in ("usr", "usr/lib", root, root + "/workstation", root + "/workstation/user"):
            add(name, mode=stat.S_IFDIR | 0o755)
        add("init")
        add("sbin/e2fsck")
        add("init.real", b"--move-debian-root\0")
        add(self.session)
        add(root + "/workstation/user/dbus.service", mode=stat.S_IFREG | 0o644)
        add(self.control, b"ASTERINAS_DESKTOP_WATCHDOG_DISARMED\nASTERINAS_DESKTOP_BOOT_READY")

    def test_physical(self):
        check_workstation(self.entries.values())

    def test_trial_timer(self):
        entry = self.entries[self.control]
        self.entries[self.control] = replace(entry, data=entry.data + b"\nMEGREZ_TRIAL_TIMERS_RETAINED")
        with self.assertRaisesRegex(ValueError, "timer retention"):
            check_workstation(self.entries.values())

    def test_mode_loss(self):
        for name in ("usr", self.session):
            with self.subTest(name=name):
                bad = self.entries.copy()
                bad[name] = replace(bad[name], mode=bad[name].mode & ~0o007)
                with self.assertRaisesRegex(ValueError, "inaccessible"):
                    check_workstation(bad.values())

    def test_stage1_without_move(self):
        self.entries["init.real"] = replace(self.entries["init.real"], data=b"--root-device=")
        with self.assertRaisesRegex(ValueError, "move-root"):
            check_workstation(self.entries.values())
