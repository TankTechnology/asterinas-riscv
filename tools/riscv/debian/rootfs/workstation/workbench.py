#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0

"""Show and control the Megrez project indexer from a local browser."""

from __future__ import annotations

import collections
import errno
from hmac import compare_digest
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import time


PORT = 18788
ADDRESS = f"127.0.0.1:{PORT}"
URL = f"http://{ADDRESS}"
WORKBENCH_UNIT = "asterinas-workbench.service"
INDEX_UNIT = "asterinas-project-index.service"
SAMPLE_SIZE = 1024
PAGE = Path(__file__).with_name("index.html")


def runtime() -> Path:
    directory = Path(os.environ["XDG_RUNTIME_DIR"]) / "asterinas-workbench"
    directory.mkdir(mode=0o700, exist_ok=True)
    return directory


def command(*arguments: str) -> str:
    result = subprocess.run(arguments, text=True, capture_output=True, timeout=5)
    if result.returncode != 0:
        raise RuntimeError(result.stderr.strip() or f"{arguments[0]} exited {result.returncode}")
    return result.stdout


def store_progress(directory: Path, progress: dict) -> None:
    temporary = directory / "progress.new"
    temporary.write_text(json.dumps(progress), encoding="utf-8")
    temporary.replace(directory / "progress.json")


def report_progress(directory: Path, message: str) -> None:
    print(message, flush=True)
    with (directory / "index.log").open("a", encoding="utf-8") as log:
        print(message, file=log)


def index() -> None:
    directory = runtime()
    source = directory / "sample-project"
    source.mkdir(exist_ok=True)
    progress = {"processed": 0, "total": SAMPLE_SIZE, "terms": 0, "finished": False}
    store_progress(directory, progress)
    report_progress(directory, f"开始索引 {SAMPLE_SIZE} 份样例文件")
    words: collections.Counter[str] = collections.Counter()
    for number in range(SAMPLE_SIZE):
        document = source / f"module-{number:04d}.txt"
        if not document.exists():
            document.write_text(
                f"module-{number} scheduler process terminal service memory desktop Debian Megrez\n" * 32,
                encoding="utf-8",
            )
        words.update(re.findall(r"[A-Za-z]+", document.read_text(encoding="utf-8").lower()))
        if (number + 1) % 32 == 0:
            progress.update(processed=number + 1, terms=sum(words.values()))
            store_progress(directory, progress)
        if (number + 1) % 256 == 0:
            report_progress(directory, f"已处理 {number + 1}/{SAMPLE_SIZE} 份文件")
    # The UI can read the final log as soon as it sees the completion flag.
    report_progress(directory, f"索引完成，共 {progress['terms']} 个词")
    progress["finished"] = True
    store_progress(directory, progress)


class Workbench:
    def __init__(self):
        self.directory = runtime()
        self.token = secrets.token_urlsafe(24)
        self.page = PAGE.read_bytes()
        self.previous_cpu = None

    def status(self) -> dict:
        output = command("systemctl", "--user", "show", INDEX_UNIT,
                         "-p", "ActiveState", "-p", "MainPID", "-p", "Result")
        service = dict(line.split("=", 1) for line in output.splitlines() if "=" in line)
        pid = int(service.get("MainPID", "0"))
        try:
            progress = json.loads((self.directory / "progress.json").read_text(encoding="utf-8"))
        except FileNotFoundError:
            progress = None
        cpu, memory = self.resources(pid)
        return {
            "state": service.get("ActiveState", "inactive"),
            "result": service.get("Result", ""),
            "pid": pid,
            "cpu": cpu,
            "memory": memory,
            "progress": progress,
        }

    def resources(self, pid: int) -> tuple[float | None, int | None]:
        if not pid:
            self.previous_cpu = None
            return None, None
        try:
            fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
            # Linux encodes a process's CPUCLOCK_PROF as (~pid << 3).
            try:
                cpu_time = time.clock_gettime_ns(~pid << 3)
            except OSError as error:
                if error.errno not in (errno.EINVAL, errno.ENOSYS):
                    raise
                # Older kernels expose utime and stime but lack dynamic clocks.
                ticks = int(fields[11]) + int(fields[12])
                cpu_time = ticks * 1_000_000_000 // os.sysconf("SC_CLK_TCK")
        except OSError as error:
            if error.errno not in (errno.ENOENT, errno.ESRCH, errno.EINVAL):
                raise
            self.previous_cpu = None
            return None, None
        memory = int(fields[21]) * os.sysconf("SC_PAGE_SIZE")
        now = time.monotonic_ns()
        before = self.previous_cpu
        self.previous_cpu = pid, now, cpu_time
        cpu = None
        if before and before[0] == pid and now > before[1]:
            cpu = round((cpu_time - before[2]) * 100 / (now - before[1]), 1)
        return cpu, memory

    def control(self, action: str) -> None:
        if action == "stop":
            try:
                command("systemctl", "--user", "stop", INDEX_UNIT)
            except RuntimeError:
                if self.status()["state"] != "inactive":
                    raise
            return
        state = self.status()["state"]
        if state in ("activating", "active", "deactivating"):
            raise RuntimeError("索引任务正在运行或停止")
        (self.directory / "progress.json").unlink(missing_ok=True)
        (self.directory / "index.log").unlink(missing_ok=True)
        command("systemd-run", "--user", "--quiet", "--collect", f"--unit={INDEX_UNIT}",
                "--property=RuntimeMaxSec=45s", "--property=TimeoutStopSec=4s",
                f"--property=PartOf={WORKBENCH_UNIT}",
                sys.executable, str(Path(__file__).resolve()), "index")

    def logs(self) -> str:
        # A volatile system journal may not offer per-user journal files.
        try:
            return (self.directory / "index.log").read_text(encoding="utf-8")
        except FileNotFoundError:
            return ""


def serve() -> None:
    workbench = Workbench()

    class Handler(BaseHTTPRequestHandler):
        timeout = 2

        def reply(self, code: int, body: bytes, content_type: str) -> None:
            self.send_response(code)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.end_headers()
            self.wfile.write(body)

        def data(self, code: int, body: dict) -> None:
            self.reply(code, json.dumps(body, ensure_ascii=False).encode(), "application/json; charset=utf-8")

        def authorized(self) -> bool:
            supplied = self.headers.get("X-Workbench-Token", "").encode()
            return compare_digest(supplied, workbench.token.encode())

        def do_GET(self) -> None:
            if self.headers.get("Host") != ADDRESS:
                self.send_error(400)
                return
            try:
                if self.path == "/":
                    self.reply(200, workbench.page, "text/html; charset=utf-8")
                elif not self.authorized():
                    self.data(403, {"error": "请从桌面重新打开服务工作台"})
                elif self.path == "/status":
                    self.data(200, workbench.status())
                elif self.path == "/logs":
                    self.data(200, {"text": workbench.logs()})
                else:
                    self.send_error(404)
            except (OSError, RuntimeError, subprocess.SubprocessError) as error:
                self.data(503, {"error": str(error)})

        def do_POST(self) -> None:
            if (self.headers.get("Host") != ADDRESS or self.headers.get("Origin") != URL
                    or not self.authorized()):
                self.data(403, {"error": "请从桌面重新打开服务工作台"})
                return
            action = self.path.removeprefix("/")
            if action not in ("start", "stop"):
                self.send_error(404)
                return
            try:
                workbench.control(action)
                self.data(200, {"action": action})
            except (OSError, RuntimeError, subprocess.SubprocessError) as error:
                self.data(503, {"error": str(error)})

        def log_message(self, _format, *_args):
            # The desktop polls state frequently; the worker owns the job log.
            pass

    token_path = workbench.directory / "browser-token"
    with HTTPServer(("127.0.0.1", PORT), Handler) as server:
        token_fd = os.open(token_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
        with os.fdopen(token_fd, "w", encoding="ascii") as token_file:
            token_file.write(workbench.token)
        try:
            server.serve_forever()
        finally:
            token_path.unlink(missing_ok=True)


def launch() -> None:
    browser = shutil.which("firefox-esr") or shutil.which("firefox")
    if browser is None:
        raise RuntimeError("服务工作台需要 Firefox")

    command("systemctl", "--user", "start", WORKBENCH_UNIT)
    directory = runtime()
    token_path = directory / "browser-token"
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", PORT), timeout=0.4):
                token = token_path.read_text(encoding="ascii")
                if token:
                    break
        except OSError:
            time.sleep(0.1)
    else:
        raise RuntimeError("服务工作台未能开始监听")

    home = directory / "firefox"
    profile = home / "profile"
    profile.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.environ.update(
        HOME=str(home),
        XDG_CACHE_HOME=str(home / "cache"),
        MOZ_AVOID_OPENGL_ALTOGETHER="1",
    )
    # Hand the fragment to Firefox through the user's private runtime directory.
    # A URL on the command line is visible to other users via /proc.
    if not re.fullmatch(r"[a-zA-Z0-9_-]{32}", token):
        raise RuntimeError("服务工作台尚未就绪")
    with tempfile.NamedTemporaryFile(dir=directory, mode="w", delete=False) as page:
        page.write('<!doctype html><meta name="referrer" content="no-referrer">'
                   f'<script>location.replace("{URL}/#{token}")</script>')
    start = directory / "start.html"
    Path(page.name).replace(start)
    os.execv(browser, [browser, "--no-remote", "--profile", str(profile), start.as_uri()])


if __name__ == "__main__":
    actions = {"index": index, "serve": serve, "launch": launch}
    if len(sys.argv) != 2 or sys.argv[1] not in actions:
        raise SystemExit(f"usage: {sys.argv[0]} index|serve|launch")
    actions[sys.argv[1]]()
