#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""M3 High-Intensity Soak Test for Asterinas Agent Box.

Continuously cycles: create -> exec (CPU+FS write) -> snapshot -> fork -> reset -> destroy
for the requested duration (default 1800s = 30 min), asserting 0 leaks and 0 failures.
"""

from __future__ import annotations

import argparse
import importlib.machinery
import importlib.util
import json
import os
import shutil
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
    return round((info.get("MemTotal", 0) - info.get("MemAvailable", info.get("MemFree", 0))) / 1024.0, 1)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--duration", type=int, default=1800, help="Duration in seconds (default 1800 = 30 min)")
    parser.add_argument("--summary", default="/tmp/aster-box-soak-summary.json")
    args = parser.parse_args()

    core.ensure_init()
    t_start = time.monotonic()
    mem_start = mem_used_mb()
    rounds = 0
    failures = 0

    while time.monotonic() - t_start < args.duration:
        rounds += 1
        bname = f"soak-{rounds}"
        sname = f"soak-snap-{rounds}"
        fname = f"soak-fork-{rounds}"
        try:
            core.create_box(bname, mem_mb=256, pids_max=32)
            r1 = core.exec_box(bname, ["bash", "-c", f"echo round-{rounds} > /work/r.txt && cat /work/r.txt"], capture=True)
            assert r1.returncode == 0 and f"round-{rounds}" in r1.stdout
            core.snapshot_box(bname, sname)
            core.fork_snapshot(sname, fname, mem_mb=256, pids_max=32)
            r2 = core.exec_box(fname, ["bash", "-c", "rm -rf /work/r.txt && echo wiped"], capture=True)
            assert r2.returncode == 0
            core.reset_box(fname)
            r3 = core.exec_box(fname, ["cat", "/work/r.txt"], capture=True)
            assert r3.returncode == 0 and f"round-{rounds}" in r3.stdout
        except Exception as e:
            failures += 1
            print(f"[soak] FAIL round={rounds}: {e}", flush=True)
        finally:
            core.rm_box(fname)
            core.rm_box(bname)
            shutil.rmtree(core.SNAPS_DIR / sname, ignore_errors=True)

        if rounds % 10 == 0:
            elapsed = int(time.monotonic() - t_start)
            print(f"[soak] rounds={rounds} failures={failures} elapsed={elapsed}s mem={mem_used_mb()}MB", flush=True)
        time.sleep(0.2)

    mem_end = mem_used_mb()
    rem_mounts = sum(1 for l in Path("/proc/mounts").read_text().splitlines() if "soak-" in l)
    rem_cgroups = sum(1 for p in core.CG_PARENT.iterdir() if p.name.startswith("soak-")) if core.CG_PARENT.exists() else 0
    summary = {
        "duration_s": round(time.monotonic() - t_start, 1),
        "rounds_completed": rounds,
        "failures": failures,
        "mem_start_mb": mem_start,
        "mem_end_mb": mem_end,
        "mem_drift_mb": round(mem_end - mem_start, 1),
        "residual_mounts": rem_mounts,
        "residual_cgroups": rem_cgroups,
        "status": "PASS" if (failures == 0 and rem_mounts == 0 and rem_cgroups == 0) else "FAIL",
    }
    Path(args.summary).write_text(json.dumps(summary, indent=2))
    print(json.dumps(summary, indent=2), flush=True)
    return 0 if summary["status"] == "PASS" else 1


if __name__ == "__main__":
    raise SystemExit(main())
