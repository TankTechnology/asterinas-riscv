#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0

"""Collect one observable snapshot from a running Asterinas machine.

The point is to make every bug report start from the same evidence: uptime,
load, memory pressure, blocked tasks, the security/trace counters and the tail
of the kernel log. It runs the same script locally or over SSH, so a board can
be snapshotted with one command:

    python3 -m tools.riscv.observe.snapshot --local --output snapshot.json

Nothing here writes to the kernel; every command is a read. That is deliberate:
an observer must not change the state it is trying to capture.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Iterable

# Each entry is a read-only shell command. Missing files are tolerated: an
# older kernel simply has fewer sections, and that should not fail a snapshot.
COMMANDS: dict[str, str] = {
    "uptime": "cat /proc/uptime 2>/dev/null || true",
    "loadavg": "cat /proc/loadavg 2>/dev/null || true",
    "meminfo": "cat /proc/meminfo 2>/dev/null || true",
    "vmstat": "cat /proc/vmstat 2>/dev/null || true",
    "pressure_cpu": "cat /proc/pressure/cpu 2>/dev/null || true",
    "pressure_io": "cat /proc/pressure/io 2>/dev/null || true",
    "pressure_memory": "cat /proc/pressure/memory 2>/dev/null || true",
    "interrupts": "cat /proc/interrupts 2>/dev/null || true",
    "stat": "head -20 /proc/stat 2>/dev/null || true",
    "security": "cat /proc/sys/kernel/asterinas_security_stats 2>/dev/null || true",
    "tlb": "cat /proc/sys/kernel/asterinas_tlb_flush_stats 2>/dev/null || true",
    "profile": "cat /proc/trace/profile 2>/dev/null || true",
    "dmesg": "dmesg 2>/dev/null | tail -40 || true",
    "failed_units": "systemctl --failed --no-legend 2>/dev/null || true",
    "disk": "df -h / 2>/dev/null || true",
    "blocked_tasks": (
        'for s in /proc/[0-9]*/task/[0-9]*/status; do '
        '[ -r "$s" ] || continue; '
        'state=$(sed -n "s/^State:[[:space:]]*//p" "$s" 2>/dev/null); '
        'case "$state" in D*) printf "%s %s\\n" "$s" "$state";; esac; '
        "done"
    ),
}

SECTION_MARKER = "=== asterinas-observe:"


def build_script() -> str:
    """The one shell script both transports run."""
    lines = []
    for name, command in COMMANDS.items():
        lines.append(f"echo '{SECTION_MARKER} {name}'")
        lines.append(command)
    return "\n".join(lines) + "\n"


@dataclass
class Snapshot:
    source: str
    sections: dict[str, str] = field(default_factory=dict)

    def parse(self) -> dict[str, Any]:
        return {
            "uptime": parse_uptime(self.sections.get("uptime", "")),
            "loadavg": parse_loadavg(self.sections.get("loadavg", "")),
            "meminfo": parse_key_values(
                self.sections.get("meminfo", ""), separator=":"
            ),
            "pressure": {
                "cpu": parse_pressure(self.sections.get("pressure_cpu", "")),
                "io": parse_pressure(self.sections.get("pressure_io", "")),
                "memory": parse_pressure(self.sections.get("pressure_memory", "")),
            },
            "security": parse_inline_key_values(self.sections.get("security", "")),
            "blocked_tasks": parse_blocked_tasks(
                self.sections.get("blocked_tasks", "")
            ),
            "disk": parse_disk(self.sections.get("disk", "")),
            "failed_units": [
                line.strip()
                for line in self.sections.get("failed_units", "").splitlines()
                if line.strip()
            ],
        }


def parse_sections(text: str) -> dict[str, str]:
    sections: dict[str, list[str]] = {}
    current: str | None = None
    for line in text.splitlines():
        if line.startswith(SECTION_MARKER):
            current = line[len(SECTION_MARKER) :].strip()
            sections[current] = []
        elif current is not None:
            sections[current].append(line)
    return {name: "\n".join(lines) for name, lines in sections.items()}


def parse_uptime(text: str) -> dict[str, float] | None:
    parts = text.split()
    if len(parts) < 2:
        return None
    try:
        return {"up_s": float(parts[0]), "idle_s": float(parts[1])}
    except ValueError:
        return None


def parse_loadavg(text: str) -> dict[str, float] | None:
    parts = text.split()
    if len(parts) < 3:
        return None
    try:
        return {
            "one": float(parts[0]),
            "five": float(parts[1]),
            "fifteen": float(parts[2]),
            "runnable": parts[3] if len(parts) > 3 else None,
        }
    except ValueError:
        return None


def parse_key_values(text: str, separator: str = ":") -> dict[str, str]:
    values: dict[str, str] = {}
    for line in text.splitlines():
        if separator not in line:
            continue
        key, _, value = line.partition(separator)
        key = key.strip()
        if key:
            values[key] = value.strip()
    return values


def parse_inline_key_values(text: str) -> dict[str, int]:
    values: dict[str, int] = {}
    for token in text.split():
        if "=" not in token:
            continue
        key, _, value = token.partition("=")
        try:
            values[key] = int(value)
        except ValueError:
            continue
    return values


def parse_pressure(text: str) -> dict[str, dict[str, float]]:
    result: dict[str, dict[str, float]] = {}
    for line in text.splitlines():
        parts = line.split()
        if not parts:
            continue
        kind = parts[0]
        values: dict[str, float] = {}
        for token in parts[1:]:
            if "=" not in token:
                continue
            key, _, value = token.partition("=")
            try:
                values[key] = float(value)
            except ValueError:
                continue
        if values:
            result[kind] = values
    return result


def parse_blocked_tasks(text: str) -> list[dict[str, str]]:
    tasks: list[dict[str, str]] = []
    for line in text.splitlines():
        parts = line.split(None, 1)
        if not parts or "D" not in (parts[1] if len(parts) > 1 else ""):
            continue
        path = parts[0]
        # /proc/<pid>/task/<tid>/status
        pieces = Path(path).parts
        if len(pieces) < 6:
            continue
        tasks.append(
            {
                "pid": pieces[2],
                "tid": pieces[4],
                "state": parts[1].strip() if len(parts) > 1 else "",
            }
        )
    return tasks


def parse_disk(text: str) -> dict[str, Any] | None:
    lines = [line for line in text.splitlines() if line.strip()]
    if len(lines) < 2:
        return None
    # `df` ends its header with two words ("Mounted on"), so split only the
    # first five columns and let the last token keep the mount point together.
    header = lines[0].split(None, 5)
    values = lines[1].split(None, 5)
    if len(values) < 5:
        return None
    return dict(zip(header, values))


def run_local(script: str) -> str:
    result = subprocess.run(
        ["sh", "-c", script],
        check=False,
        capture_output=True,
        text=True,
        timeout=60,
    )
    return result.stdout


def run_ssh(script: str, target: str, port: int, key: str | None) -> str:
    if not target or target.startswith("-") or not 1 <= port <= 65535:
        raise ValueError("invalid SSH destination or port")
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
    command.extend(["-p", str(port), "--", target, "sh -s"])
    result = subprocess.run(
        command,
        input=script,
        check=False,
        capture_output=True,
        text=True,
        timeout=90,
    )
    if result.returncode != 0:
        raise SystemExit(
            f"ssh to {target} failed (rc={result.returncode}): {result.stderr.strip()}"
        )
    return result.stdout


def render_summary(snapshot: Snapshot) -> str:
    parsed = snapshot.parse()
    lines = [f"source: {snapshot.source}"]

    uptime = parsed["uptime"]
    if uptime:
        lines.append(f"uptime: {uptime['up_s']:.1f} s (idle {uptime['idle_s']:.1f} s)")
    load = parsed["loadavg"]
    if load:
        lines.append(
            f"load: {load['one']:.2f} {load['five']:.2f} {load['fifteen']:.2f}"
        )

    mem = parsed["meminfo"]
    if mem:
        lines.append(
            "memory: total={} available={} cached={}".format(
                mem.get("MemTotal", "?"),
                mem.get("MemAvailable", "?"),
                mem.get("Cached", "?"),
            )
        )

    for kind, values in parsed["pressure"].items():
        if values.get("some"):
            lines.append(
                "pressure {}: some avg10={} avg60={} avg300={}".format(
                    kind,
                    values["some"].get("avg10", "?"),
                    values["some"].get("avg60", "?"),
                    values["some"].get("avg300", "?"),
                )
            )

    security = parsed["security"]
    if security:
        lines.append(
            "security: "
            + " ".join(f"{key}={value}" for key, value in sorted(security.items()))
        )

    blocked = parsed["blocked_tasks"]
    lines.append(f"blocked tasks: {len(blocked)}")
    for task in blocked[:10]:
        lines.append(f"  pid={task['pid']} tid={task['tid']} state={task['state']}")

    if parsed["failed_units"]:
        lines.append("failed units:")
        lines.extend(f"  {unit}" for unit in parsed["failed_units"][:10])

    disk = parsed["disk"]
    if disk:
        lines.append(
            "disk: {} used={} avail={} use%={}".format(
                disk.get("Mounted", disk.get("Filesystem", "?")),
                disk.get("Used", "?"),
                disk.get("Avail", "?"),
                disk.get("Use%", "?"),
            )
        )

    return "\n".join(lines) + "\n"


def collect(
    *, local: bool, target: str | None, port: int, key: str | None
) -> Snapshot:
    script = build_script()
    if local:
        output = run_local(script)
        source = "local"
    else:
        if not target:
            raise SystemExit("either --local or --ssh is required")
        output = run_ssh(script, target, port, key)
        source = target
    return Snapshot(source=source, sections=parse_sections(output))


def main(argv: Iterable[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--local", action="store_true", help="snapshot this host")
    source.add_argument("--ssh", metavar="USER@HOST", help="snapshot a remote host")
    parser.add_argument("--port", type=int, default=22)
    parser.add_argument("--key", help="SSH private key")
    parser.add_argument("--output", type=Path, help="write the JSON snapshot here")
    parser.add_argument(
        "--json", action="store_true", help="print JSON instead of a summary"
    )
    args = parser.parse_args(list(argv) if argv is not None else None)


    snapshot = collect(
        local=args.local, target=args.ssh, port=args.port, key=args.key
    )
    if args.output:
        payload = {
            "source": snapshot.source,
            "parsed": snapshot.parse(),
            "sections": snapshot.sections,
        }
        args.output.parent.mkdir(parents=True, exist_ok=True)
        with args.output.open("x", encoding="utf-8") as output:
            os.fchmod(output.fileno(), 0o600)
            json.dump(payload, output, indent=2, sort_keys=True)
            output.write("\n")
    if args.json:
        print(json.dumps({"source": snapshot.source, "parsed": snapshot.parse()}, indent=2))
    else:
        print(render_summary(snapshot), end="")
    return 0


if __name__ == "__main__":
    sys.exit(main())
