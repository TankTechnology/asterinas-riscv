# SPDX-License-Identifier: MPL-2.0
"""Exercise the desktop session with disposable children and no X server."""

from pathlib import Path
import subprocess
import tempfile
import unittest


SESSION = Path(__file__).resolve().parents[1] / "debian/rootfs/desktop_m5_session.sh"


class DesktopSupervisorTests(unittest.TestCase):
    def exercise(self, client, manager="sleep .4"):
        with tempfile.TemporaryDirectory() as work:
            script = SESSION.read_text().split('if [[ "${1-}" == --online-user-session', 1)[0]
            script = script.replace("/usr/bin/pcmanfm", "./client").replace(
                "/usr/bin/lxpanel", "./panel"
            ).replace("/usr/bin/sleep 1", "sleep .05")
            for name, body in (("client", client), ("panel", "exec sleep 3")):
                path = Path(work) / name
                path.write_text("#!/bin/bash\n" + body + "\n")
                path.chmod(0o700)
            script += """
ulimit -c 0
emit_stage() { echo "$*"; }
trap 'jobs -pr | xargs -r kill 2>/dev/null || true' EXIT
( %s ) &
window_manager_pid=$!
run_desktop_shell
""" % manager
            result = subprocess.run(
                ["bash", "-c", script], cwd=work, text=True, capture_output=True, timeout=5
            )
            self.assertEqual(result.stdout.count("desktop-start "), 1, result)
            self.assertEqual(result.stdout.count("panel-start "), 1, result)
            return result

    def test_bounded_restart(self):
        result = self.exercise("kill -SEGV $$")
        self.assertEqual(result.returncode, 0, result)
        self.assertEqual(result.stdout.count("status=139"), 2, result)
        self.assertEqual(result.stdout.count("desktop-restart "), 1, result)

    def test_respects_exit_and_termination(self):
        for client in ("exit 0", "kill -TERM $$", "exit 1"):
            with self.subTest(client=client):
                result = self.exercise(client)
                self.assertEqual(result.returncode, 0, result)
                self.assertIn("desktop-exit ", result.stdout)
                self.assertNotIn("desktop-restart", result.stdout)

    def test_manager_exit_wins_during_backoff(self):
        result = self.exercise("kill -ABRT $$", "sleep .025; exit 17")
        self.assertEqual(result.returncode, 17, result)
        self.assertNotIn("desktop-restart", result.stdout)
