#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Serve static snapshots from an isolated DSH process in one desktop tab."""

import argparse
import base64
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path, PurePosixPath
import secrets
import subprocess
import sys
from urllib.parse import quote, unquote, urlsplit

LIMIT = 4 * 1024 * 1024
TYPES = {
    ".html": "text/html;charset=utf-8",
    ".css": "text/css;charset=utf-8",
    ".png": "image/png",
    ".jpg": "image/jpeg",
    ".jpeg": "image/jpeg",
    ".webp": "image/webp",
}
# Only this fixed viewer executes script. Published pages use an empty sandbox.
VIEWER = b"""<!doctype html><meta charset=utf-8><title>Asterinas Preview</title>
<style>body{margin:0;background:#fff}iframe{width:100vw;height:100vh;border:0;display:block}</style>
<iframe title="Static preview" sandbox referrerpolicy="no-referrer"></iframe>
<script>
let seen=0;
async function refresh(){
 try {
   const data=await (await fetch('current')).json();
   if(data.version!==seen) {
     const frame=document.querySelector('iframe');
     frame.onload=()=>{document.title='Asterinas Preview '+data.version};
     frame.src=data.url;
     seen=data.version;
   }
 } catch {document.title='Asterinas Preview (offline)'}
 setTimeout(refresh,1000)
}
refresh();
</script>"""


def decode(payload):
    manifest = json.loads(payload)
    if not isinstance(manifest, dict) or not 1 <= len(manifest) <= 64:
        raise ValueError("expected 1 to 64 files")
    files = {}
    for name, content in manifest.items():
        path = PurePosixPath(name)
        if (not name or len(name.encode()) > 512 or path.is_absolute()
                or any(not part or part.startswith(".") for part in name.split("/"))
                or "\\" in name or any(ord(c) < 32 for c in name)
                or path.suffix.lower() not in TYPES or not isinstance(content, str)):
            raise ValueError("invalid relative filename or type")
        data = base64.b64decode(content, validate=True)
        if not data:
            raise ValueError("empty file")
        if path.suffix.lower() in (".html", ".css"):
            data.decode("utf-8")
        files[name] = data
    if not next(iter(files)).lower().endswith(".html"):
        raise ValueError("first file must be HTML")
    return files


class Preview(HTTPServer):
    def __init__(self):
        super().__init__(("127.0.0.1", 0), Request)
        self.host = f"127.0.0.1:{self.server_port}"
        self.key = secrets.token_hex(32)
        self.viewer = "/" + secrets.token_hex(24) + "/"
        self.version = 0
        self.files = {}
        self.current = b'{"version":0}'

    def get_request(self):
        conn, peer = super().get_request()
        conn.settimeout(5)
        return conn, peer


class Request(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass  # Paths include the private viewing URL.

    def reply(self, data, mime="text/plain", *, viewer=False):
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("Referrer-Policy", "no-referrer")
        self.send_header("X-Content-Type-Options", "nosniff")
        policy = "default-src 'none'; base-uri 'none'; form-action 'none'; "
        if viewer:
            policy += "script-src 'unsafe-inline'; style-src 'unsafe-inline'; frame-src 'self'; connect-src 'self'; frame-ancestors 'none'"
        else:
            policy += "sandbox; style-src 'self' 'unsafe-inline'; img-src 'self' data:; frame-ancestors 'self'"
        self.send_header("Content-Security-Policy", policy)
        self.end_headers()
        self.wfile.write(data)

    def do_PUT(self):
        server = self.server
        if (self.path != "/publish" or self.headers.get("Host") != server.host
                or self.headers.get("Origin") or self.headers.get("Transfer-Encoding")
                or not secrets.compare_digest(self.headers.get("Authorization", "").encode(),
                                              ("Bearer " + server.key).encode())):
            return self.send_error(403)
        try:
            length = int(self.headers.get("Content-Length", "0"))
            if not 0 < length <= LIMIT:
                return self.send_error(413)
            payload = self.rfile.read(length)
            if len(payload) != length:
                raise ValueError("short body")
            files = decode(payload)
        except (ValueError, TypeError, RecursionError):
            return self.send_error(400, "Invalid static snapshot")
        version = server.version + 1
        digest = hashlib.sha256(payload).hexdigest()
        meta = {"version": version, "sha256": digest}
        url = f"v{version}/" + quote(next(iter(files)))
        server.current = json.dumps(dict(meta, url=url)).encode()
        server.files, server.version = files, version
        print("PUBLISHED", version, len(files), digest, flush=True)
        self.reply(json.dumps(meta).encode(), "application/json")

    def do_GET(self):
        server = self.server
        if self.headers.get("Host") != server.host or not self.path.startswith(server.viewer):
            return self.send_error(404)
        path = self.path[len(server.viewer):]
        if not path:
            return self.reply(VIEWER, TYPES[".html"], viewer=True)
        if path == "current":
            return self.reply(server.current, "application/json")
        prefix = f"v{server.version}/"
        if not path.startswith(prefix):
            return self.send_error(404)
        name = unquote(urlsplit(path).path[len(prefix):])
        if name not in server.files:
            return self.send_error(404)
        self.reply(server.files[name], TYPES[PurePosixPath(name).suffix.lower()])
        print("SERVED", server.version, hashlib.sha256(server.files[name]).hexdigest(), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("ticket", type=Path, help="new private file for the publisher")
    args = parser.parse_args()
    if os.geteuid() == 0 or not os.environ.get("DISPLAY"):
        sys.exit("Run as the desktop user in a graphical session.")
    os.umask(0o077)
    with Preview() as server:
        with args.ticket.open("x") as ticket:
            json.dump({"port": server.server_port, "key": server.key}, ticket)
        try:
            url = "http://" + server.host + server.viewer
            opener = subprocess.Popen(["xdg-open", url], stdout=subprocess.DEVNULL,
                                      stderr=subprocess.DEVNULL)
            server.timeout = 1
            while True:
                server.handle_request()
                if opener.poll() not in (None, 0):
                    sys.exit(f"xdg-open exited with status {opener.returncode}")
        finally:
            args.ticket.unlink(missing_ok=True)


if __name__ == "__main__":
    main()
