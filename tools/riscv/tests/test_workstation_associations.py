# SPDX-License-Identifier: MPL-2.0
"""Check focus, content and dialog attribution without a desktop session."""

import runpy
import sys
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

SCRIPT = Path(__file__).resolve().parents[1] / "apps/guest/check_associations.py"


class Node(list):
    def __init__(self, name, *items, role="frame", pid=None):
        super().__init__(items)
        self.name = name
        self.role = role
        self.pid = pid
        self.childCount = len(self)

    def __bool__(self):
        return True

    def get_process_id(self):
        return self.pid

    def getRoleName(self):
        return self.role


class AssociationTests(unittest.TestCase):
    def setUp(self):
        modules = {
            "gi.repository": SimpleNamespace(Gio=None),
            "PIL": SimpleNamespace(Image=None, ImageDraw=None),
            "Xlib": SimpleNamespace(X=None, display=None, error=None),
            "pyatspi": Mock(),
        }
        self.enterContext(patch.dict(sys.modules, modules))
        self.desktop = modules["pyatspi"].Registry.getDesktop
        self.probe = runpy.run_path(str(SCRIPT))
        self.globals = self.probe["active_id"].__globals__
        self.globals.update(event=Mock(), root=object(), data=Mock())

    def test_transient_focus(self):
        self.globals["data"].side_effect = [None, [], [71]]
        active = self.probe["active_id"]
        self.assertIsNone(active())
        self.assertIsNone(active())
        self.assertEqual(active(), 71)

    def test_archive_requires_matching_pid_and_title(self):
        self.desktop.return_value = [
            Node("archive", Node("test.zip", Node("marker.txt")), pid=73),
            Node("archive", Node("other.zip", Node("marker.txt")), pid=74),
        ]
        find = self.probe["accessibility"]
        self.assertFalse(find(74, "marker.txt", "test.zip"))
        self.assertFalse(find(73, "missing.txt", "test.zip"))
        self.assertTrue(find(73, "marker.txt", "test.zip"))

    def test_thumbnail_warning_must_be_in_a_dialog(self):
        warning = "thumbnailer-service can not be reached"
        node = Node("image", Node(warning, role="label"))
        self.desktop.return_value = [Node("Ristretto", node, pid=82)]
        find = self.probe["accessibility"]
        self.assertFalse(find(82, warning, None))
        node.role = "alert"
        self.assertFalse(find(83, warning, None))
        self.assertTrue(find(82, warning, None))
