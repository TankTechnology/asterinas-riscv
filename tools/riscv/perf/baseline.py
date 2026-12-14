#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0

"""Record a board/host performance baseline with provenance.

The existing `collect_samples.py` answers "what are the numbers"; this tool
answers "which machine, which kernel, which rootfs, and did the last change
make it worse". Each case is a shell command that prints exactly one
`PERF_SAMPLE=<number>` line; the runner discards one warmup, then records
repetitions, and writes a JSON baseline next to the raw samples.

    python3 baseline.py --ssh user@board.example --output /tmp/baseline
    python3 baseline.py --local --suite quick --output /tmp/baseline
    python3 baseline.py --compare old.json --output /tmp/new

The built-in `quick` suite is a regression proxy, not a spec benchmark: it
includes Python's startup and interpreter cost, so compare it only against the
same userspace. LMBench and fio remain the kernel-level baselines.
"""

from __future__ import annotations

import argparse
import json
import re
import statistics
import subprocess
import sys
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Iterable

SAMPLE_RE = re.compile(r"^PERF_SAMPLE=(\S+)\s*$", re.MULTILINE)


@dataclass(frozen=True)
class Case:
    name: str
    command: str
    unit: str
    direction: str  # "lower" or "higher"


# Python is used because every Debian image here ships it and it needs no
# cross-compilation. The numbers are end-to-end userspace+syscall costs and
# are intentionally compared only within the same rootfs.
QUICK_SUITE: tuple[Case, ...] = (
    Case(
        "getpid_10k",
        "python3 -c 'import os,time;\n"
        "t=time.monotonic()\n"
        "for _ in range(10000): os.getpid()\n"
        "print(f\"PERF_SAMPLE={(time.monotonic()-t)*1e6/10000}\")'",
        "us/op",
        "lower",
    ),
    Case(
        "stat_2k",
        "python3 -c 'import os,time;\n"
        "t=time.monotonic()\n"
        "for _ in range(2000): os.stat(\"/usr/bin/env\")\n"
        "print(f\"PERF_SAMPLE={(time.monotonic()-t)*1e6/2000}\")'",
        "us/op",
        "lower",
    ),
    Case(
        "fork_exec_30",
        "python3 -c 'import os,time;\n"
        "t=time.monotonic()\n"
        "for _ in range(30):\n"
        " pid=os.fork()\n"
        " if pid==0: os.execv(\"/bin/true\",[\"true\"])\n"
        " os.waitpid(pid,0)\n"
        "print(f\"PERF_SAMPLE={(time.monotonic()-t)*1e6/30}\")'",
        "us/op",
        "lower",
    ),
    Case(
        "pipe_roundtrip_2k",
        "python3 -c 'import os,time;\n"
        "r,w=os.pipe()\n"
        "t=time.monotonic()\n"
        "for _ in range(2000):\n"
        " os.write(w,b\"x\"); os.read(r,1)\n"
        "print(f\"PERF_SAMPLE={(time.monotonic()-t)*1e6/2000}\")'",
        "us/op",
        "lower",
    ),
    Case(
        "read_4k_2000",
        "python3 -c 'import os,time;\n"
        "fd=os.open(\"/etc/hostname\",os.O_RDONLY)\n"
        "t=time.monotonic()\n"
        "for _ in range(2000):\n"
        " os.lseek(fd,0,0); os.read(fd,4096)\n"
        "print(f\"PERF_SAMPLE={(time.monotonic()-t)*1e6/2000}\")'",
        "us/op",
        "lower",
    ),
    Case(
        "mkdir_rm_500",
        "python3 -c 'import os,tempfile,time,shutil;\n"
        "d=tempfile.mkdtemp(); t=time.monotonic()\n"
        "for i in range(500):\n"
        " os.mkdir(os.path.join(d,str(i)))\n"
        "for i in range(500):\n"
        " os.rmdir(os.path.join(d,str(i)))\n"
        "print(f\"PERF_SAMPLE={(time.monotonic()-t)*1e6/500}\")\n"
        "shutil.rmtree(d)'",
        "us/op",
        "lower",
    ),
)

PROVENANCE_SCRIPT = """\
echo "uname=$(uname -a)"
echo "cmdline=$(cat /proc/cmdline 2>/dev/null)"
echo "date=$(date -u +%Y-%m-%dT%H:%M:%SZ 2>/dev/null)"
echo "nproc=$(nproc 2>/dev/null)"
echo "kernel_sha256=$(sha256sum /root/kernel-rel.img 2>/dev/null | cut -d' ' -f1)"
echo "rootfs=$(cat /etc/asterinas-build-time 2>/dev/null)"
"""


def parse_sample(output: str) -> float:
    matches = SAMPLE_RE.findall(output)
    if len(matches) != 1:
        raise ValueError("expected exactly one PERF_SAMPLE marker")
    value = float(matches[0])
    if not value >= 0:
        raise ValueError("sample must be non-negative")
    return value


def shell(mode: str, target: str | None, port: int, key: str | None) -> list[str]:
    if mode == "local":
        return ["sh", "-s"]
    command = [
        "ssh",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=8",
    ]
    if key:
        command.extend(["-i", key])
    command.extend(["-p", str(port), "--", target or "", "sh -s"])
    return command


def run_script(
    script: str, *, mode: str, target: str | None, port: int, key: str | None, timeout: float
) -> str:
    result = subprocess.run(
        shell(mode, target, port, key),
        input=script,
        capture_output=True,
        text=True,
        timeout=timeout,
        check=False,
    )
    if result.returncode != 0:
        raise RuntimeError(
            f"command failed (rc={result.returncode}): {result.stderr.strip()}"
        )
    return result.stdout


def parse_provenance(text: str) -> dict[str, str]:
    values: dict[str, str] = {}
    for line in text.splitlines():
        if "=" in line:
            key, _, value = line.partition("=")
            values[key.strip()] = value.strip()
    return values


def collect_case(
    case: Case,
    *,
    mode: str,
    target: str | None,
    port: int,
    key: str | None,
    warmups: int,
    repetitions: int,
    timeout: float,
) -> list[float]:
    samples: list[float] = []
    for index in range(warmups + repetitions):
        output = run_script(
            case.command,
            mode=mode,
            target=target,
            port=port,
            key=key,
            timeout=timeout,
        )
        value = parse_sample(output)
        if index >= warmups:
            samples.append(value)
    return samples


def summarize(samples: list[float], case: Case) -> dict[str, object]:
    return {
        "samples": samples,
        "count": len(samples),
        "median": statistics.median(samples),
        "min": min(samples),
        "max": max(samples),
        "unit": case.unit,
        "direction": case.direction,
    }


def load_suite(path: Path | None) -> tuple[Case, ...]:
    if path is None:
        return QUICK_SUITE
    document = json.loads(path.read_text())
    cases = []
    for entry in document.get("cases", []):
        cases.append(
            Case(
                name=str(entry["name"]),
                command=str(entry["command"]),
                unit=str(entry.get("unit", "value")),
                direction=str(entry.get("direction", "lower")),
            )
        )
    if not cases:
        raise ValueError("suite has no cases")
    return tuple(cases)


def compare(old: dict, new: dict, limit: float) -> list[str]:
    lines: list[str] = []
    old_cases = old.get("cases", {})
    for name, case in new.get("cases", {}).items():
        if name not in old_cases:
            continue
        before = old_cases[name]["median"]
        after = case["median"]
        if before == 0:
            continue
        change = (after - before) / before * 100.0
        worse = change > limit if case["direction"] == "lower" else change < -limit
        flag = "REGRESSION" if worse else "ok"
        lines.append(
            f"{name}: {before:.3f} -> {after:.3f} {case['unit']} "
            f"({change:+.1f}%) {flag}"
        )
    return lines


def main(argv: Iterable[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--local", action="store_true")
    parser.add_argument("--ssh", metavar="USER@HOST")
    parser.add_argument("--port", type=int, default=22)
    parser.add_argument("--key")
    parser.add_argument("--suite", type=Path, help="JSON suite; default is the built-in quick suite")
    parser.add_argument("--output", type=Path, required=True, help="output directory")
    parser.add_argument("--warmups", type=int, default=1)
    parser.add_argument("--repetitions", type=int, default=3)
    parser.add_argument("--timeout", type=float, default=120.0)
    parser.add_argument("--compare", type=Path, help="older baseline JSON")
    parser.add_argument("--regression-limit", type=float, default=10.0)
    args = parser.parse_args(list(argv) if argv is not None else None)

    if args.local == bool(args.ssh):
        parser.error("choose exactly one of --local or --ssh")
    mode = "local" if args.local else "ssh"

    cases = load_suite(args.suite)
    provenance_text = run_script(
        PROVENANCE_SCRIPT,
        mode=mode,
        target=args.ssh,
        port=args.port,
        key=args.key,
        timeout=args.timeout,
    )
    provenance = parse_provenance(provenance_text)
    provenance["target"] = "local" if args.local else (args.ssh or "")

    results: dict[str, dict[str, object]] = {}
    for case in cases:
        print(f"== {case.name}", file=sys.stderr)
        samples = collect_case(
            case,
            mode=mode,
            target=args.ssh,
            port=args.port,
            key=args.key,
            warmups=args.warmups,
            repetitions=args.repetitions,
            timeout=args.timeout,
        )
        results[case.name] = summarize(samples, case)

    document = {
        "schema_version": 1,
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "provenance": provenance,
        "cases": results,
    }

    args.output.mkdir(parents=True, exist_ok=True)
    (args.output / "baseline.json").write_text(
        json.dumps(document, indent=2, sort_keys=True) + "\n"
    )

    if args.compare:
        old = json.loads(args.compare.read_text())
        for line in compare(old, document, args.regression_limit):
            print(line)
    else:
        for name, case in results.items():
            print(
                f"{name}: median={case['median']:.3f} {case['unit']} "
                f"(min={case['min']:.3f} max={case['max']:.3f})"
            )
    return 0


if __name__ == "__main__":
    sys.exit(main())
