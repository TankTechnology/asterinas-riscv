#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""aster-box-daemon: Unified HTTP API, MCP (JSON-RPC 2.0) Server, and Live Agent Task Console.

Phase C2 Console capabilities:
  - Launch autonomous coding agent tasks (`dsh`, `pi`, or custom command) inside isolated
    `aster-box` COW sandboxes against any host Git repository.
  - Capture a pre-task OverlayFS COW snapshot for instant (~15 ms) rollback.
  - Stream live agent stdout/stderr via SSE (`/api/tasks/<id>/stream`) or JSON polling.
  - Inspect live `git diff` generated inside the sandbox (`/api/tasks/<id>/diff`).
  - One-click **Apply Patch** to host repository or **15 ms COW Rollback** (`/apply`, `/rollback`).
"""

from __future__ import annotations

import argparse
import collections
import http.server
import importlib.machinery
import importlib.util
import json
import os
import shutil
import socketserver
import subprocess
import sys
import threading
import time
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

EVENT_LOG: collections.deque[dict] = collections.deque(maxlen=200)
LOG_LOCK = threading.Lock()
TASKS: dict[str, dict] = {}
TASKS_LOCK = threading.Lock()


def record_event(action: str, name: str, detail: str = "") -> None:
    with LOG_LOCK:
        EVENT_LOG.appendleft({
            "ts": time.strftime("%H:%M:%S"),
            "action": action,
            "name": name,
            "detail": detail[:240],
        })


def _compute_sandbox_diff(box_name: str) -> str:
    merged_repo = core.box_dir(box_name) / "merged" / "work" / "repo"
    if not (merged_repo / ".git").exists():
        return ""
    cp = subprocess.run(
        ["git", "-C", str(merged_repo), "diff"],
        text=True, capture_output=True, check=False,
    )
    return cp.stdout


def start_agent_task(
    repo_path: str,
    prompt: str,
    agent: str = "dsh",
    proxy_url: str = "http://127.0.0.1:18080",
    shell_cmd: str = "",
) -> dict:
    task_id = uuid.uuid4().hex[:8]
    box_name = f"task-{task_id}"
    snap_name = f"pre-{task_id}"
    src_repo = Path(repo_path).resolve()
    if not src_repo.is_dir():
        raise ValueError(f"Repository path not found: {src_repo}")

    meta = core.create_box(
        box_name,
        mem_mb=1024,
        pids_max=128,
        cpu_pct=0,
        seccomp=True,
        proxy_url=proxy_url or None,
    )
    dst_repo = core.box_dir(box_name) / "merged" / "work" / "repo"
    shutil.copytree(src_repo, dst_repo, symlinks=True)
    snap_res = core.snapshot_box(box_name, snap_name)

    task = {
        "id": task_id,
        "box_name": box_name,
        "snap_name": snap_name,
        "repo_path": str(src_repo),
        "agent": agent,
        "prompt": prompt,
        "status": "running",
        "create_ms": meta["create_ms"],
        "snapshot_ms": snap_res["elapsed_ms"],
        "started_at": time.time(),
        "finished_at": None,
        "returncode": None,
        "output": [],
        "diff": "",
        "applied": False,
        "rolled_back": False,
        "rollback_ms": None,
    }
    with TASKS_LOCK:
        TASKS[task_id] = task
    record_event("task_start", box_name, f"agent={agent} repo={src_repo.name}")

    def worker():
        try:
            if agent == "shell" or shell_cmd:
                cmd = ["bash", "-lc", shell_cmd or prompt]
                bind_dsh = False
            elif agent == "dsh":
                cmd = [
                    "/app/bin/node", "--expose-internals",
                    "/app/node_modules/.bin/dsh", "headless",
                    "--permission-mode", "danger-full-access",
                    "-p", prompt,
                ]
                bind_dsh = True
            else:
                cmd = ["bash", "-lc", prompt]
                bind_dsh = False

            exec_cmd = [
                str(core.EXEC_BIN),
                "--rootfs", str(core.box_dir(box_name) / "merged"),
                "--cgroup", str(core.cg_dir(box_name)),
                "--hostname", box_name,
                "--workdir", "/work/repo",
                "--seccomp",
            ]
            if bind_dsh:
                exec_cmd.append("--bind-dsh")
            exec_cmd.append("--")
            exec_cmd.extend(cmd)

            clean_env = {
                "PATH": "/app/bin:/usr/local/bin:/usr/bin:/bin",
                "HOME": "/root",
                "TERM": "xterm-256color",
                "LANG": "C.UTF-8",
                "ASTER_BOX_NAME": box_name,
            }
            if proxy_url:
                clean_env["ANTHROPIC_BASE_URL"] = proxy_url
                clean_env["ANTHROPIC_API_KEY"] = core.PLACEHOLDER_KEY
                clean_env["OPENAI_BASE_URL"] = proxy_url
                clean_env["OPENAI_API_KEY"] = core.PLACEHOLDER_KEY
                clean_env["DEEPSEEK_BASE_URL"] = proxy_url
                clean_env["DEEPSEEK_API_KEY"] = core.PLACEHOLDER_KEY

            proc = subprocess.Popen(
                exec_cmd,
                env=clean_env,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                bufsize=1,
            )
            assert proc.stdout is not None
            for line in proc.stdout:
                with TASKS_LOCK:
                    task["output"].append(line)
                    if len(task["output"]) > 2000:
                        task["output"] = task["output"][-2000:]
            rc = proc.wait()
            diff_txt = _compute_sandbox_diff(box_name)
            with TASKS_LOCK:
                task["returncode"] = rc
                task["status"] = "completed" if rc == 0 else "failed"
                task["finished_at"] = time.time()
                task["diff"] = diff_txt
            record_event("task_done", box_name, f"rc={rc} diff_bytes={len(diff_txt)}")
        except Exception as exc:
            with TASKS_LOCK:
                task["output"].append(f"[daemon error] {exc}\n")
                task["status"] = "failed"
                task["finished_at"] = time.time()

    threading.Thread(target=worker, daemon=True).start()
    return task


def apply_task_patch(task_id: str) -> dict:
    with TASKS_LOCK:
        task = TASKS.get(task_id)
        if not task:
            raise KeyError("task not found")
        box_name = task["box_name"]
        repo_path = Path(task["repo_path"])
    diff_txt = _compute_sandbox_diff(box_name)
    if not diff_txt.strip():
        return {"applied": False, "reason": "empty diff"}
    cp = subprocess.run(
        ["git", "-C", str(repo_path), "apply", "--whitespace=nowarn", "-"],
        input=diff_txt, text=True, capture_output=True, check=False,
    )
    if cp.returncode != 0:
        raise RuntimeError(f"git apply failed: {cp.stderr}")
    with TASKS_LOCK:
        task["applied"] = True
        task["diff"] = diff_txt
    record_event("task_apply", box_name, f"applied {len(diff_txt)}B to {repo_path.name}")
    return {"applied": True, "bytes": len(diff_txt), "repo": str(repo_path)}


def rollback_task(task_id: str) -> dict:
    with TASKS_LOCK:
        task = TASKS.get(task_id)
        if not task:
            raise KeyError("task not found")
        box_name = task["box_name"]
    ms = core.reset_box(box_name)
    diff_after = _compute_sandbox_diff(box_name)
    with TASKS_LOCK:
        task["rolled_back"] = True
        task["rollback_ms"] = ms
        task["diff"] = diff_after
    record_event("task_rollback", box_name, f"{ms}ms")
    return {"rolled_back": True, "rollback_ms": ms, "diff_bytes_after": len(diff_after)}


MCP_TOOLS = [
    {
        "name": "sandbox_create",
        "description": "Create an isolated Safe-Rust Asterinas COW sandbox (< 15 ms).",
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
                "serverInfo": {"name": "aster-box-mcp", "version": "0.2.0"},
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
<title>Asterinas Agentic OS — Live Agent Console</title>
<style>
:root{--bg:#0b1120;--card:#151f32;--border:#26344d;--accent:#38bdf8;--ok:#10b981;--warn:#f59e0b;--danger:#ef4444;--txt:#e2e8f0;--muted:#94a3b8}
body{font-family:system-ui,-apple-system,sans-serif;background:var(--bg);color:var(--txt);margin:0;padding:20px}
.wrap{max-width:1120px;margin:0 auto}
h1{font-size:22px;margin:0 0 4px;color:var(--accent)}
.sub{color:var(--muted);font-size:13px;margin-bottom:18px}
.grid{display:grid;grid-template-columns:1fr 1fr;gap:16px}
@media(max-width:860px){.grid{grid-template-columns:1fr}}
.card{background:var(--card);border:1px solid var(--border);border-radius:10px;padding:16px;margin-bottom:16px}
.row{display:flex;gap:8px;flex-wrap:wrap;align-items:center;margin-bottom:8px}
input,select,textarea,button{padding:8px 10px;border-radius:6px;border:1px solid #3b4f70;background:#090f1d;color:#f8fafc;font-size:13px}
textarea{width:100%;box-sizing:border-box;font-family:ui-monospace,monospace;min-height:60px}
button{cursor:pointer;background:#0284c7;border-color:#0284c7;font-weight:600}
button.ok{background:var(--ok);border-color:var(--ok);color:#042f2e}
button.warn{background:var(--warn);border-color:var(--warn);color:#1c1917}
button.danger{background:var(--danger);border-color:var(--danger)}
table{width:100%;border-collapse:collapse;font-size:13px}
th,td{text-align:left;padding:7px;border-bottom:1px solid var(--border)}
pre{background:#020617;padding:10px;border-radius:6px;overflow:auto;max-height:260px;font-size:12px;line-height:1.45;margin:6px 0 0}
.badge{display:inline-block;padding:2px 8px;border-radius:99px;background:#065f46;color:#a7f3d0;font-size:11px;font-weight:600}
.badge.run{background:#1d4ed8;color:#dbeafe}
.badge.fail{background:#7f1d1d;color:#fecaca}
</style>
</head>
<body>
<div class="wrap">
  <h1>Asterinas Agentic OS — Live Agent Console</h1>
  <div class="sub">Safe-Rust Kernel Isolation &bull; Landlock ABI v4 + Agent-LSM &bull; Hardware COW Time-Machine &bull; Key-Safe Proxy &bull; MCP v0.2</div>

  <div class="card">
    <h3 style="margin-top:0">Launch Autonomous Agent Task</h3>
    <div class="row">
      <input id="trepo" placeholder="/path/to/git/repo" value="/tmp/demo-repo" style="flex:2">
      <select id="tagent">
        <option value="dsh">DeepSeek Harness (dsh)</option>
        <option value="shell">Sandbox Shell Task</option>
      </select>
      <input id="tproxy" placeholder="Host Proxy URL" value="http://127.0.0.1:18080" style="flex:1">
      <button onclick="launchTask()">Run in Isolated Sandbox</button>
    </div>
    <textarea id="tprompt" placeholder="Prompt or command (e.g., Fix failing tests and verify with make test)"></textarea>
  </div>

  <div class="grid">
    <div class="card">
      <h3 style="margin-top:0">Live Agent Output <span id="tstatus" class="badge">idle</span></h3>
      <div class="row">
        <select id="tselect" onchange="selectTask()" style="flex:1"></select>
        <button class="ok" onclick="applyTask()">Apply Patch to Host</button>
        <button class="warn" onclick="rollbackTask()">15ms COW Rollback</button>
      </div>
      <pre id="tout">Launch a task above to stream live stdout/stderr...</pre>
    </div>
    <div class="card">
      <h3 style="margin-top:0">Sandbox Git Diff (Uncommitted to Host)</h3>
      <pre id="tdiff">Diff will appear when the agent modifies files inside the COW sandbox...</pre>
    </div>
  </div>

  <div class="card">
    <div class="row" style="justify-content:space-between">
      <h3 style="margin:0">Active Sandboxes</h3>
      <div class="row" style="margin:0">
        <input id="bname" value="agent-1" style="width:120px">
        <input id="bmem" type="number" value="512" style="width:70px"> MB
        <button onclick="createBox()">+ Sandbox</button>
        <button onclick="refresh()" style="background:#334155;border-color:#475569">Refresh</button>
      </div>
    </div>
    <table><thead><tr><th>Name</th><th>PIDs</th><th>Mem (MB)</th><th>Create</th><th>Status</th><th>Actions</th></tr></thead>
    <tbody id="boxes"></tbody></table>
  </div>

  <div class="card">
    <h3 style="margin-top:0">Kernel &amp; Sandbox Audit Events</h3>
    <pre id="events">Loading...</pre>
  </div>
</div>
<script>
let activeTaskId = null;
async function api(p, body){
  const r = await fetch(p, body ? {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(body)} : {});
  return r.json();
}
async function launchTask(){
  const r = await api('/api/tasks', {repo_path:trepo.value, agent:tagent.value, proxy_url:tproxy.value, prompt:tprompt.value});
  if(r.id){ activeTaskId = r.id; pollTask(); refresh(); } else { alert(r.error||'failed'); }
}
async function pollTask(){
  if(!activeTaskId) return;
  const t = await api('/api/tasks/' + activeTaskId);
  tstatus.textContent = t.status + (t.rolled_back ? ' (rolled back ' + t.rollback_ms + 'ms)' : t.applied ? ' (applied)' : '');
  tstatus.className = 'badge ' + (t.status==='running'?'run':t.status==='failed'?'fail':'');
  tout.textContent = (t.output||[]).join('') || '(waiting for output...)';
  tout.scrollTop = tout.scrollHeight;
  tdiff.textContent = t.diff || '(no changes yet)';
}
async function selectTask(){ activeTaskId = tselect.value; pollTask(); }
async function applyTask(){
  if(!activeTaskId) return;
  const r = await api('/api/tasks/' + activeTaskId + '/apply', {});
  alert(r.applied ? 'Patch applied (' + r.bytes + ' bytes) to ' + r.repo : (r.error || r.reason));
  pollTask(); refresh();
}
async function rollbackTask(){
  if(!activeTaskId) return;
  const r = await api('/api/tasks/' + activeTaskId + '/rollback', {});
  alert('COW rollback completed in ' + r.rollback_ms + ' ms!');
  pollTask(); refresh();
}
async function refresh(){
  const [d, tl] = await Promise.all([api('/api/boxes'), api('/api/tasks')]);
  boxes.innerHTML = d.boxes.map(b => `<tr>
    <td><b>${b.name}</b></td><td>${b.pids_current}/${b.pids_max}</td><td>${b.mem_current_mb}/${b.mem_mb}</td>
    <td>${b.create_ms} ms</td><td><span class="badge">${b.mounted?'mounted':'idle'}</span></td>
    <td>
      <button class="warn" onclick="act('/api/boxes/reset','${b.name}')">Reset</button>
      <button class="danger" onclick="act('/api/boxes/rm','${b.name}')">Destroy</button>
    </td></tr>`).join('') || '<tr><td colspan="6" style="color:#64748b">No active sandboxes</td></tr>';
  events.textContent = d.events.map(e => `[${e.ts}] ${e.action.toUpperCase()} ${e.name}: ${e.detail}`).join('\\n');
  tselect.innerHTML = (tl.tasks||[]).map(t => `<option value="${t.id}" ${t.id===activeTaskId?'selected':''}>${t.id} (${t.agent} · ${t.status})</option>`).join('') || '<option value="">No tasks yet</option>';
  if(!activeTaskId && tl.tasks && tl.tasks.length) { activeTaskId = tl.tasks[0].id; }
  if(activeTaskId) pollTask();
}
async function createBox(){ await api('/api/boxes/create',{name:bname.value,mem_mb:+bmem.value,pids_max:64}); refresh(); }
async function act(p, name){ await api(p,{name}); refresh(); }
refresh(); setInterval(refresh, 2000);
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
        if self.path == "/api/tasks":
            with TASKS_LOCK:
                summary = [
                    {k: v for k, v in t.items() if k not in ("output", "diff")}
                    for t in sorted(TASKS.values(), key=lambda x: x["started_at"], reverse=True)
                ]
            self._send_json(200, {"tasks": summary})
            return
        if self.path.startswith("/api/tasks/"):
            parts = self.path.strip("/").split("/")
            tid = parts[2]
            with TASKS_LOCK:
                t = TASKS.get(tid)
                snap = dict(t) if t else None
            if not snap:
                self._send_json(404, {"error": "task not found"})
                return
            if len(parts) == 4 and parts[3] == "diff":
                snap["diff"] = _compute_sandbox_diff(snap["box_name"])
                self._send_json(200, {"id": tid, "diff": snap["diff"]})
                return
            if len(parts) == 4 and parts[3] == "stream":
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-cache")
                self.end_headers()
                idx = 0
                while True:
                    with TASKS_LOCK:
                        cur = TASKS.get(tid)
                        if not cur:
                            break
                        lines = cur["output"][idx:]
                        idx += len(lines)
                        done = cur["status"] != "running"
                    for ln in lines:
                        self.wfile.write(f"data: {json.dumps({'line': ln})}\n\n".encode())
                    self.wfile.flush()
                    if done:
                        self.wfile.write(f"event: done\ndata: {json.dumps({'status': cur['status']})}\n\n".encode())
                        self.wfile.flush()
                        break
                    time.sleep(0.15)
                return
            self._send_json(200, snap)
            return
        if self.path == "/health":
            self._send_json(200, {"status": "ok", "kernel": os.uname().release, "version": "0.2.0"})
            return
        self._send_json(404, {"error": "not found"})

    def do_POST(self):
        try:
            body = self._read_json()
            if self.path == "/mcp":
                self._send_json(200, handle_mcp_request(body))
                return
            if self.path == "/api/tasks":
                t = start_agent_task(
                    repo_path=body["repo_path"],
                    prompt=body.get("prompt", ""),
                    agent=body.get("agent", "dsh"),
                    proxy_url=body.get("proxy_url", "http://127.0.0.1:18080"),
                    shell_cmd=body.get("shell_cmd", ""),
                )
                self._send_json(200, {k: v for k, v in t.items() if k != "output"})
                return
            if self.path.startswith("/api/tasks/") and self.path.endswith("/apply"):
                tid = self.path.strip("/").split("/")[2]
                self._send_json(200, apply_task_patch(tid))
                return
            if self.path.startswith("/api/tasks/") and self.path.endswith("/rollback"):
                tid = self.path.strip("/").split("/")[2]
                self._send_json(200, rollback_task(tid))
                return
            if self.path == "/api/boxes/create":
                res = core.create_box(
                    body["name"],
                    mem_mb=int(body.get("mem_mb", 512)),
                    pids_max=int(body.get("pids_max", 64)),
                    proxy_url=body.get("proxy_url") or None,
                    toml_path=body.get("toml_path") or None,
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
        print(f"[aster-box-daemon] HTTP/MCP/WebUI v0.2 listening on http://{args.host}:{args.port}", flush=True)
        httpd.serve_forever()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
