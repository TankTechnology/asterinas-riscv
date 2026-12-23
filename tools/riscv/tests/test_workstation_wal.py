# SPDX-License-Identifier: MPL-2.0
"""Check WAL semantics in a private host fixture without touching board storage."""

import contextlib
import hashlib
import os
import sqlite3
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from tools.riscv.diagnostics import workstation_wal as wal


class WalTest(unittest.TestCase):
    name = "mg-wal-" + "a" * 24

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        self.addCleanup(os.chdir, Path.cwd())

    def test_enter_requires_new_run(self):
        for name in ("", "other", "..", "../" + self.name, self.name + "/child"):
            with self.subTest(name=name), self.assertRaises(RuntimeError):
                wal.enter(self.root, name, True)
        wal.enter(self.root, self.name, True)
        with self.assertRaises(FileExistsError):
            wal.enter(self.root, self.name, True)

    def test_reject_links_and_foreign_entries(self):
        link = self.root / "alias"
        link.symlink_to(self.root)
        with self.assertRaises(OSError):
            wal.enter(link, self.name, True)
        wal.enter(self.root, self.name, True)
        Path("foreign").touch()
        with self.assertRaises(RuntimeError):
            wal.verify()
        Path("foreign").unlink()
        Path(wal.FILE).symlink_to(link)
        with self.assertRaises(RuntimeError):
            wal.verify()

    def test_no_overwrite(self):
        wal.enter(self.root, self.name, True)
        path = Path(wal.FILE)
        path.write_bytes(b"unrelated")
        with self.assertRaises(FileExistsError):
            wal.create()
        self.assertEqual(path.read_bytes(), b"unrelated")

    def test_space_check_precedes_creation(self):
        with patch.object(wal.shutil, "disk_usage") as usage:
            usage.return_value.free = 0
            with self.assertRaises(RuntimeError):
                wal.enter(self.root, self.name, True)
        self.assertFalse((self.root / self.name).exists())

    def test_concurrent_snapshot_and_readback(self):
        wal.enter(self.root, self.name, True)
        self.assertEqual(
            wal.expected(),
            "7fe514b853022686a465461c68afd7d8be469dc3710117f12fd2e50852def2d2",
        )
        wal.create()
        path = Path(wal.FILE)
        before = hashlib.sha256(path.read_bytes()).digest()
        wal.enter(self.root, self.name, False)
        wal.verify()
        self.assertEqual(hashlib.sha256(path.read_bytes()).digest(), before)
        self.assertEqual(list(Path().iterdir()), [path])
        with contextlib.closing(sqlite3.connect(path)) as db:
            db.execute("UPDATE sample SET value=0 WHERE id=1")
            db.commit()
        with self.assertRaises(RuntimeError):
            wal.verify()
