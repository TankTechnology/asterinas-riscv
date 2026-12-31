#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""M6: E2B-Compatible Sandbox REST API + OCI Runtime Bundle Runner for Asterinas."""

from __future__ import annotations

import argparse
import http.server
import importlib.machinery
import importlib.util
import json
import os
import socketserver
import sys
import uuid
from pathlib import Path

ASTER_BOX_PATH = Path(os.environ.get("ASTER_BOX_BIN", "/usr/local/bin/aster-box"))
if not ASTER_BOX_PATH.exists():
    ASTER_BOX_PATH = Path(__file__).resolve().parent / "aster-box"

_loader = importlib.machinery.SourceFileLoader("aster_box_core", str(ASTER_BOX_PATH))
_spec = importlib.util.spec_from_loader("aster_box_core", _loader)
assert _spec is not None
core = importlib.util.module_from_spec(_spec)
_loader.exec_module(core)


def run_oci_bundle(bundle_dir: Path, name: str) -> int:
    """Minimal OCI Runtime Spec (config.json) launcher backed by aster-box."""
    cfg = json.loads((bundle_dir / "config.json").read_text())
    proc = cfg.get("process", {})
    args = proc.get("args", ["/bin/sh"])
    cwd = proc.get("cwd", "/work")
    hostname = cfg.get("hostname", name)
    mem_mb = 512
    pids_max = 64
    res = cfg.get("linux", {}).get("resources", {})
    if res.get("memory", {}).get("limit"):
        mem_mb = max(32, int(res["memory"]["limit"]) // (1024 * 1024))
    if res.get("pids", {}).get("limit"):
        pids_max = max(8, int(res["pids"]["limit"]))

    core.create_box(hostname, mem_mb=mem_mb, pids_max=pids_max)
    try:
        cp = core.exec_box(hostname, args, workdir=cwd)
        return cp.returncode
    finally:
        core.rm_box(hostname)


class E2BHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        sys.stderr.write(f"[aster-e2b] {self.address_string()} - {fmt % args}\n")

    def _send_json(self, code: int, obj: object) -> None:
        raw = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def _read_json(self) -> dict:
        n = int(self.headers.get("Content-Length", "0"))
        return json.loads(self.rfile.read(n).decode()) if n > 0 else {}

    def do_GET(self):
        if self.path == "/sandboxes":
            boxes = core.list_boxes()
            self._send_json(200, [{"sandboxID": b["name"], "templateID": "asterinas-base", "memMB": b["mem_mb"], "pids": b["pids_current"]} for b in boxes])
            return
        self._send_json(404, {"error": "not found"})

    def do_POST(self):
        try:
            parts = [p for p in self.path.split("/") if p]
            body = self._read_json()
            # POST /sandboxes
            if parts == ["sandboxes"]:
                sid = body.get("sandboxID") or f"sb-{uuid.uuid4().hex[:8]}"
                meta = core.create_box(
                    sid,
                    mem_mb=int(body.get("memoryMB", 512)),
                    pids_max=int(body.get("pidsMax", 64)),
                    proxy_url=body.get("proxyURL") or None,
                )
                self._send_json(201, {"sandboxID": sid, "createMs": meta["create_ms"], "clientID": "asterinas"})
                return
            # POST /sandboxes/{id}/commands
            if len(parts) == 3 and parts[0] == "sandboxes" and parts[2] == "commands":
                sid = parts[1]
                cmd = body.get("cmd") or body.get("command", "true")
                cp = core.exec_box(sid, ["bash", "-c", cmd], workdir=body.get("cwd", "/work"), capture=True)
                self._send_json(200, {"exitCode": cp.returncode, "stdout": cp.stdout, "stderr": cp.stderr})
                return
            # POST /sandboxes/{id}/snapshot
            if len(parts) == 3 and parts[0] == "sandboxes" and parts[2] == "snapshot":
                sid = parts[1]
                snap = body.get("snapshotID") or f"snap-{uuid.uuid4().hex[:8]}"
                res = core.snapshot_box(sid, snap)
                self._send_json(201, {"snapshotID": snap, "elapsedMs": res["elapsed_ms"]})
                return
            # POST /sandboxes/{id}/reset
            if len(parts) == 3 and parts[0] == "sandboxes" and parts[2] == "reset":
                ms = core.reset_box(parts[1])
                self._send_json(200, {"sandboxID": parts[1], "resetMs": ms})
                return
            self._send_json(404, {"error": "unknown endpoint"})
        except Exception as e:
            self._send_json(500, {"error": str(e)})

    def do_DELETE(self):
        parts = [p for p in self.path.split("/") if p]
        if len(parts) == 2 and parts[0] == "sandboxes":
            core.rm_box(parts[1])
            self._send_json(204, {})
            return
        self._send_json(404, {"error": "not found"})


class ThreadedTCPServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
    allow_reuse_address = True


def main() -> int:
    parser = argparse.ArgumentParser(prog="aster-oci-e2b")
    sub = parser.add_subparsers(dest="cmd", required=True)
    p_srv = sub.add_parser("serve-e2b")
    p_srv.add_argument("--host", default="0.0.0.0")
    p_srv.add_argument("--port", type=int, default=18092)
    p_oci = sub.add_parser("oci-run")
    p_oci.add_argument("--bundle", required=True)
    p_oci.add_argument("name")

    args = parser.parse_args()
    core.ensure_init()
    if args.cmd == "oci-run":
        return run_oci_bundle(Path(args.bundle), args.name)
    with ThreadedTCPServer((args.host, args.port), E2BHandler) as httpd:
        print(f"[aster-e2b] E2B-compatible API listening on http://{args.host}:{args.port}", flush=True)
        httpd.serve_forever()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
