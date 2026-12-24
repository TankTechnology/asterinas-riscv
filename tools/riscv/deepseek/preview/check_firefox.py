# SPDX-License-Identifier: MPL-2.0
"""Exercise the real publisher and an offline Firefox with an isolated profile."""

import base64
import io
import json
import os
import runpy
import shutil
import socket
import subprocess
import tempfile
import threading
import time
from pathlib import Path
from urllib.parse import quote

from PIL import Image
from preview import Preview


def wait_for(probe, limit=65):
    deadline = time.monotonic() + limit
    while time.monotonic() < deadline:
        value = probe()
        if value:
            return value
        time.sleep(0.3)
    raise TimeoutError("no browser response")


def check(browser, server, base, script):
    def command(name, **kwargs):
        result = browser.command("WebDriver:" + name, kwargs)
        return result.get("value", result) if isinstance(result, dict) else result

    original = command("GetWindowHandle")
    command("Navigate", url="data:text/html," + quote("<title>Keep this tab</title>"))
    wait_for(lambda: command("GetTitle") == "Keep this tab")
    handles = set(command("GetWindowHandles"))
    preview = command("NewWindow", type="tab")["handle"]
    command("SwitchToWindow", handle=preview)
    command("Navigate", url="http://" + server.host + server.viewer)
    ticket = base / "ticket"
    ticket.write_text(json.dumps({"port": server.server_port, "key": server.key}))
    page = base / "架构 图.html"
    page.write_text(
        '<!doctype html><meta charset="utf-8"><link rel="stylesheet" href="theme.css">'
        '<h1>星绽 · 文件预览</h1><img src="图片.png">'
    )
    Image.new("RGB", (80, 60), (253, 167, 29)).save(base / "图片.png")
    css = base / "theme.css"
    css.write_text("body{margin:20px}")
    (base / "alias.css").symlink_to(css.name)

    def publish(*files):
        return subprocess.run(
            ["node", str(script), *files],
            cwd=base,
            timeout=30,
            capture_output=True,
            check=False,
            text=True,
            env=dict(os.environ, DSH_PREVIEW_TICKET=str(ticket)),
        )

    for files in (("../outside.html",), (page.name, "alias.css")):
        rejected = publish(*files)
        assert rejected.returncode and "unique relative" in rejected.stderr
        assert server.version == 0

    for revision in range(1, 6):
        color = (21 + revision, 100, 162)
        css.write_text(f"body{{background:rgb{color};color:white;margin:20px}}")
        result = publish(page.name, css.name, "图片.png")
        assert result.returncode == 0, result.stderr
        assert result.stdout.startswith(f"PUBLISHED {revision} ")
        wait_for(lambda n=revision: command("GetTitle") == f"Asterinas Preview {n}")
        assert command("GetWindowHandle") == preview
        assert set(command("GetWindowHandles")) == handles | {preview}
        png = base64.b64decode(command("TakeScreenshot", full=False))
        image = Image.open(io.BytesIO(png)).convert("RGB")
        counts = {c: n for n, c in image.getcolors(image.width * image.height)}
        assert counts.get(color, 0) > 32000, color
        assert counts.get((253, 167, 29), 0) > 2200
        print("RENDERED", revision, counts[color], counts[(253, 167, 29)])
    command("CloseWindow")
    command("SwitchToWindow", handle=original)
    assert command("GetTitle") == "Keep this tab"
    assert set(command("GetWindowHandles")) == handles
    print("SINGLE_TAB_PREVIEW_OK")


def main():
    if not __debug__ or os.geteuid() == 0:
        raise SystemExit("Run as a regular user with assertions enabled")
    folder = Path(__file__).resolve().parent
    guest = folder.parents[1] / "apps/guest/check_downloads.py"
    gate = folder.parents[1] / "debian/rootfs/browser_m5_marionette_gate.py"
    marionette = runpy.run_path(str(gate))["Marionette"]
    preferences = runpy.run_path(str(guest))["preferences"]
    firefox = shutil.which("firefox-esr") or shutil.which("firefox")
    with tempfile.TemporaryDirectory() as tmp, Preview() as server:
        base = Path(tmp)
        profile = base / "profile"
        profile.mkdir(mode=0o700)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            prefs = preferences(base, sock.getsockname()[1])
        (profile / "user.js").write_text(
            "".join(
                f"user_pref({json.dumps(k)}, {json.dumps(v)});\n"
                for k, v in prefs.items()
            )
        )
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        env = dict(
            os.environ,
            HOME=tmp,
            XDG_CONFIG_HOME=tmp + "/config",
            XDG_CACHE_HOME=tmp + "/cache",
            XDG_DATA_HOME=tmp + "/data",
        )
        process = subprocess.Popen(
            [
                firefox,
                "--no-remote",
                "--new-instance",
                "--offline",
                "--headless",
                "--marionette",
                "--profile",
                profile,
                "about:blank",
            ],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        browser = None
        mine = False
        try:

            def connect():
                if process.poll() is not None:
                    raise RuntimeError("test browser exited")
                try:
                    return marionette("127.0.0.1", prefs["marionette.port"], 60)
                except ConnectionRefusedError:
                    return None

            browser = wait_for(connect, 150)
            result = browser.command(
                "WebDriver:NewSession", {"pageLoadStrategy": "none"}
            )
            caps = result.get("value", result)["capabilities"]
            assert caps["moz:processID"] == process.pid
            mine = True
            check(browser, server, base, folder / "publish.cjs")
        finally:
            server.shutdown()
            thread.join(timeout=3)
            if browser:
                try:
                    if mine:
                        browser.command("Marionette:Quit", {"flags": ["eAttemptQuit"]})
                finally:
                    browser.close()
            try:
                process.wait(timeout=12)
            except subprocess.TimeoutExpired:
                process.terminate()
                process.wait(timeout=10)


if __name__ == "__main__":
    main()
