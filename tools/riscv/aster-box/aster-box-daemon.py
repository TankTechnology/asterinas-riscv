#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""aster-box-daemon: Unified HTTP API, MCP (JSON-RPC 2.0) Server, and Embedded Web Dashboard."""

from __future__ import annotations

import argparse
import collections
import http.server
import importlib.machinery
import importlib.util
import json
import os
import socketserver
import sys
import threading
import time
from pathlib import Path

ASTER_BOX_PATH = Path(os.environ.get("ASTER_BOX_BIN", "/usr/local/bin/aster-box"))
if not ASTER_BOX_PATH.exists():
    ASTER_BOX_PATH = Path(__file__).resolve().parent / "aster-box"

_loader = importlib.machinery.SourceFileLoader("aster_box_core", str(ASTER_BOX_PATH))
_spec = importlib.util.spec_from_loader("aster_box_core", _loader)
assert _spec is not None
core = importlib.util.module_from_spec(_spec)
_loader.exec_module(core)

EVENT_LOG: collections.deque[dict] = collections.deque(maxlen=200)
LOG_LOCK = threading.Lock()


def record_event(action: str, name: str, detail: str = "") -> None:
    with LOG_LOCK:
        EVENT_LOG.appendleft({
            "ts": time.strftime("%H:%M:%S"),
            "action": action,
            "name": name,
            "detail": detail[:240],
        })


MCP_TOOLS = [
    {
        "name": "sandbox_create",
        "description": "Create an isolated Safe-Rust Asterinas COW sandbox (< 50 ms).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "mem_mb": {"type": "integer", "default": 512},
                "pids_max": {"type": "integer", "default": 64},
                "proxy_url": {"type": "string", "default": ""},
            },
            "required": ["name"],
        },
    },
    {
        "name": "sandbox_exec",
        "description": "Execute a shell command inside an isolated Asterinas sandbox.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "command": {"type": "string"},
                "workdir": {"type": "string", "default": "/work"},
            },
            "required": ["name", "command"],
        },
    },
    {
        "name": "sandbox_snapshot",
        "description": "Freeze current sandbox filesystem state into an immutable COW snapshot.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "snapshot": {"type": "string"},
            },
            "required": ["name", "snapshot"],
        },
    },
    {
        "name": "sandbox_reset",
        "description": "Atomically kill sandbox processes and reset filesystem to clean state.",
        "inputSchema": {
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "required": ["name"],
        },
    },
    {
        "name": "sandbox_destroy",
        "description": "Kill, unmount, and completely remove a sandbox.",
        "inputSchema": {
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "required": ["name"],
        },
    },
]


def handle_mcp_request(req: dict) -> dict:
    req_id = req.get("id")
    method = req.get("method", "")
    params = req.get("params") or {}

    if method == "initialize":
        return {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2024-11-05",
                "serverInfo": {"name": "aster-box-mcp", "version": "0.1.0"},
                "capabilities": {"tools": {}},
            },
        }
    if method == "tools/list":
        return {"jsonrpc": "2.0", "id": req_id, "result": {"tools": MCP_TOOLS}}
    if method == "tools/call":
        tool = params.get("name", "")
        args = params.get("arguments") or {}
        try:
            if tool == "sandbox_create":
                res = core.create_box(
                    args["name"],
                    mem_mb=int(args.get("mem_mb", 512)),
                    pids_max=int(args.get("pids_max", 64)),
                    proxy_url=args.get("proxy_url") or None,
                )
                record_event("create", args["name"], f"mem={res['mem_mb']}M {res['create_ms']}ms")
                text = json.dumps(res)
            elif tool == "sandbox_exec":
                cp = core.exec_box(
                    args["name"],
                    ["bash", "-c", args["command"]],
                    workdir=args.get("workdir", "/work"),
                    capture=True,
                )
                record_event("exec", args["name"], f"rc={cp.returncode} cmd={args['command'][:60]}")
                text = json.dumps({"returncode": cp.returncode, "stdout": cp.stdout, "stderr": cp.stderr})
            elif tool == "sandbox_snapshot":
                res = core.snapshot_box(args["name"], args["snapshot"])
                record_event("snapshot", args["name"], f"snap={args['snapshot']} {res['elapsed_ms']}ms")
                text = json.dumps(res)
            elif tool == "sandbox_reset":
                ms = core.reset_box(args["name"])
                record_event("reset", args["name"], f"{ms}ms")
                text = json.dumps({"name": args["name"], "reset_ms": ms})
            elif tool == "sandbox_destroy":
                core.rm_box(args["name"])
                record_event("destroy", args["name"], "removed")
                text = json.dumps({"removed": args["name"]})
            else:
                return {"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": f"Unknown tool: {tool}"}}
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"content": [{"type": "text", "text": text}]},
            }
        except Exception as e:
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"isError": True, "content": [{"type": "text", "text": str(e)}]},
            }
    return {"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": f"Unknown method: {method}"}}


DASHBOARD_HTML = """<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Asterinas Agent Box</title>
<style>
body{font-family:system-ui,-apple-system,sans-serif;background:#0f172a;color:#e2e8f0;margin:0;padding:20px}
.wrap{max-width:980px;margin:0 auto}
h1{font-size:22px;margin:0 0 6px;color:#38bdf8}
.sub{color:#94a3b8;font-size:13px;margin-bottom:18px}
.card{background:#1e293b;border:1px solid #334155;border-radius:10px;padding:16px;margin-bottom:16px}
.row{display:flex;gap:8px;flex-wrap:wrap;align-items:center}
input,button{padding:8px 12px;border-radius:6px;border:1px solid #475569;background:#0f172a;color:#f8fafc;font-size:13px}
button{cursor:pointer;background:#0284c7;border-color:#0284c7;font-weight:600}
button.warn{background:#d97706;border-color:#d97706}
button.danger{background:#dc2626;border-color:#dc2626}
table{width:100%;border-collapse:collapse;font-size:13px}
th,td{text-align:left;padding:8px;border-bottom:1px solid #334155}
pre{background:#020617;padding:10px;border-radius:6px;overflow:auto;max-height:220px;font-size:12px}
.badge{display:inline-block;padding:2px 8px;border-radius:99px;background:#065f46;color:#a7f3d0;font-size:11px}
</style>
</head>
<body>
<div class="wrap">
  <h1>Asterinas Agent Box</h1>
  <div class="sub">Safe-Rust Kernel Isolation &bull; OverlayFS COW Snapshots &bull; cgroup v2 + atomic cgroup.kill &bull; MCP Ready</div>
  <div class="card">
    <div class="row">
      <input id="bname" placeholder="sandbox name (e.g. agent-1)" value="agent-1">
      <input id="bmem" type="number" value="512" style="width:80px"> MB
      <input id="bpids" type="number" value="64" style="width:70px"> PIDs
      <button onclick="createBox()">+ New Sandbox</button>
      <button onclick="refresh()" style="background:#334155;border-color:#475569">Refresh</button>
    </div>
  </div>
  <div class="card">
    <h3 style="margin-top:0">Active Sandboxes</h3>
    <table><thead><tr><th>Name</th><th>PIDs</th><th>Mem (MB)</th><th>Create</th><th>Status</th><th>Actions</th></tr></thead>
    <tbody id="boxes"></tbody></table>
  </div>
  <div class="card">
    <h3 style="margin-top:0">Quick Exec</h3>
    <div class="row">
      <input id="ename" placeholder="sandbox" value="agent-1" style="width:140px">
      <input id="ecmd" placeholder="command" value="uname -a && hostname && id" style="flex:1">
      <button onclick="execCmd()">Run</button>
    </div>
    <pre id="eout">Output appears here...</pre>
  </div>
  <div class="card">
    <h3 style="margin-top:0">Recent Events</h3>
    <pre id="events">Loading...</pre>
  </div>
</div>
<script>
async function api(p, body){
  const r = await fetch(p, body ? {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(body)} : {});
  return r.json();
}
async function refresh(){
  const d = await api('/api/boxes');
  const tb = document.getElementById('boxes');
  tb.innerHTML = d.boxes.map(b => `<tr>
    <td><b>${b.name}</b></td><td>${b.pids_current}/${b.pids_max}</td><td>${b.mem_current_mb}/${b.mem_mb}</td>
    <td>${b.create_ms} ms</td><td><span class="badge">${b.mounted?'mounted':'idle'}</span></td>
    <td>
      <button class="warn" onclick="act('/api/boxes/reset','${b.name}')">Reset</button>
      <button class="danger" onclick="act('/api/boxes/rm','${b.name}')">Destroy</button>
    </td></tr>`).join('') || '<tr><td colspan="6" style="color:#64748b">No active sandboxes</td></tr>';
  document.getElementById('events').textContent = d.events.map(e => `[${e.ts}] ${e.action.toUpperCase()} ${e.name}: ${e.detail}`).join('\\n');
}
async function createBox(){
  await api('/api/boxes/create',{name:bname.value,mem_mb:+bmem.value,pids_max:+bpids.value});
  refresh();
}
async function act(p, name){ await api(p,{name}); refresh(); }
async function execCmd(){
  const r = await api('/api/boxes/exec',{name:ename.value,command:ecmd.value});
  eout.textContent = `rc=${r.returncode}\\n${r.stdout||''}${r.stderr||''}`;
  refresh();
}
refresh(); setInterval(refresh, 4000);
</script>
</body></html>
"""


class DaemonHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        sys.stderr.write(f"[aster-box-daemon] {self.address_string()} - {fmt % args}\n")

    def _send_json(self, code: int, obj: dict) -> None:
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
        if self.path == "/" or self.path == "/index.html":
            raw = DASHBOARD_HTML.encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
            return
        if self.path == "/api/boxes":
            with LOG_LOCK:
                ev = list(EVENT_LOG)
            self._send_json(200, {"boxes": core.list_boxes(), "events": ev})
            return
        if self.path == "/health":
            self._send_json(200, {"status": "ok", "kernel": os.uname().release})
            return
        self._send_json(404, {"error": "not found"})

    def do_POST(self):
        try:
            body = self._read_json()
            if self.path == "/mcp":
                self._send_json(200, handle_mcp_request(body))
                return
            if self.path == "/api/boxes/create":
                res = core.create_box(
                    body["name"],
                    mem_mb=int(body.get("mem_mb", 512)),
                    pids_max=int(body.get("pids_max", 64)),
                    proxy_url=body.get("proxy_url") or None,
                )
                record_event("create", body["name"], f"{res['create_ms']}ms")
                self._send_json(200, res)
                return
            if self.path == "/api/boxes/exec":
                cp = core.exec_box(
                    body["name"],
                    ["bash", "-c", body["command"]],
                    workdir=body.get("workdir", "/work"),
                    capture=True,
                )
                record_event("exec", body["name"], f"rc={cp.returncode}")
                self._send_json(200, {"returncode": cp.returncode, "stdout": cp.stdout, "stderr": cp.stderr})
                return
            if self.path == "/api/boxes/snapshot":
                res = core.snapshot_box(body["name"], body["snapshot"])
                record_event("snapshot", body["name"], f"snap={body['snapshot']}")
                self._send_json(200, res)
                return
            if self.path == "/api/boxes/fork":
                res = core.fork_snapshot(body["snapshot"], body["name"])
                record_event("fork", body["name"], f"from={body['snapshot']}")
                self._send_json(200, res)
                return
            if self.path == "/api/boxes/reset":
                ms = core.reset_box(body["name"])
                record_event("reset", body["name"], f"{ms}ms")
                self._send_json(200, {"name": body["name"], "reset_ms": ms})
                return
            if self.path == "/api/boxes/rm":
                core.rm_box(body["name"])
                record_event("destroy", body["name"], "removed")
                self._send_json(200, {"removed": body["name"]})
                return
            self._send_json(404, {"error": "unknown endpoint"})
        except Exception as e:
            self._send_json(500, {"error": str(e)})


class ThreadedTCPServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
    allow_reuse_address = True


def main() -> int:
    parser = argparse.ArgumentParser(prog="aster-box-daemon")
    parser.add_argument("--host", default="0.0.0.0")
    parser.add_argument("--port", type=int, default=18090)
    args = parser.parse_args()
    core.ensure_init()
    with ThreadedTCPServer((args.host, args.port), DaemonHandler) as httpd:
        print(f"[aster-box-daemon] HTTP/MCP/WebUI listening on http://{args.host}:{args.port}", flush=True)
        httpd.serve_forever()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
