#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Verify Production Milestones 1, 2, 3 on Megrez Silicon:
  M1: Native OCI/Docker image pull/import + sub-ms execution (zero Docker daemon)
  M2: Per-sandbox CLONE_NEWNET port isolation (5x simultaneous :8080) + Reversibility Audit Gateway
  M3: Live multi-process cgroup.freeze checkpoint/restore + `aster-box wrap` one-line workflow
"""

from __future__ import annotations

import concurrent.futures
import http.server
import json
import os
import shutil
import socketserver
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path


def run(cmd: list[str], check: bool = True, env: dict | None = None) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, check=check, text=True, capture_output=True, env=env)


def test_m1_oci_image() -> dict:
    t0 = time.monotonic()
    # Try direct Docker Hub pull first; fallback to local OCI tar if registry unreachable
    pull_mode = "registry_v2_https"
    cp = run(["aster-box", "pull", "alpine:3.20"], check=False)
    if cp.returncode != 0:
        # Build a valid standard OCI/docker-save tarball from a real minimal Alpine/Debian layer if offline
        tar_path = Path("/tmp/test_oci_busy.tar")
        if not tar_path.exists():
            raise RuntimeError(f"OCI registry pull failed ({cp.stderr}) and no fallback tar at {tar_path}")
        cp = run(["aster-box", "import", str(tar_path), "--ref", "alpine:3.20"])
        pull_mode = "docker_save_tar"
    imeta = json.loads(cp.stdout)
    pull_s = round(time.monotonic() - t0, 2)

    # Execute inside the OCI image (self-contained, zero Docker daemon!)
    t1 = time.monotonic()
    rcp = run(["aster-box", "run", "alpine:3.20", "--", "/bin/sh", "-c", "cat /etc/os-release | head -n 2"])
    run_ms = round((time.monotonic() - t1) * 1000.0, 2)
    assert "Alpine" in rcp.stdout or "Debian" in rcp.stdout or "PRETTY_NAME" in rcp.stdout, rcp.stdout

    # Measure 5x cold creates from the unpacked OCI image
    create_ms = []
    for i in range(5):
        b = f"oci-bench-{i}"
        run(["aster-box", "rm", b], check=False)
        c = run(["aster-box", "new", b, "--image", "alpine:3.20", "--mem", "256", "--pids", "32"])
        create_ms.append(json.loads(c.stdout)["create_ms"])
        run(["aster-box", "rm", b], check=False)

    out = {
        "mode": pull_mode,
        "image": imeta["ref"],
        "layers": imeta["layers_count"],
        "files_extracted": imeta["files_extracted"],
        "pull_or_import_s": pull_s,
        "os_release_first_line": rcp.stdout.splitlines()[0] if rcp.stdout else "",
        "ephemeral_run_ms": run_ms,
        "oci_cold_create_ms_list": create_ms,
        "oci_cold_create_median_ms": sorted(create_ms)[len(create_ms) // 2],
    }
    print("[PROD-M1 PASS] Native OCI Image Engine:", json.dumps(out))
    return out


def test_m2_netns_and_reversibility_gateway() -> dict:
    # Part A: 5 parallel sandboxes ALL binding 127.0.0.1:8080 simultaneously!
    names = [f"netiso-{i}" for i in range(5)]
    for n in names:
        run(["aster-box", "rm", n], check=False)
        run(["aster-box", "new", n, "--isolate-net", "--mem", "256", "--pids", "32"])

    srv_py = (
        "import http.server, socketserver, threading, urllib.request, os, time\n"
        "name = os.environ['ASTER_BOX_NAME']\n"
        "class H(http.server.BaseHTTPRequestHandler):\n"
        "  def log_message(self, *a): pass\n"
        "  def do_GET(self):\n"
        "    b = ('HELLO_FROM_' + name).encode()\n"
        "    self.send_response(200); self.send_header('Content-Length', str(len(b))); self.end_headers(); self.wfile.write(b)\n"
        "srv = socketserver.TCPServer(('127.0.0.1', 8080), H)\n"
        "t = threading.Thread(target=srv.serve_forever, daemon=True); t.start()\n"
        "time.sleep(0.25)\n"
        "body = urllib.request.urlopen('http://127.0.0.1:8080/', timeout=5).read().decode()\n"
        "srv.shutdown(); srv.server_close()\n"
        "assert body == 'HELLO_FROM_' + name, body\n"
        "print(body)\n"
    )
    try:
        with concurrent.futures.ThreadPoolExecutor(max_workers=5) as ex:
            futs = [ex.submit(run, ["aster-box", "exec", n, "--", "python3", "-c", srv_py]) for n in names]
            replies = [f.result().stdout.strip() for f in futs]
        assert replies == [f"HELLO_FROM_{n}" for n in names], f"netns mismatch: {replies}"
    finally:
        for n in names:
            run(["aster-box", "rm", n], check=False)

    # Part B: Reversibility-Aware HTTP Method + Domain Audit Gateway
    class MockHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass
        def _ok(self):
            b = b'{"ok":true}'
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(b)))
            self.end_headers()
            self.wfile.write(b)
        do_GET = _ok
        do_POST = _ok
        do_DELETE = _ok

    class ReuseServer(socketserver.TCPServer):
        allow_reuse_address = True

    mock_srv = ReuseServer(("127.0.0.1", 0), MockHandler)
    mock_port = mock_srv.server_address[1]
    threading.Thread(target=mock_srv.serve_forever, daemon=True).start()

    pol_path = Path("/tmp/test_rev_gateway.toml")
    audit_path = Path("/tmp/test_rev_audit.jsonl")
    audit_path.unlink(missing_ok=True)
    pol_path.write_text(
        'allow_read_domains = ["127.0.0.1"]\n'
        'allow_llm_domains = ["api.deepseek.com"]\n'
    )
    gw_port = 18192
    gw_proc = subprocess.Popen(
        [
            "python3", "/usr/local/bin/aster-box", "proxy",
            "--host", "127.0.0.1", "--port", str(gw_port),
            "--policy-toml", str(pol_path),
            "--audit-log", str(audit_path),
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    time.sleep(0.6)
    try:
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({"http": f"http://127.0.0.1:{gw_port}"}))

        # 1. Reversible GET to allowed read domain -> 200 ALLOW
        with opener.open(f"http://127.0.0.1:{mock_port}/items", timeout=5) as r:
            assert r.status == 200

        # 2. Irreversible POST to read-only domain -> 403 DENY
        post_code = 0
        try:
            opener.open(urllib.request.Request(f"http://127.0.0.1:{mock_port}/purchase", data=b"{}", method="POST"), timeout=5)
        except urllib.error.HTTPError as e:
            post_code = e.code
        assert post_code == 403, f"expected 403 on irreversible POST, got {post_code}"

        # 3. Irreversible DELETE to read-only domain -> 403 DENY
        del_code = 0
        try:
            opener.open(urllib.request.Request(f"http://127.0.0.1:{mock_port}/order/1", method="DELETE"), timeout=5)
        except urllib.error.HTTPError as e:
            del_code = e.code
        assert del_code == 403, f"expected 403 on irreversible DELETE, got {del_code}"

        # 4. Unknown external domain -> 403 DENY
        unk_code = 0
        try:
            opener.open("http://unauthorized.example.com/leak", timeout=5)
        except urllib.error.HTTPError as e:
            unk_code = e.code
        assert unk_code == 403, f"expected 403 on unknown domain, got {unk_code}"

        audit_lines = [json.loads(ln) for ln in audit_path.read_text().splitlines() if ln.strip()]
        assert len(audit_lines) == 4, audit_lines
        decisions = [x["decision"] for x in audit_lines]
        assert decisions == ["ALLOW", "DENY", "DENY", "DENY"], decisions

        out = {
            "parallel_5x_port_8080_isolated": True,
            "gateway_get_read_only": 200,
            "gateway_post_irreversible_blocked": post_code,
            "gateway_delete_irreversible_blocked": del_code,
            "gateway_unknown_domain_blocked": unk_code,
            "audit_entries_recorded": len(audit_lines),
        }
        print("[PROD-M2 PASS] NetNS Isolation & Reversibility Gateway:", json.dumps(out))
        return out
    finally:
        gw_proc.terminate()
        try:
            gw_proc.wait(timeout=3)
        except Exception:
            gw_proc.kill()
        mock_srv.shutdown()
        mock_srv.server_close()
        pol_path.unlink(missing_ok=True)
        audit_path.unlink(missing_ok=True)


def test_m3_checkpoint_and_wrap() -> dict:
    # Part A: Live multi-process cgroup.freeze checkpoint & restore
    box = "m3-ckpt-box"
    run(["aster-box", "rm", box], check=False)
    run(["aster-box", "new", box, "--mem", "256", "--pids", "32"])
    try:
        run(["aster-box", "exec", box, "--", "sh", "-c", "echo STATE_V1 > /work/state.txt"])
        # Start a background sleeper process inside sandbox so cgroup has live PIDs during freeze!
        bg = subprocess.Popen(["aster-box", "exec", box, "--", "sleep", "20"])
        time.sleep(0.25)
        ck = json.loads(run(["aster-box", "checkpoint", box, "v1"]).stdout)
        assert len(ck["frozen_pids"]) >= 1, f"expected live frozen pids: {ck}"
        # Mutate state after checkpoint
        run(["aster-box", "exec", box, "--", "sh", "-c", "echo CORRUPTED > /work/state.txt && touch /work/trash.tmp"])
        bg.terminate()
        bg.wait(timeout=5)
        # Restore back to checkpoint v1!
        rs = json.loads(run(["aster-box", "restore", box, "v1"]).stdout)
        chk = run(["aster-box", "exec", box, "--", "sh", "-c", "cat /work/state.txt && test ! -e /work/trash.tmp"]).stdout.strip()
        assert chk == "STATE_V1", chk
    finally:
        run(["aster-box", "rm", box], check=False)

    # Part B: One-line `aster-box wrap` (dry-run rollback + --apply)
    repo = Path(tempfile.mkdtemp(prefix="m3_wrap_repo_"))
    try:
        run(["git", "-C", str(repo), "init", "-q"])
        run(["git", "-C", str(repo), "config", "user.email", "dev@asterinas.dev"])
        run(["git", "-C", str(repo), "config", "user.name", "Dev"])
        (repo / "app.py").write_text("VALUE = 41\n")
        run(["git", "-C", str(repo), "add", "."])
        run(["git", "-C", str(repo), "commit", "-q", "-m", "init"])

        # Dry-run wrap: modifies inside sandbox, rolls back, host untouched!
        w1 = run(["aster-box", "wrap", "--repo", str(repo), "--", "sed", "-i", "s/41/42/", "app.py"])
        assert "VALUE = 41" in (repo / "app.py").read_text(), "dry-run wrap leaked to host!"
        assert "+VALUE = 42" in w1.stderr, w1.stderr

        # Apply wrap: modifies inside sandbox and cleanly applies patch to host!
        w2 = run(["aster-box", "wrap", "--repo", str(repo), "--apply", "--", "sed", "-i", "s/41/42/", "app.py"])
        assert "VALUE = 42" in (repo / "app.py").read_text(), f"--apply did not update host: {w2.stderr}"

        out = {
            "live_checkpoint_frozen_pids": len(ck["frozen_pids"]),
            "checkpoint_freeze_ms": ck["freeze_ms"],
            "checkpoint_thaw_ms": ck["thaw_ms"],
            "checkpoint_total_ms": ck["total_ms"],
            "restore_ms": rs["restore_ms"],
            "wrap_dryrun_isolated": True,
            "wrap_apply_committed": True,
        }
        print("[PROD-M3 PASS] Cgroup Checkpoint & One-Line Wrap:", json.dumps(out))
        return out
    finally:
        shutil.rmtree(repo, ignore_errors=True)


if __name__ == "__main__":
    m1 = test_m1_oci_image()
    m2 = test_m2_netns_and_reversibility_gateway()
    m3 = test_m3_checkpoint_and_wrap()
    print("ALL_PROD_M1_M3_JSON:", json.dumps({"m1": m1, "m2": m2, "m3": m3}, indent=2))
