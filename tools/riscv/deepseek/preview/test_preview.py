# SPDX-License-Identifier: MPL-2.0
import http.client
import json
import threading
import unittest
from urllib.parse import quote

from preview import Preview, decode


class PreviewTest(unittest.TestCase):
    def test_reject_paths(self):
        for bad in ["/etc/xx.html", "../outside.html", ".hidden.html", "x.js",
                    "dir/../doc.html", "dir//file.html", "C:\\x.html", "a\x00.html"]:
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                decode(json.dumps({bad: "YQ=="}))

    def test_receipt_and_rollback(self):
        with Preview() as server:
            handler = threading.Thread(target=server.serve_forever, daemon=True)
            handler.start()
            conn = http.client.HTTPConnection(server.host, timeout=5)
            auth = {"Authorization": "Bearer " + server.key}
            page = "目录/你好 世界.html"
            data = json.dumps({page: "YQ==", "目录/style.css": "Yg=="})
            def call(code, path, body=None, headers=None):
                conn.request("GET" if body is None else "PUT", path, body, headers or {})
                response = conn.getresponse()
                self.assertEqual(code, response.status)
                return response.read()
            call(403, "/publish", data)
            call(403, "/publish", data, dict(auth, Origin="http://other"))
            call(200, "/publish", data, auth)
            call(400, "/publish", "{}", auth)
            call(404, "/current")
            self.assertEqual(server.version, 1)
            url = server.viewer + "v1/" + quote(page)
            self.assertEqual(call(200, url), b"a")
            self.assertEqual(call(200, server.viewer + "v1/" + quote("目录/style.css")), b"b")
            call(200, "/publish", data, auth)
            call(404, url)
            conn.close()
            server.shutdown()
            handler.join()
