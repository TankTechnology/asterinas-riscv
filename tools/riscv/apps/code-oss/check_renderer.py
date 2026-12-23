#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Match a disposable Code - OSS window to its renderer without a TCP debugging port."""

import json
import os
import re
import select
import subprocess as sp
import sys
import tempfile
import time
from pathlib import Path


def command(*args):
    return sp.check_output(args, text=True, timeout=8, stderr=sp.DEVNULL).strip()


def wait(check, timeout):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(0.4)
    raise TimeoutError(check)


def security(pid):
    proc = Path("/proc") / str(pid)
    status = (proc / "status").read_text()
    info = dict(
        re.findall(
            r"^(Uid|NoNewPrivs|Seccomp|PPid|Name):\s+(.+)$", status, re.MULTILINE
        )
    )
    info.update({ns: os.readlink(proc / "ns" / ns) for ns in ("user", "pid", "net")})
    info["pid_number"] = pid
    print(json.dumps(info), flush=True)
    return info


class Pipe:
    def __init__(self, args, log):
        child_read, self.writer = os.pipe()
        self.reader, child_write = os.pipe()
        helper = "import os,sys;os.dup2(int(sys.argv[1]),3);os.dup2(int(sys.argv[2]),4);os.execv(sys.argv[3],sys.argv[3:])"
        self.process = sp.Popen(
            [sys.executable, "-IBc", helper, str(child_read), str(child_write), *args],
            pass_fds=(child_read, child_write),
            stdout=log,
            stderr=log,
        )
        os.close(child_read)
        os.close(child_write)
        self.pending = b""
        self.seq = 0

    def receive(self, deadline):
        while b"\0" not in self.pending:
            if not select.select(
                [self.reader], [], [], max(0, deadline - time.monotonic())
            )[0]:
                raise TimeoutError("no browser reply")
            block = os.read(self.reader, 65536)
            if not block:
                raise EOFError("debugging pipe closed")
            self.pending += block
        data, self.pending = self.pending.split(b"\0", 1)
        return json.loads(data)

    def request(self, method):
        self.seq += 1
        call = {"id": self.seq, "method": method}
        data = json.dumps(call).encode() + b"\0"
        assert os.write(self.writer, data) == len(data)
        deadline = time.monotonic() + 45
        while True:
            reply = self.receive(deadline)
            if reply.get("id") == self.seq:
                if "error" in reply:
                    raise RuntimeError(method, reply["error"]["code"])
                return reply["result"]

    def identify(self, title):
        def snapshot():
            targets = self.request("Target.getTargets")["targetInfos"]
            workbenches = [
                t
                for t in targets
                if t["type"] == "page" and "/workbench/workbench.html" in t["url"]
            ]
            assert len(workbenches) == 1
            target = workbenches[0]
            assert title in target["title"]
            rows = self.request("SystemInfo.getProcessInfo")["processInfo"]
            ids = [p["id"] for p in rows if p["type"] == "renderer"]
            print("WORKBENCH", target["targetId"], "RENDERERS", ids, flush=True)
            return target["targetId"], ids

        target, ids = snapshot()
        # A second renderer makes the window-to-process mapping ambiguous.
        if len(ids) != 1 or snapshot() != (target, ids):
            raise RuntimeError("no unique, stable renderer for the test window")
        return ids[0]


def check(exe):
    assert os.getuid() == 1000 and exe.name == "code-oss"
    assert not command("bash", "-c", "pgrep -xu 1000 code-oss || :")
    with tempfile.TemporaryDirectory(prefix="mg-render-") as tmp:
        base = Path(tmp)
        file = base / (base.name + ".txt")
        file.write_text("Megrez renderer check\n")
        profile = base / "user"
        (profile / "User").mkdir(parents=True)
        (profile / "User/settings.json").write_text(
            '{"extensions.autoUpdate":false,"telemetry.telemetryLevel":"off","workbench.startupEditor":"none"}'
        )
        args = [
            exe,
            "--remote-debugging-pipe",
            "--new-window",
            "--user-data-dir",
            profile,
            "--shared-data-dir",
            base / "shared",
            "--extensions-dir",
            base / "extensions",
            file,
        ]
        with (base / "log").open("w") as log:
            client = Pipe(args, log)
            pid = client.process.pid
            print("START", pid, file.name, flush=True)
            last = [0]
            owned = []

            def window():
                if client.process.poll() is not None:
                    raise RuntimeError("editor exited")
                report = time.monotonic() - last[0] > 15
                if report:
                    last[0] = time.monotonic()
                    print(
                        "WAITING",
                        round(last[0], 1),
                        "log",
                        (base / "log").stat().st_size,
                        flush=True,
                    )
                for wid in re.findall(
                    "0x[0-9a-f]+", command("xprop", "-root", "_NET_CLIENT_LIST")
                ):
                    props = command(
                        "xprop", "-id", wid, "_NET_WM_PID", "_NET_WM_NAME", "WM_CLASS"
                    )
                    if re.search(
                        r"_NET_WM_PID\(CARDINAL\) = " + str(pid) + r"\b", props
                    ):
                        if report:
                            print(
                                "APP_WINDOW",
                                wid,
                                "filename",
                                file.name in props,
                                flush=True,
                            )
                        if wid not in owned:
                            owned.append(wid)
                    if file.name in props and re.search(
                        r"_NET_WM_PID\(CARDINAL\) = " + str(pid) + r"\b", props
                    ):
                        assert (Path("/proc") / str(pid) / "exe").resolve() == exe
                        return wid
                return None

            try:
                wid = wait(window, 305)
            except Exception:
                errors = (base / "log").read_text(errors="replace").splitlines()
                for line in errors[-10:]:
                    print("EDITOR_DIAG", line[:130], flush=True)
                raise
            print("VISIBLE", wid, flush=True)
            try:
                assert "IsViewable" in command("xwininfo", "-id", wid)
                time.sleep(3)
                renderer = client.identify(file.name)
                assert window() == wid and renderer != pid
                main = security(pid)
                child = security(renderer)
                assert child["Uid"].split()[:2] == ["1000", "1000"]
                assert child["NoNewPrivs"] == "1" and child["Seccomp"] == "2"
                assert all(main[k] != child[k] for k in ("user", "pid", "net"))
            finally:
                if window() == wid:
                    command("wmctrl", "-ic", wid)
                assert client.process.wait(timeout=50) == 0
                os.close(client.reader)
                os.close(client.writer)
            print("RENDERER_VERIFIED", pid, renderer, flush=True)


if __name__ == "__main__":
    if not __debug__ or len(sys.argv) != 2:
        raise SystemExit("use python3 -I check_renderer.py /path/to/code-oss")
    check(Path(sys.argv[1]).resolve(strict=True))
