#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0

"""Collect repeated command samples without treating wall time as guest latency.

The guest/wrapper must print exactly one PERF_SAMPLE=<number> line per run.
Raw stdout/stderr, including warmups and failed runs, are retained separately.
"""

from __future__ import annotations

import argparse
from bisect import bisect_left, bisect_right
import json
import math
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import time


def parse_sample(output: str) -> float:
    matches = re.findall(r"^PERF_SAMPLE=(\S+)\s*$", output, re.MULTILINE)
    if len(matches) != 1:
        raise ValueError("expected exactly one PERF_SAMPLE marker")
    value = float(matches[0])
    if not math.isfinite(value) or value < 0:
        raise ValueError("sample must be finite and non-negative")
    return value


def collect(command: list[str], output: Path, warmups: int, repeats: int,
            timeout_seconds: float) -> list[float]:
    if (not command or warmups < 1 or repeats < 3
            or not math.isfinite(timeout_seconds) or timeout_seconds <= 0):
        raise ValueError("requires a command, warmup, three repeats and positive timeout")
    # Refuse an existing directory so an interrupted run cannot be overwritten.
    output.mkdir(parents=True, exist_ok=False)
    samples = []
    for index in range(warmups + repeats):
        phase = "warmup" if index < warmups else "sample"
        prefix = output / f"{index:03d}-{phase}"
        started = time.monotonic()
        timed_out = False
        with prefix.with_suffix(".stdout").open("w") as stdout, \
                prefix.with_suffix(".stderr").open("w") as stderr:
            process = subprocess.Popen(command, stdout=stdout, stderr=stderr,
                                       start_new_session=True)
            try:
                process.wait(timeout=timeout_seconds)
            except subprocess.TimeoutExpired:
                timed_out = True
                # Terminate this invocation's process group, not unrelated VMs.
                signal_group = process.pid
                try:
                    os.killpg(signal_group, signal.SIGTERM)
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    os.killpg(signal_group, signal.SIGKILL)
                    process.wait()
                except ProcessLookupError:
                    process.wait()
        record = {"command": command, "phase": phase,
                  "elapsed_seconds": time.monotonic() - started,
                  "returncode": process.returncode, "timed_out": timed_out}
        prefix.with_suffix(".json").write_text(json.dumps(record, indent=2) + "\n")
        if timed_out or process.returncode:
            raise ValueError(f"{prefix.name} failed; raw logs retained")
        value = parse_sample(prefix.with_suffix(".stdout").read_text())
        if phase == "sample":
            samples.append(value)
    (output / "samples.json").write_text(json.dumps(samples, indent=2) + "\n")
    return samples


def capture_clock(seconds):
    if not math.isfinite(seconds) or seconds <= 0:
        raise ValueError("capture duration must be finite and positive")
    hz = os.sysconf("SC_CLK_TCK")
    boot_id = Path("/proc/sys/kernel/random/boot_id").read_text().strip()
    anchors = []
    deadline = time.monotonic() + seconds
    while True:
        before = time.monotonic_ns()
        tick = round(os.times().elapsed * hz)
        anchors.append((before, tick, time.monotonic_ns()))
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        time.sleep(min(0.003, remaining))
    return {"boot_id": boot_id, "hz": hz, "anchors": anchors}


def align_perf_samples(capture, lines):
    anchors, hz = capture["anchors"], capture["hz"]
    if hz <= 0 or not anchors:
        raise ValueError("expected a positive clock frequency and timestamp anchors")
    ticks = []
    last_after = -1
    for before, tick, after in anchors:
        if not last_after <= before <= after or (ticks and tick < ticks[-1]):
            raise ValueError("unordered clock anchors")
        ticks.append(tick)
        last_after = after
    for line in lines:
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        sample = re.fullmatch(r"\s*(\d+)\s+(\d+)\.(\d{9}):\s+([0-9a-fA-F]+)\s*", line)
        if not sample:
            raise ValueError("expected output from perf script --ns -F tid,time,ip")
        tid, seconds, fraction, ip = sample.groups()
        ns = int(seconds) * 1_000_000_000 + int(fraction)
        tick = ns * hz // 1_000_000_000
        # Observations within the same USER_HZ bin cannot establish event order.
        left = bisect_left(ticks, tick) - 1
        right = bisect_right(ticks, tick)
        bounds = None
        if left >= 0 and right < len(ticks):
            bounds = [anchors[left][0], anchors[right][2]]
        yield {"tid": int(tid), "ip": ip, "perf_ns": ns, "monotonic_bounds_ns": bounds}


def clock_main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(
        prog="collect_samples.py clock",
        description="Correlate Megrez perf ticks with CLOCK_MONOTONIC.",
    )
    modes = parser.add_subparsers(dest="command", required=True)
    modes.add_parser("capture").add_argument("seconds", type=float)
    modes.add_parser("align").add_argument("anchors", type=Path)
    args = parser.parse_args(argv)
    try:
        if args.command == "capture":
            print(json.dumps(capture_clock(args.seconds)))
        else:
            for row in align_perf_samples(json.loads(args.anchors.read_text()), sys.stdin):
                print(json.dumps(row))
    except (OSError, ValueError) as error:
        parser.error(str(error))
    return 0


def main() -> int:
    if sys.argv[1:2] == ["clock"]:
        return clock_main(sys.argv[2:])
    parser = argparse.ArgumentParser(
        description=__doc__,
        epilog="Use 'clock --help' to capture or align Megrez perf timestamps.",
    )
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--warmups", type=int, default=1)
    parser.add_argument("--repeats", type=int, default=5)
    parser.add_argument("--timeout-seconds", type=float, default=300)
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    try:
        collect(command, args.output, args.warmups, args.repeats, args.timeout_seconds)
    except (OSError, ValueError) as error:
        parser.error(str(error))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
