# SPDX-License-Identifier: MPL-2.0
"""Test the local HTTP fixture separately from the Firefox acceptance run."""

import hashlib
import http.client
import json
import runpy
import tempfile
import threading
import unittest
import zipfile
from http.server import ThreadingHTTPServer
from pathlib import Path
from unittest.mock import Mock

SCRIPT = Path(__file__).resolve().parents[1] / "apps/guest/check_downloads.py"
fixture = runpy.run_path(str(SCRIPT))


class DownloadTest(unittest.TestCase):
    def setUp(self):
        server = ThreadingHTTPServer(("127.0.0.1", 0), fixture["Handler"])
        server.stats = []
        server.stop = threading.Event()
        thread = threading.Thread(target=server.serve_forever, args=(0.01,))
        self.addCleanup(server.server_close)
        thread.start()
        self.addCleanup(thread.join, 2)
        self.addCleanup(server.shutdown)
        self.addCleanup(server.stop.set)
        self.server = server

    def request(self, path, **headers):
        client = http.client.HTTPConnection(*self.server.server_address, timeout=5)
        try:
            client.request("GET", path, headers=headers)
            response = client.getresponse()
            return response.status, response.read()
        finally:
            client.close()

    def test_lengths_and_content(self):
        for name, size in [("small", 65536), ("large", 8388608), ("retry", 8388608)]:
            status, body = self.request("/" + name)
            self.assertEqual(status, 200)
            self.assertEqual(len(body), size)
            self.assertEqual(
                hashlib.sha256(body).digest(),
                hashlib.sha256(bytes(range(256)) * (size // 256)).digest(),
            )
            self.assertIn(
                {"request": name, "sent": size, "range": None}, self.server.stats
            )

    def test_reject_unknown_request_and_foreign_host(self):
        self.assertEqual(self.request("/other")[0], 404)
        self.assertEqual(self.request("/large", Host="example.invalid")[0], 400)
        self.assertFalse(self.server.stats)

    def test_observer_is_temporary(self):
        remote = Mock()
        host = f"http://127.0.0.1:{self.server.server_port}/"
        with tempfile.TemporaryDirectory() as root:
            fixture["install_observer"](remote, Path(root), host)
            file = Path(root) / "observer.xpi"
            remote.command.assert_called_once_with(
                "Addon:Install", {"path": str(file), "temporary": True}
            )
            with zipfile.ZipFile(file) as archive:
                manifest = json.loads(archive.read("manifest.json"))
                self.assertEqual(manifest["permissions"], ["downloads"])
                self.assertEqual(
                    manifest["content_scripts"][0]["matches"], ["http://127.0.0.1/*"]
                )
                for script in ["content.js", "background.js"]:
                    self.assertIn(host.encode(), archive.read(script))
