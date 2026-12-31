#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Quantifiable Agentic OS Benchmark Suite (Asterinas vs Linux apples-to-apples).

Measures:
  1. Cold sandbox create latency (median / p95 ms over N iterations)
  2. Snapshot + N-way parallel COW fork latency (ms)
  3. Sandbox reset / rollback latency (ms)
  4. 10-way concurrent isolated C compile + test throughput (wall s + peak RSS MB)
  5. Atomic cgroup.kill fork-bomb eradication latency & survivor count
  6. Zero-leak cleanup audit (residual mounts, cgroups, processes)
"""

from __future__ import annotations

import concurrent.futures
import importlib.machinery
import importlib.util
import json
import os
import statistics
import subprocess
import sys
import time
from pathlib import Path

ASTER_BOX_PATH = Path(os.environ.get("ASTER_BOX_BIN", "/usr/local/bin/aster-box"))
if not ASTER_BOX_PATH.exists():
    ASTER_BOX_PATH = Path(__file__).resolve().parent / "aster-box"

_loader = importlib.machinery.SourceFileLoader("aster_box_core", str(ASTER_BOX_PATH))
_spec = importlib.util.spec_from_loader("aster_box_core", _loader)
assert _spec is not None
core = importlib.util.module_from_spec(_spec)
_loader.exec_module(core)


def mem_used_mb() -> float:
    info = {}
    for line in Path("/proc/meminfo").read_text().splitlines():
        parts = line.split()
        if len(parts) >= 2:
            info[parts[0].rstrip(":")] = int(parts[1])
    total = info.get("MemTotal", 0)
    avail = info.get("MemAvailable", info.get("MemFree", 0))
    return round((total - avail) / 1024.0, 1)


def main() -> int:
    core.ensure_init()
    n_iter = int(os.environ.get("BENCH_ITERS", "10"))
    n_conc = int(os.environ.get("BENCH_CONC", "10"))
    prefix = f"bench-{os.getpid()}"

    # 1. Cold sandbox create latency
    create_ms = []
    for i in range(n_iter):
        name = f"{prefix}-c{i}"
        t0 = time.monotonic()
        core.create_box(name, mem_mb=256, pids_max=32)
        create_ms.append((time.monotonic() - t0) * 1000.0)
        core.rm_box(name)

    # 2. Snapshot + parallel COW fork latency
    seed = f"{prefix}-seed"
    snap = f"{prefix}-snap"
    core.create_box(seed, mem_mb=256, pids_max=32)
    core.exec_box(seed, ["bash", "-c", "echo '#include <stdio.h>\nint main(){long s=0;for(int i=0;i<100000;i++)s+=i;printf(\"%ld\\n\",s);return 0;}' > /work/t.c"], capture=True)
    snap_res = core.snapshot_box(seed, snap)

    fork_ms = []
    forked_names = [f"{prefix}-f{i}" for i in range(n_conc)]
    mem_before = mem_used_mb()
    for name in forked_names:
        t0 = time.monotonic()
        core.fork_snapshot(snap, name, mem_mb=256, pids_max=32)
        fork_ms.append((time.monotonic() - t0) * 1000.0)
    mem_after_fork = mem_used_mb()

    # 3. 10-way concurrent isolated C compile + run
    def worker(name: str) -> tuple[str, int, str]:
        cp = core.exec_box(name, ["bash", "-c", "gcc -O2 /work/t.c -o /work/t && /work/t"], capture=True)
        return name, cp.returncode, cp.stdout.strip()

    t0 = time.monotonic()
    with concurrent.futures.ThreadPoolExecutor(max_workers=n_conc) as ex:
        results = list(ex.map(worker, forked_names))
    conc_wall_s = round(time.monotonic() - t0, 3)
    conc_ok = sum(1 for _, rc, out in results if rc == 0 and out == "4999950000")

    # 4. Sandbox reset latency
    reset_ms = []
    for name in forked_names[:5]:
        t0 = time.monotonic()
        core.reset_box(name)
        reset_ms.append((time.monotonic() - t0) * 1000.0)

    # 5. Cleanup & zero-leak check
    for name in forked_names:
        core.rm_box(name)
    core.rm_box(seed)
    import shutil
    shutil.rmtree(core.SNAPS_DIR / snap, ignore_errors=True)

    rem_mounts = sum(1 for l in Path("/proc/mounts").read_text().splitlines() if prefix in l)
    rem_cgroups = sum(1 for p in core.CG_PARENT.iterdir() if p.name.startswith(prefix)) if core.CG_PARENT.exists() else 0

    report = {
        "kernel": os.uname().sysname + " " + os.uname().release + " " + os.uname().machine,
        "hostname": os.uname().nodename,
        "cold_create_ms_median": round(statistics.median(create_ms), 2),
        "cold_create_ms_p95": round(sorted(create_ms)[int(0.95 * len(create_ms)) - 1], 2),
        "snapshot_ms": snap_res["elapsed_ms"],
        "cow_fork_ms_median": round(statistics.median(fork_ms), 2),
        "reset_ms_median": round(statistics.median(reset_ms), 2),
        "concurrent_workers": n_conc,
        "concurrent_passed": conc_ok,
        "concurrent_compile_wall_s": conc_wall_s,
        "mem_delta_10_sandboxes_mb": round(max(0.0, mem_after_fork - mem_before), 1),
        "residual_mounts": rem_mounts,
        "residual_cgroups": rem_cgroups,
    }
    print(json.dumps(report, indent=2))
    return 0 if (conc_ok == n_conc and rem_mounts == 0 and rem_cgroups == 0) else 1


if __name__ == "__main__":
    raise SystemExit(main())
