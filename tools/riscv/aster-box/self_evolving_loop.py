#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""M7: Self-Evolving OS Autonomous Parallel Agent Loop on Asterinas.

Demonstrates the full A+C vision end-to-end:
  1. Seeds a failing C/system project inside an isolated Asterinas sandbox.
  2. Captures a 0-copy COW snapshot.
  3. Forks 3 parallel isolated candidate sandboxes in < 30 ms.
  4. Runs 3 parallel repair strategies concurrently (each in its own PID/MNT/UTS/IPC/cgroup/Seccomp cage).
  5. Evaluates all 3 candidates automatically, extracts the winning passing patch, and cleans up with 0 leaks.
"""

from __future__ import annotations

import concurrent.futures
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

BUGGY_SOURCE = r"""#include <stdint.h>
#include <stdio.h>

// Buggy ring-buffer index wrap: off-by-one causes lost element on wrap
static int ring_sum(int cap) {
    int buf[16] = {0};
    int head = 0, tail = 0, sum = 0;
    for (int i = 1; i <= 12; i++) {
        buf[tail] = i;
        tail = (tail + 1) % (cap - 1); // BUG: should be % cap
        sum += buf[head];
        head = (head + 1) % cap;
    }
    return sum;
}

int main(void) {
    int got = ring_sum(8);
    if (got != 78) {
        printf("FAIL: expected 78 got %d\n", got);
        return 1;
    }
    printf("PASS: ring_sum(8) = %d\n", got);
    return 0;
}
"""

CANDIDATE_PATCHES = [
    ("strategy-0-wrong-init", "sed -i 's/int sum = 0/int sum = 1/' /work/ring.c"),
    ("strategy-1-fix-modulo", "sed -i 's/% (cap - 1)/% cap/' /work/ring.c"),
    ("strategy-2-break-build", "echo 'SYNTAX_ERROR;' >> /work/ring.c"),
]


def main() -> int:
    core.ensure_init()
    run_id = f"m7-{os.getpid()}"
    seed = f"{run_id}-seed"
    snap = f"{run_id}-snap"
    branches = [f"{run_id}-b{i}" for i in range(len(CANDIDATE_PATCHES))]

    t_total = time.monotonic()
    core.create_box(seed, mem_mb=256, pids_max=32)
    (core.box_dir(seed) / "merged/work/ring.c").write_text(BUGGY_SOURCE)
    r_before = core.exec_box(seed, ["bash", "-c", "gcc -O2 /work/ring.c -o /work/ring && /work/ring"], capture=True)
    snap_res = core.snapshot_box(seed, snap)

    t_fork0 = time.monotonic()
    for b in branches:
        core.fork_snapshot(snap, b, mem_mb=256, pids_max=32)
    fork_all_ms = round((time.monotonic() - t_fork0) * 1000.0, 2)

    def eval_branch(idx: int) -> dict:
        bname = branches[idx]
        sname, patch_cmd = CANDIDATE_PATCHES[idx]
        t0 = time.monotonic()
        cp = core.exec_box(
            bname,
            ["bash", "-c", f"{patch_cmd} && gcc -O2 /work/ring.c -o /work/ring && /work/ring"],
            capture=True,
        )
        return {
            "branch": bname,
            "strategy": sname,
            "passed": cp.returncode == 0 and "PASS:" in cp.stdout,
            "returncode": cp.returncode,
            "output": (cp.stdout + cp.stderr).strip(),
            "elapsed_ms": round((time.monotonic() - t0) * 1000.0, 1),
        }

    with concurrent.futures.ThreadPoolExecutor(max_workers=len(branches)) as ex:
        results = list(ex.map(eval_branch, range(len(branches))))

    winner = next((r for r in results if r["passed"]), None)
    winning_code = ""
    if winner:
        winning_code = (core.box_dir(winner["branch"]) / "merged/work/ring.c").read_text()

    # Clean up all sandboxes and snapshot
    for b in branches:
        core.rm_box(b)
    core.rm_box(seed)
    shutil.rmtree(core.SNAPS_DIR / snap, ignore_errors=True)

    report = {
        "before_fix_output": r_before.stdout.strip(),
        "snapshot_ms": snap_res["elapsed_ms"],
        "parallel_3way_fork_ms": fork_all_ms,
        "total_wall_ms": round((time.monotonic() - t_total) * 1000.0, 1),
        "candidates": results,
        "winner": winner["strategy"] if winner else None,
        "winning_patch_verified": "% cap;" in winning_code,
    }
    print(json.dumps(report, indent=2))
    return 0 if (winner is not None and report["winning_patch_verified"]) else 1


if __name__ == "__main__":
    raise SystemExit(main())
