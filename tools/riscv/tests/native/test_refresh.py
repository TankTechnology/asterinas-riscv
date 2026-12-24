# SPDX-License-Identifier: MPL-2.0
"""Check which board edits can reuse a native export."""

import hashlib
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

REFRESH = Path(__file__).resolve().parent / "kernel/refresh"


class RefreshTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.kit = Path(tmp.name)
        self.repo = self.kit / "checkout"
        self.repo.mkdir()
        self.git("init", "-q")
        self.git("config", "user.name", "Native test")
        self.git("config", "user.email", "native@example.invalid")
        self.source = self.repo / "kernel/lib.rs"
        self.source.parent.mkdir()
        self.source.write_text("fn original() {}\n")
        tools = self.repo / "tools/riscv/tests/native/kernel"
        tools.mkdir(parents=True)
        for name in ("build", "make-image", "verify.py"):
            (tools / name).write_text(name)
        self.commit()
        (self.kit / "revision").write_text(self.git("rev-parse", "HEAD"))
        (self.kit / "compiler-commit").touch()
        (self.kit / "toolroot").mkdir()
        self.export = self.kit / "src/kernel/lib.rs"
        self.export.parent.mkdir(parents=True)
        self.export.write_bytes(self.source.read_bytes())
        digest = hashlib.sha256(self.export.read_bytes()).hexdigest()
        (self.kit / "sources.sha256").write_text(f"{digest}  src/kernel/lib.rs\n")
        templates = self.kit / "src/osdk/src/base_crate"
        templates.mkdir(parents=True)
        (templates / "main.rs.template").write_text("#TARGET_NAME#")
        (templates / "riscv64.ld.template").touch()
        boot = self.kit / "src/boot"
        (boot / "src").mkdir(parents=True)
        (boot / "src/main.rs").write_text("asterinas")
        (boot / "riscv64.ld").touch()

    def git(self, *args):
        return subprocess.check_output(
            ["git", *args], cwd=self.repo, text=True
        ).strip()

    def commit(self):
        self.git("add", ".")
        self.git("commit", "-qm", "Test revision")

    def refresh(self, *args):
        return subprocess.run(
            ["bash", REFRESH, self.repo, *args],
            cwd=self.kit,
            capture_output=True,
            text=True,
        )

    def test_clean_edit_and_new_digests(self):
        self.source.write_text("fn edited() {}\n")
        self.assertNotEqual(self.refresh().returncode, 0)
        self.commit()
        result = self.refresh()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.source.read_bytes(), self.export.read_bytes())
        subprocess.run(
            ["sha256sum", "--quiet", "-c", "sources.sha256"], cwd=self.kit, check=True
        )

    def test_reverted_source_is_newer_than_cached_input(self):
        self.source.write_text("fn cached() {}\n")
        self.commit()
        cached = self.git("rev-parse", "HEAD")
        self.source.write_bytes(self.export.read_bytes())
        self.commit()
        os.utime(self.export, (1, 1))
        result = self.refresh(cached)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertGreater(self.export.stat().st_mtime, 1)

    def test_manifest_change_requires_new_kit(self):
        (self.repo / "Cargo.toml").touch()
        self.commit()
        result = self.refresh()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("new kit required", result.stderr)

    def test_add_module_and_verify_manifest(self):
        new = self.source.parent / "fs/fuse/mod.rs"
        new.parent.mkdir(parents=True)
        new.write_text("fn init() {}\n")
        self.commit()
        result = self.refresh()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.export.parent / "fs/fuse/mod.rs").read_bytes(), new.read_bytes())
        self.assertIn("  src/kernel/fs/fuse/mod.rs", (self.kit / "sources.sha256").read_text())
        subprocess.run(["sha256sum", "--quiet", "-c", "sources.sha256"], cwd=self.kit, check=True)

    def test_new_module_cannot_follow_export_symlink(self):
        (self.source.parent / "fs").mkdir()
        (self.source.parent / "fs/mod.rs").touch()
        self.commit()
        (self.export.parent / "fs").symlink_to(self.kit / "toolroot")
        self.assertNotEqual(self.refresh().returncode, 0)
        self.assertFalse((self.kit / "toolroot/mod.rs").exists())

    def test_added_module_cannot_replace_export_file(self):
        (self.source.parent / "new.rs").touch()
        self.commit()
        target = self.export.parent / "new.rs"
        target.write_text("preserve")
        self.assertNotEqual(self.refresh().returncode, 0)
        self.assertEqual(target.read_text(), "preserve")
