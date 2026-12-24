# SPDX-License-Identifier: MPL-2.0
"""Exercise paired development with two local scratch repositories."""

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from tools.riscv.tests.native import dev


def git(repo, *args):
    return subprocess.check_output(["git", "-C", repo, *args], text=True).strip()


class PairTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.host = Path(directory.name) / "host"
        self.board = Path(directory.name) / "board"
        self.host.mkdir()
        git(self.host, "init", "-q", "-b", "main")
        self.commit(self.host, "base")
        git(self.host, "clone", "-q", str(self.host), str(self.board))
        bridge = Path(directory.name) / "bridge"
        bridge.write_text('cd "$(dirname "$0")/board" && exec "$@"\n')
        peer = patch.object(dev, "PEER", ["bash", str(bridge)])
        peer.start()
        self.addCleanup(peer.stop)
        self.addCleanup(os.chdir, Path.cwd())
        os.chdir(self.host)

    def commit(self, repo, data):
        (repo / "file").write_text(data)
        git(repo, "add", "file")
        git(repo, "-c", "user.name=Dev", "-c", "user.email=dev@example.invalid",
            "commit", "-qm", data)
        return git(repo, "rev-parse", "HEAD")

    def test_both_directions_and_noop(self):
        for source in [self.host, self.board]:
            rev = self.commit(source, source.name)
            self.assertEqual(dev.sync(), rev)
            self.assertEqual(dev.sync(), rev)
            self.assertEqual(git(self.board, "rev-parse", "HEAD"), rev)
            self.assertEqual(git(self.host, "rev-parse", "HEAD"), rev)

    def test_dirty_board_preserves_changes(self):
        self.commit(self.host, "next")
        (self.board / "file").write_text("private edits")
        with self.assertRaisesRegex(RuntimeError, "clean"):
            dev.sync()
        self.assertEqual((self.board / "file").read_text(), "private edits")

    def test_diverged_heads_are_preserved(self):
        local = self.commit(self.host, "host")
        remote = self.commit(self.board, "board")
        with self.assertRaisesRegex(RuntimeError, "fast-forward"):
            dev.sync()
        self.assertEqual(dev.revision(), local)
        self.assertEqual(dev.revision(peer=True), remote)

    def test_requests_are_data_only(self):
        rev, nonce = "a" * 40, "b" * 32
        for action in ["build", "run"]:
            self.assertEqual(dev.parse_request(f"{action} {rev} {nonce}"),
                             (action, rev, nonce))
        for line in [f"sync {rev} {nonce}", f"run HEAD {nonce}",
                     f"build {rev} ../reply", f"run {rev} {nonce} extra"]:
            with self.assertRaises(ValueError):
                dev.parse_request(line)

    def test_build_receipt_records_warnings(self):
        def build(directory, name, command):
            (directory / "kernel.Image").write_bytes(bytes(128))
            (directory / "warnings.log").write_text("shutdown warning")
            return 0.1

        results = self.host.parent / "results"
        rev = dev.revision()
        with patch.dict(os.environ, ASTER_RESULTS=str(results)), patch.object(
            dev, "execute", side_effect=build
        ):
            self.assertTrue(dev.pipeline("build", rev))
        receipt, = results.glob("*/passed.json")
        data = json.loads(receipt.read_text())
        self.assertEqual(data["revision"], rev)
        self.assertEqual(data["warnings"], "warnings.log")

    def test_disconnected_peer_does_not_advance_either_checkout(self):
        rev = self.commit(self.host, "next")
        previous = git(self.board, "rev-parse", "HEAD")
        with patch.object(dev, "PEER", ["false"]):
            with self.assertRaises(subprocess.CalledProcessError):
                dev.sync()
        self.assertEqual(dev.revision(), rev)
        self.assertEqual(dev.revision(peer=True), previous)

    def test_mismatched_board_receipt_never_passes(self):
        def build(directory, name, command):
            if name == "board":
                (directory / "board.log").write_text("NATIVE_TEST_OK " + "0" * 40 + "\n")
            return 0.1

        results = self.host.parent / "results"
        with patch.dict(os.environ, ASTER_RESULTS=str(results)), patch.object(
            dev, "execute", side_effect=build
        ):
            with self.assertRaisesRegex(RuntimeError, "receipt"):
                dev.pipeline("test", dev.revision())
        self.assertEqual(list(results.glob("*/passed.json")), [])

    def test_unanswered_request_times_out_and_removes_pending_file(self):
        queue = self.host.parent / "queue"
        queue.mkdir()
        rev = dev.revision()
        with patch.object(dev, "QUEUE", queue), patch.object(
            dev.time, "monotonic", side_effect=[0, 26]
        ):
            with self.assertRaisesRegex(RuntimeError, "no reply"):
                dev.request("run", rev)
        self.assertEqual(list(queue.iterdir()), [])

    def test_selfhost_uses_the_requested_board_cache(self):
        with patch.object(dev, "BOARD", True), patch.dict(
            os.environ, ASTER_BOARD_WORKSPACE=str(self.host.parent)
        ), patch.object(dev, "revision", return_value="a" * 40), patch.object(
            dev.subprocess, "run"
        ) as run:
            with self.assertRaises(ValueError):
                dev.selfhost("../escape")
            run.assert_not_called()
            dev.selfhost("D")
            build, cache = run.call_args_list
            self.assertEqual(build.args[0][-1], self.host.parent / "D")
            self.assertEqual(build.args[0][-2], cache.args[0][-1])
