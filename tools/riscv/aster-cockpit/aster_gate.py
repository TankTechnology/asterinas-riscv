#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""M1: Aster Gate — Live Hold-and-Resume Irreversibility Gateway + Key-Safe Proxy.

Design philosophy ("Zero-Approval YOLO for reversible local work; surgical human-in-the-loop
ONLY at true irreversibility boundaries"):
  - LLM API calls (`api.deepseek.com` etc.): auto-allowed, real API key injected strictly in
    host RAM (sandbox only ever sees placeholder token).
  - Read-only HTTP (`GET`/`HEAD`/`OPTIONS`) to allowlisted read domains: auto-allowed.
  - Irreversible external actions (`POST`/`PUT`/`PATCH`/`DELETE`, unapproved external domains,
    or `git push` via `/gate/git-push`):
      1. HOLDS the in-flight request open cleanly on a per-request threading.Event.
      2. Publishes a rich Approval Card to the Cockpit UI / CLI inbox (method, target, body/diff).
      3. Resumes immediately on user decision (`approve_once` | `allow_domain` | `deny`) so the
         Agent continues seamlessly without crashing.
  - Records every security/approval/Agent-LSM event to the persistent Security Radar JSONL feed.
"""

from __future__ import annotations

import http.client
import http.server
import json
import os
import socket
import ssl
import threading
import time
import urllib.parse
import uuid
from pathlib import Path
from typing import Any, Callable


class SecurityRadar:
    """Thread-safe persistent Security Radar + SSE broadcast bus."""

    def __init__(self, log_path: Path, on_event: Callable[[dict[str, Any]], None] | None = None) -> None:
        self.log_path = log_path
        self.log_path.parent.mkdir(parents=True, exist_ok=True)
        self._lock = threading.Lock()
        self._events: list[dict[str, Any]] = []
        self._on_event = on_event
        self._load_existing()

    def _load_existing(self) -> None:
        if not self.log_path.exists():
            return
        try:
            lines = self.log_path.read_text(errors="replace").splitlines()[-200:]
            for line in lines:
                line = line.strip()
                if line:
                    self._events.append(json.loads(line))
        except Exception:
            pass

    def emit(
        self,
        category: str,
        severity: str,
        universe: str,
        title: str,
        detail: str,
        extra: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        ev = {
            "id": uuid.uuid4().hex[:10],
            "ts": time.time(),
            "time_str": time.strftime("%H:%M:%S", time.localtime()),
            "category": category,  # lsm_block | key_safe | gate_hold | gate_allow | gate_deny | cgroup | timetravel
            "severity": severity,  # info | warn | blocked | critical
            "universe": universe,
            "title": title,
            "detail": detail,
            **(extra or {}),
        }
        with self._lock:
            self._events.append(ev)
            if len(self._events) > 300:
                self._events = self._events[-300:]
            try:
                with self.log_path.open("a", encoding="utf-8") as f:
                    f.write(json.dumps(ev, ensure_ascii=False) + "\n")
            except OSError:
                pass
        if self._on_event:
            try:
                self._on_event({"type": "radar", "data": ev})
            except Exception:
                pass
        return ev

    def recent(self, limit: int = 80) -> list[dict[str, Any]]:
        with self._lock:
            return list(reversed(self._events[-limit:]))


class ApprovalRequest:
    def __init__(
        self,
        kind: str,
        universe: str,
        method: str,
        target: str,
        summary: str,
        preview: str,
        risk_reason: str,
        domain: str = "",
    ) -> None:
        self.id = uuid.uuid4().hex[:8]
        self.kind = kind  # http_write | http_unknown_domain | git_push
        self.universe = universe
        self.method = method
        self.target = target
        self.domain = domain
        self.summary = summary
        self.preview = preview[:4000]
        self.risk_reason = risk_reason
        self.created_at = time.time()
        self.time_str = time.strftime("%H:%M:%S", time.localtime())
        self.status = "pending"  # pending | approved_once | allowed_domain | denied | timeout
        self.decided_at: float | None = None
        self._event = threading.Event()

    def decide(self, decision: str) -> None:
        self.status = decision
        self.decided_at = time.time()
        self._event.set()

    def wait(self, timeout_s: float = 120.0) -> str:
        if not self._event.wait(timeout=timeout_s):
            self.status = "timeout"
            self.decided_at = time.time()
        return self.status

    def to_dict(self) -> dict[str, Any]:
        return {
            "id": self.id,
            "kind": self.kind,
            "universe": self.universe,
            "method": self.method,
            "target": self.target,
            "domain": self.domain,
            "summary": self.summary,
            "preview": self.preview,
            "risk_reason": self.risk_reason,
            "created_at": self.created_at,
            "time_str": self.time_str,
            "status": self.status,
            "decided_at": self.decided_at,
            "wait_ms": round(((self.decided_at or time.time()) - self.created_at) * 1000, 1),
        }


class ApprovalInbox:
    """Live hold-and-resume approval queue for irreversible Agent actions."""

    def __init__(
        self,
        radar: SecurityRadar,
        on_event: Callable[[dict[str, Any]], None] | None = None,
        hold_timeout_s: float = 120.0,
    ) -> None:
        self.radar = radar
        self._on_event = on_event
        self.hold_timeout_s = hold_timeout_s
        self._lock = threading.Lock()
        self._items: dict[str, ApprovalRequest] = {}
        self._order: list[str] = []
        self.allowed_domains: set[str] = set()

    def submit_and_wait(
        self,
        kind: str,
        universe: str,
        method: str,
        target: str,
        summary: str,
        preview: str,
        risk_reason: str,
        domain: str = "",
    ) -> tuple[str, ApprovalRequest]:
        req = ApprovalRequest(
            kind=kind,
            universe=universe,
            method=method,
            target=target,
            summary=summary,
            preview=preview,
            risk_reason=risk_reason,
            domain=domain,
        )
        with self._lock:
            self._items[req.id] = req
            self._order.append(req.id)
            if len(self._order) > 100:
                old = self._order.pop(0)
                self._items.pop(old, None)

        self.radar.emit(
            category="gate_hold",
            severity="warn",
            universe=universe,
            title=f"Paused irreversible {kind}: {method} {target}",
            detail=risk_reason,
            extra={"approval_id": req.id},
        )
        if self._on_event:
            try:
                self._on_event({"type": "approval_pending", "data": req.to_dict()})
            except Exception:
                pass

        decision = req.wait(timeout_s=self.hold_timeout_s)
        if decision == "allowed_domain" and domain:
            with self._lock:
                self.allowed_domains.add(domain)

        self.radar.emit(
            category="gate_allow" if decision in ("approved_once", "allowed_domain") else "gate_deny",
            severity="info" if decision in ("approved_once", "allowed_domain") else "blocked",
            universe=universe,
            title=f"Gate decision ({decision}): {method} {target}",
            detail=f"Held {req.to_dict()['wait_ms']} ms -> {decision}",
            extra={"approval_id": req.id, "decision": decision},
        )
        if self._on_event:
            try:
                self._on_event({"type": "approval_resolved", "data": req.to_dict()})
            except Exception:
                pass
        return decision, req

    def decide(self, approval_id: str, action: str) -> dict[str, Any] | None:
        mapping = {
            "approve": "approved_once",
            "approve_once": "approved_once",
            "allow_domain": "allowed_domain",
            "deny": "denied",
        }
        status = mapping.get(action)
        if not status:
            raise ValueError(f"Unknown decision: {action}")
        with self._lock:
            req = self._items.get(approval_id)
            if not req or req.status != "pending":
                return req.to_dict() if req else None
        req.decide(status)
        return req.to_dict()

    def list_all(self) -> list[dict[str, Any]]:
        with self._lock:
            return [self._items[i].to_dict() for i in reversed(self._order) if i in self._items]

    def list_pending(self) -> list[dict[str, Any]]:
        return [x for x in self.list_all() if x["status"] == "pending"]


class AsterGateServer:
    """Host-side Key-Safe + Reversibility Hold-and-Resume HTTP Gateway."""

    def __init__(
        self,
        host: str,
        port: int,
        inbox: ApprovalInbox,
        radar: SecurityRadar,
        api_key: str = "",
        llm_upstream: str = "https://api.deepseek.com",
        allow_read_domains: list[str] | None = None,
    ) -> None:
        self.host = host
        self.port = port
        self.inbox = inbox
        self.radar = radar
        self.api_key = api_key
        self.llm_upstream = llm_upstream.rstrip("/")
        self.allow_read_domains: set[str] = set(
            allow_read_domains
            or [
                "api.deepseek.com",
                "github.com",
                "raw.githubusercontent.com",
                "pypi.org",
                "files.pythonhosted.org",
                "registry.npmjs.org",
                "127.0.0.1",
                "localhost",
            ]
        )
        self._httpd: http.server.ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None

    def start(self) -> None:
        gate = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, fmt: str, *args: Any) -> None:
                pass

            def _read_body(self) -> bytes:
                cl = int(self.headers.get("Content-Length", "0") or "0")
                return self.rfile.read(cl) if cl > 0 else b""

            def _send_json(self, code: int, obj: dict[str, Any]) -> None:
                data = json.dumps(obj, ensure_ascii=False).encode("utf-8")
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(data)

            def _handle_all(self) -> None:
                body = self._read_body()
                universe = self.headers.get("X-Aster-Universe", "default")

                # 1. Special internal endpoint: Git Push Irreversibility Gate
                parsed_req_path = urllib.parse.urlparse(self.path).path
                if parsed_req_path == "/gate/git-push" and self.command == "POST":
                    try:
                        info = json.loads(body.decode("utf-8", "replace") or "{}")
                    except json.JSONDecodeError:
                        info = {}
                    remote = str(info.get("remote", "origin"))
                    branch = str(info.get("branch", "HEAD"))
                    commits = str(info.get("commits", ""))
                    diff_stat = str(info.get("diff_stat", ""))
                    preview = f"Remote: {remote} ({branch})\n\nCommits:\n{commits}\n\nDiff stat:\n{diff_stat}".strip()
                    decision, req = gate.inbox.submit_and_wait(
                        kind="git_push",
                        universe=info.get("universe", universe),
                        method="GIT PUSH",
                        target=f"{remote}/{branch}",
                        summary=f"Push local commits to remote {remote} ({branch})",
                        preview=preview,
                        risk_reason="External git push mutates shared remote repository history (irreversible).",
                        domain=remote,
                    )
                    allowed = decision in ("approved_once", "allowed_domain")
                    self._send_json(200 if allowed else 403, {"allowed": allowed, "decision": decision, "id": req.id})
                    return

                # 2. Target resolution: explicit X-Aster-Target / full URL OR default LLM upstream
                explicit_target = self.headers.get("X-Aster-Target", "").strip()
                if explicit_target:
                    target_url = explicit_target
                elif self.path.startswith("http://") or self.path.startswith("https://"):
                    target_url = self.path
                else:
                    target_url = gate.llm_upstream + self.path

                parsed = urllib.parse.urlparse(target_url)
                hostname = parsed.hostname or ""
                netloc = parsed.netloc or hostname
                is_llm = hostname in ("api.deepseek.com", "api.anthropic.com", "api.openai.com")
                is_read_method = self.command in ("GET", "HEAD", "OPTIONS")
                domain_read_ok = (hostname in gate.allow_read_domains) or (netloc in gate.allow_read_domains)
                domain_write_ok = (hostname in gate.inbox.allowed_domains) or (netloc in gate.inbox.allowed_domains)

                # 3. Reversibility decision
                if is_llm:
                    # Auto-allowed LLM call with host-RAM API key injection
                    pass
                elif is_read_method and (domain_read_ok or domain_write_ok):
                    # Safe reversible read-only request -> zero-approval YOLO!
                    pass
                elif not is_read_method and domain_write_ok:
                    # User explicitly allowed this domain for writes during session
                    pass
                else:
                    kind = "http_write" if not is_read_method else "http_unknown_domain"
                    reason = (
                        f"Irreversible HTTP {self.command} to external endpoint `{netloc}{parsed.path}`."
                        if not is_read_method
                        else f"Outbound request to non-allowlisted domain `{hostname}`."
                    )
                    body_preview = body.decode("utf-8", "replace")[:1500]
                    decision, req = gate.inbox.submit_and_wait(
                        kind=kind,
                        universe=universe,
                        method=self.command,
                        target=target_url,
                        summary=f"{self.command} {netloc}{parsed.path}",
                        preview=body_preview or "(empty body)",
                        risk_reason=reason,
                        domain=netloc or hostname,
                    )
                    if decision not in ("approved_once", "allowed_domain"):
                        self._send_json(
                            403,
                            {
                                "error": "Denied at Asterinas Irreversibility Gate",
                                "decision": decision,
                                "approval_id": req.id,
                            },
                        )
                        return

                # 4. Forward upstream cleanly (injecting real API key ONLY for LLM hosts!)
                fwd_headers: dict[str, str] = {}
                for k, v in self.headers.items():
                    kl = k.lower()
                    if kl in ("host", "connection", "proxy-connection", "transfer-encoding", "x-aster-target", "x-aster-universe"):
                        continue
                    if is_llm and kl in ("authorization", "x-api-key"):
                        continue
                    fwd_headers[k] = v
                fwd_headers["Host"] = netloc
                if is_llm and gate.api_key:
                    fwd_headers["Authorization"] = f"Bearer {gate.api_key}"
                    fwd_headers["x-api-key"] = gate.api_key

                path_q = parsed.path or "/"
                if parsed.query:
                    path_q += "?" + parsed.query
                try:
                    if parsed.scheme == "https":
                        ctx = ssl.create_default_context()
                        conn: http.client.HTTPConnection = http.client.HTTPSConnection(
                            hostname, parsed.port or 443, timeout=45, context=ctx
                        )
                    else:
                        conn = http.client.HTTPConnection(hostname, parsed.port or 80, timeout=30)
                    conn.request(self.command, path_q, body=body if body else None, headers=fwd_headers)
                    resp = conn.getresponse()
                    resp_body = resp.read()
                    self.send_response(resp.status, resp.reason)
                    for hk, hv in resp.getheaders():
                        if hk.lower() in ("transfer-encoding", "connection", "content-length"):
                            continue
                        self.send_header(hk, hv)
                    self.send_header("Content-Length", str(len(resp_body)))
                    self.send_header("Connection", "close")
                    self.end_headers()
                    self.wfile.write(resp_body)
                    conn.close()
                except Exception as exc:
                    self._send_json(502, {"error": f"Upstream forward failed: {exc}"})

            do_GET = _handle_all
            do_POST = _handle_all
            do_PUT = _handle_all
            do_PATCH = _handle_all
            do_DELETE = _handle_all
            do_HEAD = _handle_all
            do_OPTIONS = _handle_all

        class ReusableServer(http.server.ThreadingHTTPServer):
            allow_reuse_address = True
            daemon_threads = True

        self._httpd = ReusableServer((self.host, self.port), Handler)
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)
        self._thread.start()

    def stop(self) -> None:
        if self._httpd:
            self._httpd.shutdown()
            self._httpd.server_close()


GIT_PUSH_WRAPPER_TEMPLATE = r"""#!/usr/bin/env python3
import json, os, subprocess, sys, urllib.error, urllib.request

REAL_GIT = "/usr/bin/git"
args = sys.argv[1:]
if not args or args[0] != "push":
    os.execv(REAL_GIT, [REAL_GIT, *args])

# Gather commit & diff context for the Irreversibility Gate approval card
remote = args[1] if len(args) > 1 and not args[1].startswith("-") else "origin"
branch = args[2] if len(args) > 2 and not args[2].startswith("-") else "HEAD"
commits = subprocess.run([REAL_GIT, "log", "-n", "5", "--oneline"], text=True, capture_output=True).stdout.strip()
diff_stat = subprocess.run([REAL_GIT, "diff", "--stat", "HEAD~1..HEAD"], text=True, capture_output=True).stdout.strip()
gate_url = os.environ.get("ASTER_GATE_URL", "http://127.0.0.1:18388")
universe = os.environ.get("ASTER_UNIVERSE", "unknown")

payload = json.dumps({
    "universe": universe,
    "remote": remote,
    "branch": branch,
    "commits": commits,
    "diff_stat": diff_stat,
}).encode("utf-8")

req = urllib.request.Request(
    f"{gate_url}/gate/git-push",
    data=payload,
    headers={"Content-Type": "application/json", "X-Aster-Universe": universe},
    method="POST",
)
sys.stderr.write(f"[aster-gate] Holding irreversible `git push {remote} {branch}` awaiting user approval...\n")
sys.stderr.flush()
try:
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(req, timeout=130) as resp:
        res = json.loads(resp.read().decode("utf-8"))
except urllib.error.HTTPError as e:
    sys.stderr.write(f"[aster-gate] git push DENIED ({e.code}): {e.read().decode('utf-8', 'replace')}\n")
    sys.exit(1)
except Exception as e:
    sys.stderr.write(f"[aster-gate] git push gate error: {e}\n")
    sys.exit(1)

if not res.get("allowed"):
    sys.stderr.write(f"[aster-gate] git push DENIED by user ({res.get('decision')})\n")
    sys.exit(1)

sys.stderr.write("[aster-gate] git push APPROVED by user — executing push.\n")
sys.stderr.flush()
os.execv(REAL_GIT, [REAL_GIT, *args])
"""
