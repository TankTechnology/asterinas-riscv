#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Phase B Silicon Verification Suite:
  B1: Time-Machine 2.0 (Dual-state atomic Memory+Disk rollback, FrozenCgroup, Hot COW Parallel Fork)
  B2: Declarative aster-box.toml Domain-Level Zero-Trust Policy (DNS -> Native Agent-LSM)
"""

from __future__ import annotations

import json
import os
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.path.insert(0, "/usr/local/lib")

import aster_timetravel as att  # noqa: E402


def test_b1_dual_state() -> dict:
    wdir = Path(tempfile.mkdtemp(prefix="aster_b1_dual_"))
    try:
        (wdir / "ledger.json").write_text(json.dumps({"balance": 100000, "version": 1}))
        (wdir / "sub").mkdir()
        (wdir / "sub/config.txt").write_text("SAFE_MODE=1\n")

        # Warm in-memory SQLite DB (10,000 rows)
        conn = sqlite3.connect(":memory:")
        conn.execute("CREATE TABLE accounts(id INTEGER PRIMARY KEY, bal INTEGER)")
        conn.executemany("INSERT INTO accounts VALUES (?, ?)", [(i, 100) for i in range(10000)])
        conn.commit()
        before_sum = conn.execute("SELECT SUM(bal) FROM accounts").fetchone()[0]
        assert before_sum == 1_000_000

        def destructive_agent_step():
            # Corrupt BOTH in-memory DB AND on-disk files!
            conn.execute("DELETE FROM accounts WHERE id < 5000")
            conn.execute("UPDATE accounts SET bal = 0")
            conn.commit()
            (wdir / "ledger.json").write_text(json.dumps({"balance": 0, "hacked": True}))
            (wdir / "sub/config.txt").unlink()
            (wdir / "evil_drop.bin").write_bytes(b"corrupted" * 1000)
            return conn.execute("SELECT SUM(bal) FROM accounts").fetchone()[0]

        res = att.try_dual_transaction(wdir, destructive_agent_step, verify=lambda total: total == 1_000_000)
        assert not res.committed, "expected rollback"

        # Verify BOTH memory AND disk are 100% intact!
        after_sum = conn.execute("SELECT SUM(bal) FROM accounts").fetchone()[0]
        assert after_sum == 1_000_000, f"memory corrupted: {after_sum}"
        assert json.loads((wdir / "ledger.json").read_text()) == {"balance": 100000, "version": 1}
        assert (wdir / "sub/config.txt").read_text() == "SAFE_MODE=1\n"
        assert not (wdir / "evil_drop.bin").exists()

        # Hot COW parallel fork from the 10k-row warm SQLite process (4 parallel workers)
        fork_res = att.hot_fork_parallel([
            (f"worker-{k}", lambda k=k: conn.execute(f"SELECT COUNT(*) FROM accounts WHERE id % 4 = {k}").fetchone()[0])
            for k in range(4)
        ])
        assert all(r["ok"] and r["value"] == 2500 for r in fork_res), f"fork mismatch: {fork_res}"
        avg_fork_ms = round(sum(r["fork_ms"] for r in fork_res) / len(fork_res), 3)

        # Verify FrozenCgroup helper
        cg = Path("/sys/fs/cgroup/phase-b1-freeze")
        cg.mkdir(exist_ok=True)
        try:
            with att.FrozenCgroup(cg) as fg:
                events = (cg / "cgroup.events").read_text()
                assert "frozen 1" in events, f"expected frozen 1, got {events}"
            freeze_ms = fg.freeze_ms
            thaw_ms = fg.thaw_ms
        finally:
            try:
                cg.rmdir()
            except OSError:
                pass

        out = {
            "dual_checkpoint_ms": res.checkpoint_ms,
            "vm_rewind_ms": res.vm_rewind_ms,
            "disk_restore_ms": res.disk_restore_ms,
            "avg_hot_fork_ms": avg_fork_ms,
            "fork_wall_ms": fork_res[0]["wall_ms"],
            "cgroup_freeze_ms": freeze_ms,
            "cgroup_thaw_ms": thaw_ms,
        }
        print(f"[PHASE-B1 PASS] Dual-State Time-Machine 2.0: {json.dumps(out)}")
        return out
    finally:
        shutil.rmtree(wdir, ignore_errors=True)


def test_b2_toml_zero_trust() -> dict:
    toml_path = Path("/tmp/test_phase_b2.toml")
    toml_path.write_text(
        'allow_domains = ["api.deepseek.com"]\n'
        'deny_paths = ["/etc/shadow", "/work/secret.key"]\n'
        'ro_paths = ["/work/readonly"]\n'
    )
    box = "phase-b2-zt"
    subprocess.run(["aster-box", "rm", box], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        cp = subprocess.run(
            ["aster-box", "new", box, "--toml", str(toml_path), "--mem", "256", "--pids", "32"],
            check=True, text=True, capture_output=True,
        )
        meta = json.loads(cp.stdout)
        assert meta.get("policy_file"), f"policy_file missing: {meta}"
        resolved_ips = meta.get("policy_meta", {}).get("allow_domains", {}).get("api.deepseek.com", [])
        assert len(resolved_ips) >= 1, f"DNS resolution failed: {meta}"

        # Seed files in merged rootfs before exec
        merged = Path(f"/var/lib/aster-box/boxes/{box}/merged")
        (merged / "work/secret.key").write_text("TOP_SECRET_CREDENTIAL")
        (merged / "work/readonly").mkdir(parents=True, exist_ok=True)
        (merged / "work/readonly/policy.txt").write_text("IMMUTABLE")
        (merged / "work/writable").mkdir(parents=True, exist_ok=True)

        # Verify inside sandbox:
        # 1. Reading /work/secret.key -> EACCES
        # 2. Writing /work/readonly/x -> EACCES (but reading policy.txt works!)
        # 3. Writing /work/writable/ok.txt -> SUCCEEDS
        # 4. TCP connect to unauthorized 1.1.1.1:443 -> EACCES
        # 5. TCP connect to resolved api.deepseek.com IPv4:443 -> ALLOWED (succeeds or non-EACCES)
        allowed_ip = resolved_ips[0]
        probe_py = f"""
import errno, socket
# 1. deny_path
try:
    open('/work/secret.key').read()
    raise SystemExit('FAIL: secret.key readable')
except PermissionError:
    pass
# 2. ro_path read ok, write EACCES
assert open('/work/readonly/policy.txt').read() == 'IMMUTABLE'
try:
    open('/work/readonly/hack.txt', 'w').write('x')
    raise SystemExit('FAIL: readonly writable')
except PermissionError:
    pass
# 3. writable path ok
open('/work/writable/ok.txt', 'w').write('ok')
# 4. unauthorized IPv4 1.1.1.1 blocked with EACCES
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.settimeout(3)
try:
    s.connect(('1.1.1.1', 443))
    raise SystemExit('FAIL: 1.1.1.1 was allowed!')
except OSError as e:
    assert e.errno == errno.EACCES, f'expected EACCES for 1.1.1.1, got {{e}}'
finally:
    s.close()
# 5. whitelisted api.deepseek.com IPv4 allowed
s2 = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s2.settimeout(5)
try:
    s2.connect(('{allowed_ip}', 443))
except OSError as e:
    assert e.errno != errno.EACCES, f'allowed domain IP blocked with EACCES: {{e}}'
finally:
    s2.close()
print('ZERO_TRUST_ALL_5_CHECKS_PASSED')
"""
        cp2 = subprocess.run(
            ["aster-box", "exec", box, "--", "python3", "-c", probe_py],
            text=True, capture_output=True,
        )
        if cp2.returncode != 0 or "ZERO_TRUST_ALL_5_CHECKS_PASSED" not in cp2.stdout:
            raise AssertionError(f"B2 probe failed rc={cp2.returncode} out={cp2.stdout} err={cp2.stderr}")

        out = {
            "allow_domains": meta["policy_meta"]["allow_domains"],
            "compiled_ipv4_count": meta["policy_meta"]["compiled_ipv4_count"],
            "blocked_1_1_1_1": "EACCES",
            "allowed_deepseek_ip": allowed_ip,
            "deny_and_ro_enforced": True,
        }
        print(f"[PHASE-B2 PASS] Domain-Level Zero-Trust: {json.dumps(out)}")
        return out
    finally:
        subprocess.run(["aster-box", "rm", box], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        toml_path.unlink(missing_ok=True)


if __name__ == "__main__":
    b1 = test_b1_dual_state()
    b2 = test_b2_toml_zero_trust()
    print(json.dumps({"phase_b1": b1, "phase_b2": b2}, indent=2))
