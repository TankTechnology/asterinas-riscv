# SPDX-License-Identifier: MPL-2.0

import subprocess
import tempfile
import unittest

from tools.riscv.megrez.board.probe_summary import (
    add_matrix_summary,
    add_summary,
    verify_matrix_summary,
    verify_summary,
)


class ProbeSummaryTests(unittest.TestCase):
    def setUp(self):
        self.names = ["one", "two"]
        self.template = (
            "snapshot() { :; }; probe_failed=0; "
            "echo PROBE_BEGIN one; r=0; echo PROBE_END one $r; "
            "echo PROBE_BEGIN two; r=0; echo PROBE_END two $r; "
            "snapshot final; test $probe_failed -eq 0"
        )

    def test_round_trip_and_line_loss(self):
        init = add_summary(self.template)
        script = init.replace("/run/probe-results", "results")
        with tempfile.TemporaryDirectory() as directory:
            serial = subprocess.check_output(["sh", "-ec", script], cwd=directory, text=True)
        self.assertEqual(verify_summary(serial, self.names), [])
        partial = serial.replace("PROBE_END one 0\n", "").replace("\n", "\r\n")
        self.assertEqual(verify_summary(partial, self.names), ["one"])
        with self.assertRaises(ValueError):
            add_summary(init)

    def test_reject_invalid_results(self):
        good = "PROBE_BEGIN one\nPROBE_END one 0\nPROBE_REPLAY one 0\n"
        for bad in (
            good.replace("END one 0", "END one 1"),
            good.replace("REPLAY one 0", "REPLAY one 2"),
            good.replace("PROBE_REPLAY one 0", ""),
            good.replace("BEGIN one", "BEGIN two"),
            good.replace("END one", "END one 0\nPROBE_END one"),
            good + "PROBE_REPLAY one 0\n",
            good + "PROBE_END one 0\n",
            good.replace("PROBE_END one 0", "PROBE_END one"),
            good.replace("PROBE_BEGIN one\n", ""),
        ):
            with self.subTest(serial=bad), self.assertRaises(ValueError):
                verify_summary(bad, ["one"])

    def test_reject_inconsistent_probes(self):
        with self.assertRaises(ValueError):
            add_summary(self.template.replace("END two", "END one"))


class MatrixSummaryTests(unittest.TestCase):
    def test_rows_survive_batch_overwrite_and_serial_loss(self):
        template = """snapshot() { :; }
probe_failed=0
for batch in first second; do
    echo "MATRIX_BEGIN $batch"
    n=1
    echo "ROW 1 case_$batch 7 0 0" >/run/rows
    cat /run/rows
    echo "MATRIX_COMPLETE $n"
done
snapshot final; test $probe_failed -eq 0
"""
        init = add_matrix_summary(template)
        expected = {"first": {"case_first": 7}, "second": {"case_second": 7}}
        with tempfile.TemporaryDirectory() as directory:
            serial = subprocess.check_output(
                ["sh", "-ec", init.replace("/run/", "./")], cwd=directory, text=True
            )
        self.assertEqual(verify_matrix_summary(serial, expected), [])
        row = "ROW 1 case_second 7 0 0"
        partial = serial.replace(row + "\n", "", 1).replace("\n", "\r\n")
        self.assertEqual(verify_matrix_summary(partial, expected), ["second " + row])
        with self.assertRaises(ValueError):
            add_matrix_summary(init)
        for bad in (
            serial.replace(" 7 0 0", " 7 0 1", 1),
            serial.replace(" 7 0 0", " 6 0 0"),
            serial.replace("MATRIX_COMPLETE 1", "MATRIX_COMPLETE 2"),
            serial.replace(row, row + "\n" + row, 1),
            serial.replace("MATRIX_REPLAY second", "MATRIX_REPLAY first"),
            serial.replace("MATRIX_REPLAY second " + row, ""),
            serial.replace("MATRIX_BEGIN first", "MATRIX_BEGIN second"),
        ):
            with self.subTest(serial=bad), self.assertRaises(ValueError):
                verify_matrix_summary(bad, expected)
