#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0

from __future__ import annotations

import json
import tempfile
import unittest
from unittest import mock
from pathlib import Path

from tools.riscv.observe import snapshot


SAMPLE_OUTPUT = """\
=== asterinas-observe: uptime
1234.50 4321.00
=== asterinas-observe: loadavg
0.50 0.25 0.10 2/345 6789
=== asterinas-observe: meminfo
MemTotal:        8000000 kB
MemFree:         4000000 kB
MemAvailable:    6000000 kB
Cached:          1000000 kB
=== asterinas-observe: pressure_cpu
some avg10=1.25 avg60=0.50 avg300=0.10 total=12345
full avg10=0.00 avg60=0.00 avg300=0.00 total=0
=== asterinas-observe: pressure_io
=== asterinas-observe: pressure_memory
=== asterinas-observe: security
capability_denied=7 alien_access_denied=2 ptrace_attach=3
=== asterinas-observe: blocked_tasks
/proc/42/task/42/status D (disk sleep)
=== asterinas-observe: disk
Filesystem      Size  Used Avail Use% Mounted on
/dev/mmcblk0p2  3.0G  2.2G  679M  77% /
=== asterinas-observe: failed_units
asterinas-dns-shim.service loaded failed failed DNS
"""


class ObserveSnapshotTest(unittest.TestCase):
    def test_ssh_uses_known_hosts_and_rejects_options(self) -> None:
        with mock.patch.object(snapshot.subprocess, "run") as call:
            call.return_value.returncode = 0
            snapshot.run_ssh("true", "board", 22, None)
            command = call.call_args.args[0]
            self.assertIn("StrictHostKeyChecking=yes", command)
            self.assertNotIn("UserKnownHostsFile=/dev/null", command)
            with self.assertRaises(ValueError):
                snapshot.run_ssh("true", "-not-a-host", 22, None)
            call.assert_called_once()

    def test_script_has_one_marker_per_section(self) -> None:
        script = snapshot.build_script()
        for name in snapshot.COMMANDS:
            self.assertIn(f"{snapshot.SECTION_MARKER} {name}", script)

    def test_parse_sections_keeps_each_body(self) -> None:
        sections = snapshot.parse_sections(SAMPLE_OUTPUT)
        self.assertEqual(
            sections["security"],
            "capability_denied=7 alien_access_denied=2 ptrace_attach=3",
        )
        self.assertEqual(sections["pressure_io"], "")

    def test_parsed_fields(self) -> None:
        parsed = snapshot.Snapshot("test", snapshot.parse_sections(SAMPLE_OUTPUT)).parse()
        self.assertAlmostEqual(parsed["uptime"]["up_s"], 1234.5)
        self.assertAlmostEqual(parsed["loadavg"]["one"], 0.5)
        self.assertEqual(parsed["meminfo"]["MemAvailable"], "6000000 kB")
        self.assertEqual(parsed["pressure"]["cpu"]["some"]["avg10"], 1.25)
        self.assertEqual(
            parsed["security"],
            {"capability_denied": 7, "alien_access_denied": 2, "ptrace_attach": 3},
        )
        self.assertEqual(
            parsed["blocked_tasks"],
            [{"pid": "42", "tid": "42", "state": "D (disk sleep)"}],
        )
        self.assertEqual(parsed["disk"]["Use%"], "77%")
        self.assertEqual(len(parsed["failed_units"]), 1)

    def test_blocked_task_paths_must_be_task_status(self) -> None:
        self.assertEqual(snapshot.parse_blocked_tasks("/proc/1/status D"), [])
        self.assertEqual(
            snapshot.parse_blocked_tasks("/proc/7/task/9/status D (disk sleep)"),
            [{"pid": "7", "tid": "9", "state": "D (disk sleep)"}],
        )

    def test_summary_is_stable(self) -> None:
        text = snapshot.render_summary(
            snapshot.Snapshot("test", snapshot.parse_sections(SAMPLE_OUTPUT))
        )
        self.assertIn("source: test", text)
        self.assertIn("blocked tasks: 1", text)
        self.assertIn("security: alien_access_denied=2 capability_denied=7 ptrace_attach=3", text)

    def test_output_file_is_json(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "snapshot.json"
            payload = {
                "source": "test",
                "parsed": snapshot.Snapshot(
                    "test", snapshot.parse_sections(SAMPLE_OUTPUT)
                ).parse(),
                "sections": snapshot.parse_sections(SAMPLE_OUTPUT),
            }
            output.write_text(json.dumps(payload))
            loaded = json.loads(output.read_text())
            self.assertEqual(loaded["source"], "test")
            self.assertEqual(loaded["parsed"]["security"]["ptrace_attach"], 3)


if __name__ == "__main__":
    unittest.main()
