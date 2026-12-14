#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Validate paired RAM or Openbox traces and summarize medians and ranges."""
import argparse
import json
import math
from pathlib import Path
import re
from statistics import median


def pairs():
    for i in (1, 2, 3):
        for mode in (("on", "off") if i == 2 else ("off", "on")):
            yield i, mode


def ram(text):
    blocks = re.findall(r"^SAMPLE_BEGIN (\w+) ([123]) (on|off)\n(.*?)^SAMPLE_END \1 \2 \3$",
                        text, re.M | re.S)
    names = ("read", "randread", "write", "syscall", "pipe", "switch", "exec")
    expected = [(name, str(i), mode) for i, mode in pairs() for name in names]
    if [item[:3] for item in blocks] != expected or "RAM_BENCH_PASS" not in text:
        raise ValueError("incomplete RAM samples")
    if len(re.findall(r"^PROC_SAMPLES [1-9]\d*$", text, re.M)) != 3:
        raise ValueError("missing observer counts")
    for name, r, mode, body in blocks:
        if name in names[:3]:
            compact = re.findall(rf"^FIO_KIB_S {name} (\d+)$", body, re.M)
            if compact:
                value, = compact
                yield name, mode, "MiB/s", int(value) / 1024
                continue
            rows = [x.split(";") for x in body.splitlines() if x.startswith("3;fio-")]
            row, = rows
            col = 46 if name == "write" else 5
            if row[2] != name or row[4] != "0" or int(row[col]) <= 0 or int(row[col+3]) <= 0:
                raise ValueError("invalid fio result")
            yield name, mode, "MiB/s", float(row[col+1]) / 1024
        else:
            pattern = r"^4 ([\d.]+)$" if name == "switch" else r": ([\d.]+) microseconds$"
            value, = re.findall(pattern, body, re.M)
            yield name, mode, "us", float(value)


def desktop(text):
    header, *rows = map(json.loads, text.splitlines())
    if header["entries"] != 1024 or [(s["round"], s["mode"]) for s in rows] != list(pairs()):
        raise ValueError("incomplete desktop samples")
    for row in rows:
        if len(row["moves"]) != 40 or bool(row["samples"]) != (row["mode"] == "on"):
            raise ValueError("invalid observation")
        for name in ("xterm", "pcmanfm"):
            yield name, row["mode"], "ms", row[name]
        yield ("drag_ack" if header.get("drag") else "move_ack"), row["mode"], "ms", median(row["moves"])


def summarize(records):
    result = {}
    for name, mode, unit, value in records:
        if not math.isfinite(value) or value <= 0:
            raise ValueError(f"invalid sample for {name}")
        result.setdefault(name, dict(unit=unit, off=[], on=[]))[mode].append(value)
    for data in result.values():
        for mode in ("off", "on"):
            samples = data[mode]
            if len(samples) != 3:
                raise ValueError("expected three replicates")
            data[mode + "_median"] = median(samples)
            data[mode + "_range"] = max(samples) - min(samples)
        reverse = data["unit"] == "MiB/s"
        data["cost_pct"] = (data["on_median"] / data["off_median"] - 1) * (-100 if reverse else 100)
        data["noisy"] = any(data[m+"_range"] > data[m+"_median"] / 10 for m in ("off", "on"))
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("kind", choices=["desktop", "ram"])
    parser.add_argument("log", type=Path)
    args = parser.parse_args()
    decode = desktop if args.kind == "desktop" else ram
    print(json.dumps(summarize(decode(args.log.read_text(errors="replace"))), indent=2))
