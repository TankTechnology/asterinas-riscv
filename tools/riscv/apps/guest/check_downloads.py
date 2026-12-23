#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Exercise download, cancel and retry in a disposable Firefox ESR profile."""

import hashlib
import json
import os
import runpy
import socket
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

SMALL = 65536
LARGE = 8 * 1024 * 1024
PAYLOAD = bytes(range(256)) * (LARGE // 256)
CASES = {
    "small": ("small.bin", SMALL),
    "large": ("large.bin", LARGE),
    "slow": ("retry.bin", LARGE),
    "retry": ("retry.bin", LARGE),
    "burst": ("burst.bin", LARGE),
}


def record(**item):
    print(json.dumps(dict(t=round(time.monotonic(), 3), **item)), flush=True)


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        if self.headers.get("Host") != f"127.0.0.1:{self.server.server_port}":
            return self.send_error(400)
        key = self.path[1:]
        if not key:
            html = "".join(
                f'<a href="/{k}" id="{k}" download>{k}</a><br>' for k in CASES
            ).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/html")
            self.send_header("Content-Length", str(len(html)))
            self.end_headers()
            self.wfile.write(html)
            return
        if key not in CASES:
            return self.send_error(404)
        name, size = CASES[key]
        self.send_response(200)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Disposition", f'attachment; filename="{name}"')
        self.send_header("Content-Length", str(size))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.connection.settimeout(12)
        sent = 0
        try:
            while sent < size and not self.server.stop.is_set():
                end = min(sent + 32768, size)
                # Firefox coalesces progress events. Separate the last byte
                # to check the progress counter as well as the final size.
                if key not in {"slow", "burst"} and end == size:
                    if sent == size - 1:
                        self.server.stop.wait(1.2)
                    else:
                        end -= 1
                data = PAYLOAD[sent:end]
                self.wfile.write(data)
                sent += len(data)
                if key == "slow":
                    self.server.stop.wait(0.35)
        except OSError as exc:
            record(request=key, transfer_error=exc.errno)
        finally:
            info = {"request": key, "sent": sent, "range": self.headers.get("Range")}
            self.server.stats.append(info)
            record(**info)


def wait_for(check, timeout=38):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        result = check()
        if result:
            return result
        time.sleep(0.3)
    raise TimeoutError(check)


def preferences(download, port):
    return {
        "marionette.port": port,
        "browser.download.dir": str(download),
        "browser.download.folderList": 2,
        "browser.download.useDownloadDir": True,
        "browser.download.alwaysOpenPanel": False,
        "browser.download.start_downloads_in_tmp_dir": False,
        "browser.helperApps.neverAsk.saveToDisk": "application/octet-stream",
        "browser.shell.checkDefaultBrowser": False,
        "browser.startup.page": 0,
        "browser.newtabpage.enabled": False,
        "datareporting.policy.dataSubmissionEnabled": False,
        "network.proxy.type": 1,
        "network.proxy.http": "127.0.0.1",
        "network.proxy.http_port": 1,
        "network.proxy.ssl": "127.0.0.1",
        "network.proxy.ssl_port": 1,
        "network.proxy.no_proxies_on": "localhost,127.0.0.1",
        "network.captive-portal-service.enabled": False,
        "network.connectivity-service.enabled": False,
        "network.dns.disablePrefetch": True,
        "network.prefetch-next": False,
    }


def install_observer(browser, base, host):
    # Scope the temporary extension to this instance and the exact fixture URLs.
    import zipfile

    package = base / "observer.xpi"
    manifest = {
        "manifest_version": 2,
        "name": "Megrez download fixture",
        "version": "1.0",
        "permissions": ["downloads"],
        "browser_specific_settings": {
            "gecko": {"id": "meg-download-test@example.invalid"}
        },
        "background": {"scripts": ["background.js"]},
        "content_scripts": [{"matches": ["http://127.0.0.1/*"], "js": ["content.js"]}],
    }
    background = """
    const host=HOST;
    browser.runtime.onMessage.addListener(async (action,sender)=>{
        if (sender.url!==host || !['status','cancel'].includes(action)) return [];
        const rows=await browser.downloads.search({});
        const local=rows.filter(d=>['small','large','slow','retry','burst'].some(k=>d.url===host+k));
        if (action==='cancel') {
            const pending=local.filter(d=>d.url===host+'slow' && d.state==='in_progress');
            if (pending.length!==1) throw new Error('expected a single pending download');
            await browser.downloads.cancel(pending[0].id);
        }
        return local.map(d=>({key:d.url.slice(host.length),id:d.id,state:d.state,
                              error:d.error,received:d.bytesReceived,bytes:d.totalBytes,fileSize:d.fileSize}));
    });
    """
    content = """
    if (location.href===HOST) {
        const root=document.documentElement;
        root.addEventListener('mg-query',async ()=>{
            try {
                const results=await browser.runtime.sendMessage(root.getAttribute('data-action'));
                root.setAttribute('data-result',JSON.stringify(results));
            } catch(e) {root.setAttribute('data-result','false');}
        });
        root.setAttribute('data-observer','ready');
    }
    """
    with zipfile.ZipFile(package, "x") as z:
        z.writestr("manifest.json", json.dumps(manifest))
        z.writestr("background.js", background.replace("HOST", json.dumps(host)))
        z.writestr("content.js", content.replace("HOST", json.dumps(host)))
    browser.command("Addon:Install", {"path": str(package), "temporary": True})
    record(observer="temporary", mode="downloads")


def transfer(browser, service, dest):
    def cmd(n, **kw):
        result = browser.command("WebDriver:" + n, kw)
        return result.get("value", result) if isinstance(result, dict) else result

    def js(script, *params):
        return cmd(
            "ExecuteScript",
            script=script,
            args=list(params),
            newSandbox=True,
            sandbox="default",
            line=1,
            filename="download-check",
        )

    host = f"http://127.0.0.1:{service.server_port}/"
    install_observer(browser, dest.parent, host)
    cmd("Navigate", url=host)
    wait_for(
        lambda: js(
            "return location.href===arguments[0] && document.documentElement.getAttribute('data-observer')==='ready'",
            host,
        )
    )

    def states(action="status"):
        js(
            """const root=document.documentElement;
            root.removeAttribute('data-result');
            root.setAttribute('data-action',arguments[0]);
            root.dispatchEvent(new Event('mg-query'));""",
            action,
        )
        result = json.loads(
            wait_for(
                lambda: js(
                    "return document.documentElement.getAttribute('data-result')"
                ),
                12,
            )
        )
        assert isinstance(result, list)
        return {d["key"]: d for d in result}

    def files():
        return {p.name: p.stat().st_size for p in dest.iterdir() if p.is_file()}

    def start(name):
        assert js("return location.href") == host
        element = cmd("FindElement", using="css selector", value="#" + name)
        cmd("ElementClick", id=next(iter(element.values())))
        record(start=name)

    def normal(key):
        filename, size = CASES[key]
        start(key)
        wait_for(
            lambda: (
                files().get(filename) == size
                and states().get(key, {}).get("state") == "complete"
            ),
            85,
        )
        current = states()[key]
        actual = hashlib.sha256((dest / filename).read_bytes()).hexdigest()
        record(case=key, sha256=actual, browser=current, files=files())
        assert (
            current["fileSize"] == current["bytes"] == size
            and current["state"] == "complete"
            and not current.get("error")
            and actual == hashlib.sha256(PAYLOAD[:size]).hexdigest()
        )
        if key == "burst":
            record(burst_progress_lag=size - current["received"])
        else:
            assert current["received"] == size
        matches = [k for k in service.stats if k["request"] == key]
        assert (
            len(matches) == 1
            and matches[0]["sent"] == size
            and matches[0]["range"] is None
        )
        assert not any(f.endswith(".part") for f in files())
        return current["id"]

    assert not states() and not files()
    try:
        normal("small")
        normal("large")
        start("slow")
        wait_for(
            lambda: (
                any(
                    f.endswith(".part") and 0 < size < LARGE
                    for f, size in files().items()
                )
                and states().get("slow", {}).get("state") == "in_progress"
            )
        )
        record(case="in_progress", states=states(), files=files())
        states("cancel")
        wait_for(lambda: states().get("slow", {}).get("state") == "interrupted")
        wait_for(lambda: any(k["request"] == "slow" for k in service.stats))
        canceled = states()["slow"]
        record(case="cancelled", browser=canceled, files=files())
        assert canceled["error"] == "USER_CANCELED"
        assert all(
            0 < i["sent"] < LARGE for i in service.stats if i["request"] == "slow"
        )
        assert set(files()) == {"small.bin", "large.bin"}
        retry = normal("retry")
        assert retry != canceled["id"]
        assert set(files()) == {"small.bin", "large.bin", "retry.bin"}
        assert sum(row["state"] == "complete" for row in states().values()) == 3
        record(restart="full", successes=3)
        # Also exercise the original unpaced large response. fileSize
        # reports the completed target, bytesReceived is sampled progress.
        normal("burst")
        assert set(files()) == {"small.bin", "large.bin", "retry.bin", "burst.bin"}
        final = states()
        assert final["slow"]["state"] == "interrupted"
        assert final["slow"]["error"] == "USER_CANCELED"
        assert sum(row["state"] == "complete" for row in final.values()) == 4
    finally:
        record(final_states=states(), final_files=files())


def main():
    if os.getuid() != 1000:
        raise SystemExit("requires the desktop user")
    module = runpy.run_path("/run/asterinas-tools/browser_m5_marionette_gate.py")
    with (
        tempfile.TemporaryDirectory(dir="/tmp", prefix="mg-download-") as t,
        ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server,
    ):
        profile = Path(t) / "profile"
        dest = Path(t) / "download"
        for folder in (profile, dest):
            folder.mkdir()
        with socket.socket() as reserved:
            reserved.bind(("127.0.0.1", 0))
            port = reserved.getsockname()[1]
        (profile / "user.js").write_text(
            "".join(
                f"user_pref({json.dumps(k)}, {json.dumps(v)});\n"
                for k, v in preferences(dest, port).items()
            )
        )
        server.stats = []
        server.stop = threading.Event()
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        env = dict(
            os.environ,
            HOME=t,
            MOZ_AVOID_OPENGL_ALTOGETHER="1",
            XDG_CONFIG_HOME=t + "/config",
            XDG_CACHE_HOME=t + "/cache",
            XDG_DATA_HOME=t + "/data",
        )
        process = subprocess.Popen(
            [
                "/usr/bin/firefox-esr",
                "--no-remote",
                "--new-instance",
                "--offline",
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
                    raise RuntimeError("Firefox exited before the probe")
                try:
                    return module["Marionette"]("127.0.0.1", port, 400)
                except ConnectionRefusedError:
                    return None

            browser = wait_for(connect, 165)
            result = browser.command(
                "WebDriver:NewSession", {"pageLoadStrategy": "none"}
            )
            caps = result.get("value", result)["capabilities"]
            assert caps["moz:processID"] == process.pid
            mine = True
            record(pid=process.pid, version=caps["browserVersion"], port=port)
            transfer(browser, server, dest)
        finally:
            server.stop.set()
            server.shutdown()
            thread.join(timeout=3)
            if browser:
                try:
                    if mine:
                        browser.command("Marionette:Quit", {"flags": ["eAttemptQuit"]})
                finally:
                    browser.close()
            elif process.poll() is None:
                process.terminate()
            result = process.wait(45)
            record(exit=result)
            assert result == 0
    print("FIREFOX_DOWNLOAD_PASS", flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("assertions required")
    main()
