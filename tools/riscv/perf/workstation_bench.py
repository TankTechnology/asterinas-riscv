#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Reproducible Megrez workstation benchmark (1 warmup + 7 median samples)."""

import argparse
import json
import os
import shutil
import statistics
import subprocess
import time
from pathlib import Path

MICRO_KEYS = (
    "getpid_ns",
    "stat_ns",
    "fork_exec_wait_ns",
    "pipe_pingpong_ns",
    "mmap_fault_ns",
)

N_UNITS = 120


def write_project(root: Path) -> None:
    decls = ["#pragma once"] + [f"int wsb_func_{i}(int x);" for i in range(N_UNITS)]
    (root / "wsb.h").write_text("\n".join(decls) + "\n")
    for i in range(N_UNITS):
        body = (
            '#include "wsb.h"\n'
            f"int wsb_func_{i}(int x) {{\n"
            f"    return x + {i + 17};\n"
            "}\n"
        )
        (root / f"unit_{i:03d}.c").write_text(body)
    calls = "\n".join(f"    total += wsb_func_{i}({i});" for i in range(N_UNITS))
    (root / "main.c").write_text(
        '#include <stdio.h>\n#include "wsb.h"\n'
        "int main(void) {\n    long total = 0;\n"
        f"{calls}\n"
        '    printf("%ld\\n", total);\n    return 0;\n}\n'
    )
    (root / "Makefile").write_text(
        "CC=gcc\nCFLAGS=-O2 -Wall\n"
        "OBJS=" + " ".join(f"unit_{i:03d}.o" for i in range(N_UNITS)) + " main.o\n\n"
        "wsb_prog: $(OBJS)\n\t$(CC) -O2 -o $@ $(OBJS)\n\n"
        "%.o: %.c wsb.h\n\t$(CC) $(CFLAGS) -c $< -o $@\n"
    )


def expected_sum() -> int:
    total = sum(i for i in range(N_UNITS))
    for i in range(N_UNITS):
        total += i + 17
    return total


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--micro", required=True, help="Path to static microbench binary"
    )
    parser.add_argument("--output", required=True, help="Output JSON path")
    parser.add_argument("--build-parent", default="/tmp/wsb-bench")
    args = parser.parse_args()

    parent = Path(args.build_parent)
    if parent.exists():
        shutil.rmtree(parent)
    parent.mkdir(parents=True)

    warm_dir = parent / "warmup"
    warm_dir.mkdir()
    write_project(warm_dir)
    subprocess.run(
        ["make", "-C", str(warm_dir), "-j4"], check=True, stdout=subprocess.DEVNULL
    )
    r = subprocess.run(
        [str(warm_dir / "wsb_prog")], check=True, capture_output=True, text=True
    )
    if int(r.stdout.strip()) != expected_sum():
        raise SystemExit(f"unexpected warmup binary output: {r.stdout!r}")
    shutil.rmtree(warm_dir)

    wall_samples = []
    for i in range(7):
        run_dir = parent / f"run_{i}"
        run_dir.mkdir()
        write_project(run_dir)
        t0 = time.monotonic()
        subprocess.run(
            ["make", "-C", str(run_dir), "-j4"], check=True, stdout=subprocess.DEVNULL
        )
        wall_ms = (time.monotonic() - t0) * 1000.0
        r = subprocess.run(
            [str(run_dir / "wsb_prog")], check=True, capture_output=True, text=True
        )
        if int(r.stdout.strip()) != expected_sum():
            raise SystemExit(f"unexpected build binary output: {r.stdout!r}")
        wall_samples.append(wall_ms)
        shutil.rmtree(run_dir)
    shutil.rmtree(parent)

    samples = {k: [] for k in MICRO_KEYS}
    for i in range(8):
        proc = subprocess.run([args.micro], check=True, capture_output=True, text=True)
        row = json.loads(proc.stdout.strip())
        if i == 0:
            continue
        for k in MICRO_KEYS:
            samples[k].append(row[k])

    medians = {k: statistics.median(samples[k]) for k in MICRO_KEYS}
    medians["make_j4_wall_ms"] = statistics.median(wall_samples)

    out = {
        "medians": medians,
        "samples": samples,
        "wall_samples_ms": wall_samples,
        "meta": {
            "uname": {
                "sysname": os.uname().sysname,
                "release": os.uname().release,
                "version": os.uname().version,
                "machine": os.uname().machine,
            },
            "nproc": os.cpu_count(),
            "affinity": sorted(os.sched_getaffinity(0))
            if hasattr(os, "sched_getaffinity")
            else None,
            "timestamp": time.time(),
        },
    }
    Path(args.output).write_text(json.dumps(out, indent=2) + "\n")
    print(json.dumps(out["medians"]))


if __name__ == "__main__":
    main()
