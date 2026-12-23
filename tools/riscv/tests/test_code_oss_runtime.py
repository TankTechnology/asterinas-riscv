# SPDX-License-Identifier: MPL-2.0
"""Exercise the offline Code - OSS package verifier with local fixtures."""

import base64
import hashlib
import io
import runpy
import tarfile
import tempfile
import unittest
from pathlib import Path

PACKAGER = Path(__file__).resolve().parents[1] / "apps/code-oss/package_runtime.py"
unpack = runpy.run_path(str(PACKAGER))["unpack"]


class PackageTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.dest = self.root / "result"
        self.key = "node_modules/@github/copilot-sdk/node_modules/zod"

    def fixture(self, path="package/package.json"):
        archive = self.root / "dep.tgz"
        data = b'{"name":"zod","version":"1"}'
        with tarfile.open(archive, "w:gz") as output:
            member = tarfile.TarInfo(path)
            member.size = len(data)
            output.addfile(member, io.BytesIO(data))
        digest = base64.b64encode(
            hashlib.sha512(archive.read_bytes()).digest()
        ).decode()
        self.lock = {
            self.key: {
                "version": "1",
                "resolved": "npm/dep.tgz",
                "integrity": "sha512-" + digest,
            }
        }

    def install(self):
        unpack(self.lock, self.key.removeprefix("node_modules/"), self.root, self.dest)

    def test_nested(self):
        self.fixture()
        self.install()
        self.assertTrue((self.dest / "package.json").is_file())

    def test_corrupt_archive(self):
        self.fixture()
        (self.root / "dep.tgz").write_bytes(b"wrong")
        with self.assertRaisesRegex(ValueError, "lockfile mismatch"):
            self.install()
        self.assertFalse(self.dest.exists())

    def test_wrong_version(self):
        self.fixture()
        self.lock[self.key]["version"] = "2"
        with self.assertRaises(ValueError):
            self.install()
        self.assertFalse(self.dest.exists())

    def test_outside_package(self):
        self.fixture("../escaped")
        with self.assertRaises(tarfile.FilterError):
            self.install()
        self.assertFalse((self.root / "escaped").exists())
