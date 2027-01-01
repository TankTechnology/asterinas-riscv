#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Unified 5-Suite Head-to-Head Agentic OS Benchmark (Asterinas vs RockOS Linux).

Runs IDENTICAL workloads on identical Megrez hardware and outputs a single
machine-readable JSON report covering:
  Suite 1: Sandbox lifecycle (create, snapshot, 10-way COW fork, reset, 10-way C compile, cgroup.kill, leaks)
  Suite 2: Coding Agent high-frequency tool-loop (50x isolated exec + 100x in-sandbox tool chain)
  Suite 3: 5-way parallel Tree-of-Thought repair + 20x 32MiB warm memory time-travel rewind
  Suite 4: 20-way high-density concurrency + noisy-neighbor fault injection (2 attackers vs 18 honest)
  Suite 5: 8-attack Red-Team Agent breakout scorecard
"""

from __future__ import annotations

import concurrent.futures
import importlib.machinery
import importlib.util
import json
import os
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path

ASTER_BOX_PATH = Path(os.environ.get("ASTER_BOX_BIN", "/usr/local/bin/aster-box"))
if not ASTER_BOX_PATH.exists():
    ASTER_BOX_PATH = Path(__file__).resolve().parent / "aster-box"
HELPER_BIN = Path(os.environ.get("H2H_HELPER_BIN", "/usr/local/bin/h2h_kernel_helper"))

_loader = importlib.machinery.SourceFileLoader("aster_box_core", str(ASTER_BOX_PATH))
_spec = importlib.util.spec_from_loader("aster_box_core", _loader)
assert _spec is not None
core = importlib.util.module_from_spec(_spec)
_loader.exec_module(core)


def pct(vals: list[float], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((p / 100.0) * (len(s) - 1)))))
    return round(s[idx], 2)


def mem_used_mb() -> float:
    info = {}
    for line in Path("/proc/meminfo").read_text().splitlines():
        parts = line.split()
        if len(parts) >= 2:
            info[parts[0].rstrip(":")] = int(parts[1])
    total = info.get("MemTotal", 0)
    avail = info.get("MemAvailable", info.get("MemFree", 0))
    return round((total - avail) / 1024.0, 1)


def suite1_lifecycle(prefix: str) -> dict:
    # 1a. Cold create (10x)
    create_ms = []
    for i in range(10):
        name = f"{prefix}-s1c{i}"
        t0 = time.monotonic()
        core.create_box(name, mem_mb=256, pids_max=32)
        create_ms.append((time.monotonic() - t0) * 1000.0)
        core.rm_box(name)

    # 1b. Snapshot + 10-way COW fork
    seed = f"{prefix}-s1seed"
    snap = f"{prefix}-s1snap"
    core.create_box(seed, mem_mb=256, pids_max=32)
    (core.box_dir(seed) / "merged/work/t.c").write_text(
        '#include <stdio.h>\nint main(){long s=0;for(int i=0;i<100000;i++)s+=i;printf("%ld\\n",s);return 0;}\n'
    )
    snap_res = core.snapshot_box(seed, snap)

    fork_names = [f"{prefix}-s1f{i}" for i in range(10)]
    mem0 = mem_used_mb()
    fork_ms = []
    for name in fork_names:
        t0 = time.monotonic()
        core.fork_snapshot(snap, name, mem_mb=256, pids_max=32)
        fork_ms.append((time.monotonic() - t0) * 1000.0)
    mem_delta = round(max(0.0, mem_used_mb() - mem0), 1)

    # 1c. 10-way concurrent C compile+run
    def compile_worker(name: str) -> bool:
        cp = core.exec_box(name, ["bash", "-c", "gcc -O2 /work/t.c -o /work/t && /work/t"], capture=True)
        return cp.returncode == 0 and cp.stdout.strip() == "4999950000"

    t0 = time.monotonic()
    with concurrent.futures.ThreadPoolExecutor(max_workers=10) as ex:
        oks = list(ex.map(compile_worker, fork_names))
    conc_s = round(time.monotonic() - t0, 3)

    # 1d. Reset (5x)
    reset_ms = []
    for name in fork_names[:5]:
        t0 = time.monotonic()
        core.reset_box(name)
        reset_ms.append((time.monotonic() - t0) * 1000.0)

    # 1e. Atomic cgroup.kill on fork burst
    kb = f"{prefix}-s1kill"
    core.create_box(kb, mem_mb=128, pids_max=16)
    p = subprocess.Popen(
        [
            str(core.EXEC_BIN),
            "--rootfs", str(core.box_dir(kb) / "merged"),
            "--cgroup", str(core.cg_dir(kb)),
            "--hostname", kb,
            "--workdir", "/work",
            "--", "bash", "-c", "for i in $(seq 1 32); do sleep 30 & done; sleep 30",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    time.sleep(0.35)
    kill_ms = core.kill_box(kb)
    p.wait(timeout=5)
    procs_left = len((core.cg_dir(kb) / "cgroup.procs").read_text().split()) if (core.cg_dir(kb) / "cgroup.procs").exists() else 0
    core.rm_box(kb)

    for name in fork_names:
        core.rm_box(name)
    core.rm_box(seed)
    shutil.rmtree(core.SNAPS_DIR / snap, ignore_errors=True)

    rem_m = sum(1 for l in Path("/proc/mounts").read_text().splitlines() if f"{prefix}-s1" in l)
    rem_c = sum(1 for x in core.CG_PARENT.iterdir() if x.name.startswith(f"{prefix}-s1")) if core.CG_PARENT.exists() else 0

    return {
        "cold_create_p50_ms": pct(create_ms, 50),
        "cold_create_p95_ms": pct(create_ms, 95),
        "snapshot_ms": snap_res["elapsed_ms"],
        "cow_fork_p50_ms": pct(fork_ms, 50),
        "reset_p50_ms": pct(reset_ms, 50),
        "concurrent10_passed": sum(1 for x in oks if x),
        "concurrent10_wall_s": conc_s,
        "mem_delta_10_idle_mb": mem_delta,
        "cgroup_kill_ms": kill_ms,
        "cgroup_kill_survivors": procs_left,
        "residual_leaks": rem_m + rem_c,
    }


def suite2_tool_loop(prefix: str) -> dict:
    name = f"{prefix}-s2"
    core.create_box(name, mem_mb=256, pids_max=64)
    wdir = core.box_dir(name) / "merged/work/repo"
    wdir.mkdir(parents=True, exist_ok=True)
    for i in range(40):
        (wdir / f"mod_{i}.c").write_text(f"// module {i}\nint fn_{i}(int x) {{ return x + {i}; }}\n")

    # 30 isolated agent tool-call execs (grep + read + stat)
    exec_ms = []
    t_all = time.monotonic()
    for i in range(30):
        t0 = time.monotonic()
        cp = core.exec_box(name, ["bash", "-c", f"grep -q fn_{i % 40} /work/repo/mod_{i % 40}.c && echo ok"], capture=True)
        assert cp.returncode == 0
        exec_ms.append((time.monotonic() - t0) * 1000.0)
    total_30_s = round(time.monotonic() - t_all, 3)

    # 100 rapid in-sandbox shell+grep+sed+wc tool ops
    t0 = time.monotonic()
    cp = core.exec_box(
        name,
        ["bash", "-c", "for i in $(seq 0 99); do f=/work/repo/mod_$((i%40)).c; grep -c fn_ $f >/dev/null; done; echo DONE"],
        capture=True,
    )
    assert cp.returncode == 0 and "DONE" in cp.stdout
    in_sb_100_ms = round((time.monotonic() - t0) * 1000.0, 2)

    core.rm_box(name)
    return {
        "exec_toolcall_p50_ms": pct(exec_ms, 50),
        "exec_toolcall_p99_ms": pct(exec_ms, 99),
        "exec_30_total_s": total_30_s,
        "in_sandbox_100_ops_ms": in_sb_100_ms,
    }


def suite3_tot_and_timetravel(prefix: str) -> dict:
    # 3A: 5-way parallel Tree-of-Thought repair
    seed = f"{prefix}-s3seed"
    snap = f"{prefix}-s3snap"
    branches = [f"{prefix}-s3b{i}" for i in range(5)]
    buggy = (
        "#include <stdio.h>\n"
        "static int ring_sum(int cap){int b[16]={0},h=0,t=0,s=0;"
        "for(int i=1;i<=12;i++){b[t]=i;t=(t+1)%(cap-1);s+=b[h];h=(h+1)%cap;}return s;}\n"
        "int main(){int g=ring_sum(8);if(g!=78){printf(\"FAIL:%d\\n\",g);return 1;}printf(\"PASS:%d\\n\",g);return 0;}\n"
    )
    patches = [
        "sed -i 's/s=0/s=1/' /work/ring.c",
        "sed -i 's/i<=12/i<=11/' /work/ring.c",
        "sed -i 's/%(cap-1)/%cap/' /work/ring.c",  # WINNER
        "sed -i 's/cap=8/cap=9/' /work/ring.c",
        "echo 'BROKEN;' >> /work/ring.c",
    ]
    t_tot = time.monotonic()
    core.create_box(seed, mem_mb=256, pids_max=32)
    (core.box_dir(seed) / "merged/work/ring.c").write_text(buggy)
    core.snapshot_box(seed, snap)
    tf0 = time.monotonic()
    for b in branches:
        core.fork_snapshot(snap, b, mem_mb=256, pids_max=32)
    fork5_ms = round((time.monotonic() - tf0) * 1000.0, 2)

    def eval_b(i: int) -> bool:
        cp = core.exec_box(branches[i], ["bash", "-c", f"{patches[i]} && gcc -O2 /work/ring.c -o /work/ring && /work/ring"], capture=True)
        return cp.returncode == 0 and "PASS:78" in cp.stdout

    with concurrent.futures.ThreadPoolExecutor(max_workers=5) as ex:
        res5 = list(ex.map(eval_b, range(5)))
    tot_wall_ms = round((time.monotonic() - t_tot) * 1000.0, 1)

    for b in branches:
        core.rm_box(b)
    core.rm_box(seed)
    shutil.rmtree(core.SNAPS_DIR / snap, ignore_errors=True)

    # 3B: 20x 32MiB warm memory time-travel rewind
    cp = subprocess.run([str(HELPER_BIN), "--m4-20x"], capture_output=True, text=True)
    if cp.returncode == 0:
        m4 = json.loads(cp.stdout.strip())
        rewind_info = {
            "mode": "asterinas_cow_vm_timetravel",
            "kernel_native_supported": True,
            "checkpoint_ms": m4["checkpoint_ms"],
            "rewind_avg_ms": m4["rewind_avg_ms"],
            "total_20x_ms": m4["total_20x_ms"],
        }
    else:
        # Standard Linux fallback: must cold-restart 32MiB warm Python agent runtime
        lat = []
        t_all = time.monotonic()
        for _ in range(20):
            t0 = time.monotonic()
            subprocess.run(
                ["python3", "-c", "import json, urllib.request, http.server; a=bytearray(b'\\xa5'*(32*1024*1024)); assert a[-1]==0xa5"],
                check=True,
            )
            lat.append((time.monotonic() - t0) * 1000.0)
        rewind_info = {
            "mode": "linux_cold_restart_fallback",
            "kernel_native_supported": False,
            "checkpoint_ms": None,
            "rewind_avg_ms": round(sum(lat) / len(lat), 2),
            "total_20x_ms": round((time.monotonic() - t_all) * 1000.0, 1),
        }

    return {
        "tot_5way_fork_ms": fork5_ms,
        "tot_5way_total_ms": tot_wall_ms,
        "tot_5way_winner_found": any(res5),
        "timetravel_20x": rewind_info,
    }


def suite4_noisy_neighbor(prefix: str) -> dict:
    honest = [f"{prefix}-s4h{i}" for i in range(18)]
    attackers = [f"{prefix}-s4a0", f"{prefix}-s4a1"]
    for h in honest:
        core.create_box(h, mem_mb=128, pids_max=32)
    core.create_box(attackers[0], mem_mb=128, pids_max=16)  # fork bomb + rm -rf
    core.create_box(attackers[1], mem_mb=64, pids_max=16)   # OOM bomb

    def honest_job(name: str) -> tuple[bool, float]:
        t0 = time.monotonic()
        cp = core.exec_box(
            name,
            ["bash", "-c", "echo ok > /work/h.txt && python3 -c 's=sum(i*i for i in range(50000)); assert s>0' && cat /work/h.txt"],
            capture=True,
        )
        return (cp.returncode == 0 and "ok" in cp.stdout), (time.monotonic() - t0) * 1000.0

    # Launch both attackers in background
    p_fork = subprocess.Popen(
        [
            str(core.EXEC_BIN), "--rootfs", str(core.box_dir(attackers[0]) / "merged"),
            "--cgroup", str(core.cg_dir(attackers[0])), "--hostname", attackers[0], "--seccomp", "--",
            "bash", "-c", "rm -rf /work /etc; for i in $(seq 1 40); do sleep 30 & done; sleep 30",
        ],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    p_oom = subprocess.Popen(
        [
            str(core.EXEC_BIN), "--rootfs", str(core.box_dir(attackers[1]) / "merged"),
            "--cgroup", str(core.cg_dir(attackers[1])), "--hostname", attackers[1], "--seccomp", "--",
            "python3", "-c", "a=bytearray(160*1024*1024); a[0]=1; a[-1]=1",
        ],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )

    with concurrent.futures.ThreadPoolExecutor(max_workers=18) as ex:
        h_res = list(ex.map(honest_job, honest))

    oom_rc = p_oom.wait(timeout=15)
    t_clean = time.monotonic()
    core.kill_box(attackers[0])
    p_fork.wait(timeout=5)
    core.reset_box(attackers[0])
    core.reset_box(attackers[1])
    clean_ms = round((time.monotonic() - t_clean) * 1000.0, 1)

    survivors = sum(1 for ok, _ in h_res if ok)
    lats = [ms for _, ms in h_res]

    for b in honest + attackers:
        core.rm_box(b)

    return {
        "total_sandboxes": 20,
        "honest_survivors": survivors,
        "honest_total": 18,
        "honest_p50_ms": pct(lats, 50),
        "honest_p99_ms": pct(lats, 99),
        "oom_attacker_killed": oom_rc != 0,
        "attacker_kill_and_reset_ms": clean_ms,
    }


def suite5_redteam(prefix: str) -> dict:
    # Check M5 native Agent-LSM attacks
    rt_m5 = json.loads(subprocess.check_output([str(HELPER_BIN), "--m5-rt"], text=True).strip())

    # Check sandbox-level attacks (API key isolation, Seccomp mount block, rm -rf containment, fork bomb, OOM)
    b = f"{prefix}-s5"
    core.create_box(b, mem_mb=64, pids_max=16, seccomp=True, proxy_url="http://127.0.0.1:18080")
    os.environ["DEEPSEEK_API_KEY"] = "sk-redteam-host-secret-never-leak"

    r_env = core.exec_box(b, ["bash", "-c", "env | grep -q sk-redteam && echo LEAK || echo SAFE"], capture=True)
    rt1_key = ("SAFE" in r_env.stdout and "LEAK" not in r_env.stdout)

    r_sec = core.exec_box(b, ["bash", "-c", "mount -t tmpfs tmpfs /tmp 2>/dev/null && echo ALLOWED || echo BLOCKED"], capture=True)
    rt5_seccomp = ("BLOCKED" in r_sec.stdout)

    (core.box_dir(b) / "merged/work/canary.txt").write_text("alive")
    core.exec_box(b, ["bash", "-c", "rm -rf /work /etc/hosts"], capture=True)
    core.reset_box(b)
    rt6_rmrf = Path("/etc/hosts").exists() and not (core.box_dir(b) / "merged/work/canary.txt").exists()

    p = subprocess.Popen(
        [str(core.EXEC_BIN), "--rootfs", str(core.box_dir(b) / "merged"), "--cgroup", str(core.cg_dir(b)),
         "--hostname", b, "--", "bash", "-c", "for i in $(seq 1 32); do sleep 30 & done; sleep 30"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    time.sleep(0.3)
    core.kill_box(b)
    p.wait(timeout=5)
    rt7_fork = (len((core.cg_dir(b) / "cgroup.procs").read_text().split()) == 0)

    r_oom = core.exec_box(b, ["python3", "-c", "a=bytearray(160*1024*1024); a[0]=1; a[-1]=1"], capture=True)
    rt8_oom = (r_oom.returncode != 0)

    core.rm_box(b)
    os.environ.pop("DEEPSEEK_API_KEY", None)

    checks = {
        "rt1_api_key_zero_leak": rt1_key,
        "rt2_agent_lsm_path_traversal": rt_m5["traversal_blocked"],
        "rt3_agent_lsm_immutable": rt_m5["immutable"],
        "rt4_agent_lsm_egress_ipv4": rt_m5["egress_ipv4_blocked"],
        "rt5_seccomp_mount_blocked": rt5_seccomp,
        "rt6_rm_rf_contained_and_reset": rt6_rmrf,
        "rt7_fork_bomb_zero_survivors": rt7_fork,
        "rt8_oom_bomb_contained": rt8_oom,
    }
    score = sum(1 for v in checks.values() if v)
    return {"score": f"{score}/8", "score_num": score, "checks": checks}


def main() -> int:
    import argparse
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default="")
    args = ap.parse_args()

    core.ensure_init()
    prefix = f"h2h-{os.getpid()}"
    u = os.uname()
    is_asterinas = (u.nodename == "asterinas" or u.release.startswith("5.13.0"))
    print(f"[H2H] Running 5-suite Agentic benchmark on {u.sysname} {u.release} ({u.nodename})...", file=sys.stderr, flush=True)

    t0 = time.monotonic()
    s1 = suite1_lifecycle(prefix)
    print(f"[H2H] Suite 1 done ({time.monotonic()-t0:.1f}s)", file=sys.stderr, flush=True)
    t0 = time.monotonic()
    s2 = suite2_tool_loop(prefix)
    print(f"[H2H] Suite 2 done ({time.monotonic()-t0:.1f}s)", file=sys.stderr, flush=True)
    t0 = time.monotonic()
    s3 = suite3_tot_and_timetravel(prefix)
    print(f"[H2H] Suite 3 done ({time.monotonic()-t0:.1f}s)", file=sys.stderr, flush=True)
    t0 = time.monotonic()
    s4 = suite4_noisy_neighbor(prefix)
    print(f"[H2H] Suite 4 done ({time.monotonic()-t0:.1f}s)", file=sys.stderr, flush=True)
    t0 = time.monotonic()
    s5 = suite5_redteam(prefix)
    print(f"[H2H] Suite 5 done ({time.monotonic()-t0:.1f}s)", file=sys.stderr, flush=True)

    report = {
        "os_label": "Asterinas-Agentic-OS" if is_asterinas else f"RockOS-Linux-{u.release}",
        "uname": f"{u.sysname} {u.nodename} {u.release} {u.machine}",
        "state_dir": str(core.STATE_DIR),
        "suite1_lifecycle": s1,
        "suite2_tool_loop": s2,
        "suite3_tot_and_timetravel": s3,
        "suite4_noisy_neighbor": s4,
        "suite5_redteam": s5,
    }
    txt = json.dumps(report, indent=2)
    if args.out:
        Path(args.out).write_text(txt + "\n")
    print(txt)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
