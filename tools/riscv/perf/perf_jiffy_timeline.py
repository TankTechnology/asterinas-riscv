#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0

"""Correlate Megrez Jiffies-based perf samples with CLOCK_MONOTONIC.

On the measured Asterinas kernel, times(2) and PERF_SAMPLE_TIME use the same
tick counter. Run 'capture SECONDS > anchors.json' alongside the recording on
the board. Feed 'perf script --ns -F tid,time,ip' to 'align anchors.json'
from the same boot and recording. Output times are monotonic nanoseconds.
"""

import argparse
from bisect import bisect_left, bisect_right
import json
import math
import os
from pathlib import Path
import re
import sys
import time


def capture(seconds):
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


def align(capture, lines):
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
        # times(2) floors its result. Observations in the same USER_HZ bin
        # cannot establish which event came first. Use adjacent distinct bins.
        left = bisect_left(ticks, tick) - 1
        right = bisect_right(ticks, tick)
        bounds = None
        if left >= 0 and right < len(ticks):
            bounds = [anchors[left][0], anchors[right][2]]
        yield {"tid": int(tid), "ip": ip, "perf_ns": ns, "monotonic_bounds_ns": bounds}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(dest="command", required=True)
    modes.add_parser("capture").add_argument("seconds", type=float)
    modes.add_parser("align").add_argument("anchors", type=Path)
    args = parser.parse_args()
    if args.command == "capture":
        print(json.dumps(capture(args.seconds)))
    else:
        for row in align(json.loads(args.anchors.read_text()), sys.stdin):
            print(json.dumps(row))


if __name__ == "__main__":
    main()
