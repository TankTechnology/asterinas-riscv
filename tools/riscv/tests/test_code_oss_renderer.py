# SPDX-License-Identifier: MPL-2.0
"""A zygote or an arbitrary choice from multiple renderers is insufficient."""

import runpy
import unittest
from pathlib import Path
from unittest.mock import Mock

SCRIPT = Path(__file__).resolve().parents[1] / "apps/code-oss/check_renderer.py"
Pipe = runpy.run_path(str(SCRIPT))["Pipe"]


class RendererTest(unittest.TestCase):
    @staticmethod
    def snapshot(*ids, title="fixture.txt"):
        window = {
            "type": "page",
            "title": title,
            "url": "vscode-file://vscode-app/workbench/workbench.html",
            "targetId": "the-window",
        }
        processes = [{"type": "zygote", "id": 9}]
        processes.extend({"type": "renderer", "id": pid} for pid in ids)
        return [{"targetInfos": [window]}, {"processInfo": processes}]

    def test_identification(self):
        pipe = Mock()
        pipe.request.side_effect = self.snapshot(12) * 2
        self.assertEqual(Pipe.identify(pipe, "fixture.txt"), 12)

    def test_missing_or_ambiguous(self):
        for sample in (
            self.snapshot(),
            self.snapshot(12, 13),
            self.snapshot(12) + self.snapshot(13),
        ):
            with self.subTest(sample=sample), self.assertRaises(RuntimeError):
                Pipe.identify(Mock(request=Mock(side_effect=sample)), "fixture.txt")

    def test_wrong_window(self):
        pipe = Mock()
        pipe.request.side_effect = self.snapshot(12, title="other.txt")
        with self.assertRaises(AssertionError):
            Pipe.identify(pipe, "fixture.txt")
