#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
# Status: manual -- QEMU cgroup memory.max OOM gate (`rt cgroup-oom`); documented in the RISC-V README.

"""Check cgroup memory.max OOM kill behavior on a real QEMU user process.

Run against a built RISC-V kernel image. The guest mounts cgroup2, gives a child
a 16 MiB `memory.max` limit, and has it allocate 128 MiB. The gate passes only
if the child dies by SIGKILL, `oom`/`oom_kill` events are non-zero, a survivor
process can still allocate 8 MiB afterwards, and `memory.current` is released.
"""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys

REPO_ROOT = Path(__file__).resolve().parents[3]
INIT_SOURCE = Path(__file__).with_name("cgroup_oom_init.c")
PASS_MARKER = "CGROUP_OOM_GATE_PASS"
FAIL_MARKER = "CGROUP_OOM_FAIL"


class GateError(RuntimeError):
    """The guest result or evidence failed validation."""


def build_qemu_command(kernel: Path, initramfs: Path) -> list[str]:
    return [
        "qemu-system-riscv64",
        "-machine", "virt",
        "-cpu", "rv64,sv48=true,svpbmt=true,zkr=true,svadu=false,svade=true",
        "-m", "2G",
        "-smp", "4",
        "-nographic",
        "-monitor", "none",
        "-kernel", str(kernel),
        "-initrd", str(initramfs),
        "-append", "console=ttyS0 loglevel=4 init=/init",
    ]


def evaluate_serial_log(log: str) -> dict[str, object]:
    if FAIL_MARKER in log:
        lines = [line for line in log.splitlines() if FAIL_MARKER in line]
        raise GateError(f"guest reported failure: {lines[-1]}")
    if PASS_MARKER not in log or "CGROUP_OOM_VICTIM_SIGKILL" not in log:
        raise GateError("missing victim SIGKILL or pass marker")
    m = re.search(r"CGROUP_OOM_EVENTS_OK oom=(\d+) oom_kill=(\d+)", log)
    c = re.search(r"CGROUP_OOM_CURRENT (\d+)", log)
    if not m or int(m.group(1)) < 1 or int(m.group(2)) < 1:
        raise GateError("oom/oom_kill counters were not incremented")
    if not c or int(c.group(1)) >= 4 * 1024 * 1024 or "CGROUP_OOM_SURVIVOR_OK" not in log:
        raise GateError("memory.current was not released or survivor failed")
    return {
        "oom": int(m.group(1)),
        "oom_kill": int(m.group(2)),
        "memory_current_after_exit": int(c.group(1)),
    }


def run_gate(kernel: Path, output: Path, timeout: int) -> dict[str, object]:
    output.mkdir(parents=True, exist_ok=False)
    root = output / "root"
    for sub in ("sys/fs/cgroup", "dev"):
        (root / sub).mkdir(parents=True, exist_ok=True)
    subprocess.run(
        [
            "riscv64-linux-gnu-gcc",
            "-nostdlib", "-static", "-fno-builtin", "-fno-pie", "-no-pie",
            "-O2", "-Wall", "-Wextra", "-Werror", "-Wl,-e,_start",
            str(INIT_SOURCE), "-o", str(root / "init"),
        ],
        check=True,
        timeout=60,
    )
    initramfs = output / "initramfs.cpio"
    names = b"\0".join(
        str(p.relative_to(root)).encode() for p in sorted(root.rglob("*"))
    ) + b"\0"
    with initramfs.open("wb") as stream:
        subprocess.run(
            ["cpio", "--null", "-o", "--format=newc"],
            input=names, cwd=root, stdout=stream, check=True, timeout=30,
        )

    serial = output / "qemu-serial.log"
    qemu_exit = None
    try:
        with serial.open("wb") as stream:
            proc = subprocess.run(
                build_qemu_command(kernel.resolve(strict=True), initramfs),
                stdout=stream, stderr=subprocess.STDOUT, timeout=timeout,
            )
            qemu_exit = proc.returncode
    except subprocess.TimeoutExpired as error:
        raise GateError(f"QEMU timed out after {timeout}s; see {serial}") from error

    log = serial.read_text(errors="replace")
    evidence = evaluate_serial_log(log)
    result: dict[str, object] = {
        "status": "passed",
        "kernel_sha256": hashlib.sha256(kernel.read_bytes()).hexdigest(),
        "qemu_exit": qemu_exit,
        **evidence,
    }
    (output / "result.json").write_text(json.dumps(result, indent=2) + "\n")
    return result


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--kernel",
        type=Path,
        default=REPO_ROOT / "target/osdk/aster-kernel/aster-kernel-osdk-bin.Image",
    )
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--timeout", type=int, default=90)
    args = parser.parse_args(argv)
    if args.timeout <= 0:
        parser.error("--timeout must be positive")

    try:
        result = run_gate(args.kernel.resolve(), args.output_dir.resolve(), args.timeout)
    except (GateError, OSError, subprocess.SubprocessError) as error:
        print(f"cgroup-oom: FAIL: {error}", file=sys.stderr)
        return 1
    print(json.dumps(result, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
