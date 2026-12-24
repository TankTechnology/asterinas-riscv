# SPDX-License-Identifier: MPL-2.0
"""Regression checks for the native subset exporter and its build assertions."""

import contextlib
import hashlib
import subprocess
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest.mock import patch

from tools.riscv.tests.native import prepare
from tools.riscv.tests.native.graph import builds


class ExportTests(unittest.TestCase):
    def test_subset_keeps_workspace_dependencies(self):
        manifest = Path("Cargo.toml").read_text()
        source = tomllib.loads(manifest)["workspace"]
        for case, members in prepare.MEMBERS.items():
            with self.subTest(case=case):
                workspace = tomllib.loads(prepare.subset(manifest, members))[
                    "workspace"
                ]
                self.assertEqual(workspace["members"], members)
                for field in ("lints", "package", "resolver"):
                    self.assertEqual(workspace[field], source[field])
                if case in {"metal", "decoder"}:
                    for dep in prepare.DEPENDENCIES:
                        self.assertEqual(
                            workspace["dependencies"][dep], source["dependencies"][dep]
                        )
                else:
                    self.assertNotIn("dependencies", workspace)

    def test_missing_dependency(self):
        manifest = (
            Path("Cargo.toml").read_text().replace("lending-iterator =", "other =")
        )
        with self.assertRaisesRegex(ValueError, "missing dependency"):
            prepare.subset(manifest, prepare.DECODER)

    def test_checksum_changes_identity(self):
        lock = '[[package]]\nname="test"\nsource="registry"\nversion="1"\nchecksum="a"'
        self.assertNotEqual(prepare.external(lock), prepare.external(lock[:-2] + 'b"'))

    def test_collision_preserves_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            existing = root / "keep"
            existing.write_text("keep")
            with self.assertRaises(FileExistsError):
                prepare.export("HEAD", "base", root)
            self.assertEqual(existing.read_text(), "keep")

    def test_no_partial_export(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with (
                patch.object(
                    subprocess,
                    "run",
                    side_effect=subprocess.CalledProcessError(1, "git"),
                ),
                self.assertRaises(subprocess.CalledProcessError),
            ):
                prepare.export("HEAD", "base", root / "out")
            self.assertEqual(list(root.iterdir()), [])

    def test_failed_build_restores_fixture(self):
        fixture = prepare.FIXTURES / "graph/limits/src/lib.rs"
        digest = hashlib.sha256(fixture.read_bytes()).digest()
        with tempfile.TemporaryDirectory() as tmp, contextlib.chdir(tmp):
            Path("limits/src").mkdir(parents=True)
            leaf = Path("limits/src/lib.rs")
            leaf.write_bytes(fixture.read_bytes())
            with (
                patch.object(
                    builds,
                    "build",
                    side_effect=[None, None, None, RuntimeError("failed")],
                ),
                self.assertRaisesRegex(RuntimeError, "failed"),
            ):
                builds.main()
            self.assertEqual(hashlib.sha256(leaf.read_bytes()).digest(), digest)
