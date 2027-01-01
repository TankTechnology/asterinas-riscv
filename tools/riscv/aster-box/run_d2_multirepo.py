#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Phase D2: Multi-Repo Live DeepSeek API Autonomous Coding Benchmark on Megrez Silicon.

Runs real DeepSeek Harness (`dsh 0.2.2-rc.5`) inside isolated `aster-box` sandboxes across
4 real upstream open-source repositories (C + Python):
  1. antirez/sds         (C, 46-test suite)
  2. DaveGamble/cJSON    (C, Unity misc_tests suite)
  3. pallets/markupsafe  (Python, pytest test_escape.py)
  4. kjd/idna            (Python, unittest test_idna_errors.py)

Security invariant: reads ANTHROPIC_API_KEY strictly in host memory from ~/.claude/settings.json
and streams it over SSH stdin into Megrez's host-side `aster-box proxy` process memory.
Sandboxes ONLY receive the dummy placeholder key and talk to 127.0.0.1:18080.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import time
from pathlib import Path

MEGREZ = "root@58.206.232.20"
SETTINGS_PATH = Path.home() / ".claude" / "settings.json"


def load_host_credentials() -> tuple[str, str]:
    cfg = json.loads(SETTINGS_PATH.read_text())
    env = cfg.get("env", {})
    key = env.get("ANTHROPIC_API_KEY", "").strip()
    base = env.get("ANTHROPIC_BASE_URL", "https://api.deepseek.com/anthropic").strip().rstrip("/")
    if not key:
        raise RuntimeError(f"ANTHROPIC_API_KEY missing in {SETTINGS_PATH}")
    return key, base


REMOTE_RUNNER = r"""
import json, os, shutil, subprocess, sys, time
from pathlib import Path

# Read real API key from stdin (never in argv, never written to disk)
cred = json.loads(sys.stdin.readline())
real_key = cred["key"]
upstream = cred["base"]
os.environ["ASTER_BOX_STATE"] = "/tmp/aster-box-d2"
STATE = Path("/tmp/aster-box-d2")

# Ensure dsh runtime is unpacked
if not Path("/tmp/asterinas-dsh-runtime/bin/node").exists():
    Path("/tmp/asterinas-dsh-runtime").mkdir(parents=True, exist_ok=True)
    subprocess.run(["tar", "--no-same-owner", "-xzf", "/opt/asterinas-dsh/runtime.tar.gz", "-C", "/tmp/asterinas-dsh-runtime"], check=True)

# Start host-side key-injecting proxy in memory
proxy_env = os.environ.copy()
proxy_env["DEEPSEEK_API_KEY"] = real_key
proxy_env["ASTER_BOX_UPSTREAM"] = upstream
subprocess.run(["bash", "-c", "for p in $(pgrep -f 'aster-box proxy' || true); do kill $p 2>/dev/null || true; done"])
time.sleep(0.2)
proxy_proc = subprocess.Popen(
    ["python3", "/usr/local/bin/aster-box", "proxy", "--host", "127.0.0.1", "--port", "18188", "--upstream", upstream],
    env=proxy_env,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
)
time.sleep(0.8)

REPOS = [
    {
        "name": "antirez/sds",
        "dir": "/var/tmp/d2_repos/sds",
        "lang": "C",
        "bug_file": "sds.c",
        "bug_find": "newlen = (start > end) ? 0 : (end-start)+1;",
        "bug_replace": "newlen = (start >= end) ? 0 : (end-start)+1;",
        "test_cmd": "gcc -O2 -DSDS_TEST_MAIN sds.c -o /tmp/sds_t && /tmp/sds_t",
        "prompt": "Run `gcc -O2 -DSDS_TEST_MAIN sds.c -o /tmp/sds_t && /tmp/sds_t`. One test in sdsrange is failing due to a bug in sds.c. Find and fix the bug in sds.c so all 46 tests pass, and verify by re-running the test command. Keep your final reply concise.",
    },
    {
        "name": "DaveGamble/cJSON",
        "dir": "/var/tmp/d2_repos/cJSON",
        "lang": "C",
        "bug_file": "cJSON.c",
        "bug_find": "    return (item->type & 0xff) == cJSON_True;",
        "bug_replace": "    return (item->type & 0xff) == cJSON_False;",
        "test_cmd": "gcc -O2 tests/unity/src/unity.c tests/misc_tests.c -I. -Itests/unity/src -lm -o /tmp/cjson_t && /tmp/cjson_t",
        "prompt": "Run `gcc -O2 tests/unity/src/unity.c tests/misc_tests.c -I. -Itests/unity/src -lm -o /tmp/cjson_t && /tmp/cjson_t`. A test fails in cJSON_IsTrue inside cJSON.c. Fix the bug in cJSON.c and verify the test binary exits 0 with 0 failures. Keep your final reply concise.",
    },
    {
        "name": "pallets/markupsafe",
        "dir": "/var/tmp/d2_repos/markupsafe",
        "lang": "Python",
        "bug_file": "src/markupsafe/_native.py",
        "bug_find": '        .replace(\'"\', "&#34;")',
        "bug_replace": '        # .replace(\'"\', "&#34;")',
        "test_cmd": "PYTHONPATH=src python3 -m pytest -q tests/test_escape.py",
        "prompt": "Run `PYTHONPATH=src python3 -m pytest -q tests/test_escape.py`. Notice tests fail because double quotes are not escaped in src/markupsafe/_native.py. Fix src/markupsafe/_native.py so all tests in tests/test_escape.py pass, and re-run pytest to verify. Keep your final reply concise.",
    },
    {
        "name": "kjd/idna",
        "dir": "/var/tmp/d2_repos/idna",
        "lang": "Python",
        "bug_file": "idna/core.py",
        "bug_find": '    if label[2:4] == "--":',
        "bug_replace": '    if label[2:4] == "---":',
        "test_cmd": "python3 -m unittest tests/test_idna_errors.py",
        "prompt": "Run `python3 -m unittest tests/test_idna_errors.py`. A test fails because of a bug in idna/core.py in check_hyphen_ok. Fix idna/core.py so all tests in tests/test_idna_errors.py pass, and verify by re-running unittest. Keep your final reply concise.",
    },
]

def run_cmd(cmd, timeout=180):
    return subprocess.run(cmd, text=True, capture_output=True, timeout=timeout)

results = []
try:
    for idx, spec in enumerate(REPOS):
        box = f"d2-repo-{idx}"
        snap = f"d2-snap-{idx}"
        subprocess.run(["aster-box", "rm", box], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        shutil.rmtree(STATE / "snapshots" / snap, ignore_errors=True)

        c_cp = run_cmd(["aster-box", "new", box, "--mem", "1536", "--pids", "128", "--cpu", "0", "--proxy", "http://127.0.0.1:18188"])
        c_meta = json.loads(c_cp.stdout)

        dst_repo = STATE / "boxes" / box / "merged/work/repo"
        shutil.copytree(spec["dir"], dst_repo, symlinks=True)
        # Copy dsh profile dir (sanitize any sk- if present; real key NEVER enters sandbox)
        dst_dsh = STATE / "boxes" / box / "merged/root/.dsh"
        src_dsh = Path("/var/lib/asterinas-dsh/home/.dsh")
        if src_dsh.exists():
            shutil.copytree(src_dsh, dst_dsh, symlinks=True)
            cred_f = dst_dsh / ".credentials.yaml"
            if cred_f.exists():
                import re as _re
                cred_f.write_text(_re.sub(r"sk-[A-Za-z0-9_-]{10,}", "aster-box-key-injected-by-host-proxy", cred_f.read_text()))

        # Inject realistic bug and commit it as starting baseline so `git diff` shows ONLY the agent's fix!
        bf = dst_repo / spec["bug_file"]
        orig = bf.read_text()
        assert spec["bug_find"] in orig, f"bug site not found in {spec['name']}/{spec['bug_file']}"
        bf.write_text(orig.replace(spec["bug_find"], spec["bug_replace"], 1))
        subprocess.run(["git", "-C", str(dst_repo), "config", "user.email", "bench@asterinas.dev"], check=True)
        subprocess.run(["git", "-C", str(dst_repo), "config", "user.name", "Bench"], check=True)
        subprocess.run(["git", "-C", str(dst_repo), "commit", "-am", "inject benchmark bug", "-q"], check=True)

        # Snapshot clean buggy baseline for instant COW rollback
        s_cp = run_cmd(["aster-box", "snapshot", box, snap])
        s_meta = json.loads(s_cp.stdout)

        # 1. Confirm pre-task test FAILS and real key NEVER leaks into sandbox
        pre_cp = run_cmd(["aster-box", "exec", box, "--workdir", "/work/repo", "--", "bash", "-lc", spec["test_cmd"]])
        pre_failed = pre_cp.returncode != 0
        env_cp = run_cmd(["aster-box", "exec", box, "--workdir", "/work/repo", "--", "env"])
        key_zero_leak = (real_key not in env_cp.stdout) and ("aster-box-key-injected-by-host-proxy" in env_cp.stdout)

        # 2. Run real DeepSeek Harness (dsh headless) inside sandbox via host Key-Safe Proxy!
        t0 = time.monotonic()
        dsh_cp = run_cmd([
            "aster-box", "exec", box, "--workdir", "/work/repo", "--bind-dsh", "--",
            "env", "HOME=/root", "DSH_HOME=/root/.dsh",
            "PATH=/app/bin:/app/node_modules/.bin:/usr/bin:/bin",
            "DEEPSEEK_BASE_URL=http://127.0.0.1:18188",
            "DEEPSEEK_API_KEY=aster-box-key-injected-by-host-proxy",
            "/app/bin/node", "--expose-internals", "/app/node_modules/.bin/dsh",
            "headless", "--permission-mode", "danger-full-access", "--approval-policy", "never",
            spec["prompt"],
        ], timeout=180)
        agent_wall_s = round(time.monotonic() - t0, 2)

        # 3. Verify real upstream test suite NOW PASSES!
        post_cp = run_cmd(["aster-box", "exec", box, "--workdir", "/work/repo", "--", "bash", "-lc", spec["test_cmd"]])
        post_passed = post_cp.returncode == 0
        diff_cp = run_cmd(["git", "-C", str(dst_repo), "diff"])
        diff_lines = len([ln for ln in diff_cp.stdout.splitlines() if ln.startswith(("+", "-")) and not ln.startswith(("+++", "---"))])

        # 4. Verify instant COW rollback restores buggy pre-task state cleanly!
        r_cp = run_cmd(["aster-box", "reset", box])
        r_meta = json.loads(r_cp.stdout)
        diff_after_rb = run_cmd(["git", "-C", str(dst_repo), "diff"]).stdout

        rec = {
            "repo": spec["name"],
            "lang": spec["lang"],
            "create_ms": c_meta["create_ms"],
            "snapshot_ms": s_meta["elapsed_ms"],
            "pre_test_failed": pre_failed,
            "key_zero_leak": key_zero_leak,
            "dsh_rc": dsh_cp.returncode,
            "agent_wall_s": agent_wall_s,
            "post_test_passed": post_passed,
            "diff_lines": diff_lines,
            "rollback_ms": r_meta["reset_ms"],
            "rollback_clean": len(diff_after_rb) == 0,
        }
        results.append(rec)
        print("REPO_RESULT:", json.dumps(rec), flush=True)

        subprocess.run(["aster-box", "rm", box], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        shutil.rmtree(STATE / "snapshots" / snap, ignore_errors=True)
finally:
    proxy_proc.terminate()
    shutil.rmtree(STATE, ignore_errors=True)
    try:
        proxy_proc.wait(timeout=3)
    except Exception:
        proxy_proc.kill()

print("FINAL_D2_JSON:", json.dumps(results))
"""


def main() -> int:
    import base64
    key, base = load_host_credentials()
    payload = json.dumps({"key": key, "base": base}) + "\n"
    b64 = base64.b64encode(REMOTE_RUNNER.encode()).decode()
    remote_cmd = f"python3 -c 'import base64; exec(base64.b64decode(\"{b64}\").decode())'"
    cp = subprocess.run(
        ["timeout", "480", "ssh", "-o", "ConnectTimeout=10", MEGREZ, remote_cmd],
        input=payload,
        text=True,
        capture_output=True,
    )
    out = cp.stdout.replace(key, "[REDACTED]")
    err = cp.stderr.replace(key, "[REDACTED]")
    print(out)
    if err.strip():
        print("STDERR:", err, file=sys.stderr)
    return cp.returncode


if __name__ == "__main__":
    raise SystemExit(main())
