#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0

"""Unit tests for pure evidence checks in QEMU reliability gates."""

from __future__ import annotations

import contextlib
import io
import unittest

from tools.riscv.qemu import cgroup_oom_gate as oom_gate
from tools.riscv.qemu import ext4_journal_crash_gate as j_gate


class CgroupOomGateTests(unittest.TestCase):
    def test_valid_serial_evidence_is_accepted(self) -> None:
        log = "\n".join([
            "CGROUP_OOM_VICTIM_SIGKILL",
            "CGROUP_OOM_EVENTS_OK oom=1 oom_kill=1",
            "CGROUP_OOM_SURVIVOR_OK",
            "CGROUP_OOM_CURRENT 0",
            "CGROUP_OOM_GATE_PASS",
        ])
        ev = oom_gate.evaluate_serial_log(log)
        self.assertEqual(ev["oom_kill"], 1)
        self.assertEqual(ev["memory_current_after_exit"], 0)

    def test_rejects_missing_victim_kill_or_leaked_pages(self) -> None:
        base = [
            "CGROUP_OOM_EVENTS_OK oom=1 oom_kill=1",
            "CGROUP_OOM_SURVIVOR_OK",
            "CGROUP_OOM_GATE_PASS",
        ]
        leaked = "\n".join(["CGROUP_OOM_VICTIM_SIGKILL", *base, "CGROUP_OOM_CURRENT 8388608"])
        with self.assertRaises(oom_gate.GateError):
            oom_gate.evaluate_serial_log(leaked)
        failed = "\n".join([
            "CGROUP_OOM_VICTIM_SIGKILL", *base, "CGROUP_OOM_CURRENT 0",
            "CGROUP_OOM_FAIL stage=x detail=1",
        ])
        with self.assertRaises(oom_gate.GateError):
            oom_gate.evaluate_serial_log(failed)


class JournalCrashGateTests(unittest.TestCase):
    def test_committed_and_uncommitted_expectations(self) -> None:
        common = "JOURNAL_KEEP_OK\nJOURNAL_VERIFY_OK\n"
        ok1 = j_gate.evaluate_recovery(
            1, common + "JOURNAL_TXN_UNCOMMITTED_OK\n", 0, "AFTER_REPLAY_OK\n", None
        )
        self.assertFalse(ok1["committed_txn_replayed"])
        ok3 = j_gate.evaluate_recovery(
            3, common + "JOURNAL_TXN_COMMITTED_EXACT\n", 0, "AFTER_REPLAY_OK\n",
            "RECOVER_PAYLOAD_v1\n",
        )
        self.assertTrue(ok3["committed_txn_replayed"])

    def test_rejects_replayed_uncommitted_or_wrong_fsck(self) -> None:
        common = "JOURNAL_KEEP_OK\nJOURNAL_VERIFY_OK\n"
        with self.assertRaises(j_gate.GateError):
            j_gate.evaluate_recovery(
                1, common, 0, "AFTER_REPLAY_OK\n", "RECOVER_PAYLOAD_v1\n"
            )
        with self.assertRaises(j_gate.GateError):
            j_gate.evaluate_recovery(
                2, common + "JOURNAL_TXN_COMMITTED_EXACT\n", 1, "AFTER_REPLAY_OK\n",
                "RECOVER_PAYLOAD_v1\n",
            )

    def test_argument_validation_rejects_bad_bounds(self) -> None:
        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit):
                j_gate.main(["--output-dir", "/tmp/nonexistent-jgate", "--timeout", "0"])
            with self.assertRaises(SystemExit):
                j_gate.main(["--output-dir", "/tmp/nonexistent-jgate", "--loglevel", "9"])
            with self.assertRaises(SystemExit):
                oom_gate.main(["--output-dir", "/tmp/nonexistent-ogate", "--timeout", "-1"])


if __name__ == "__main__":
    unittest.main()
