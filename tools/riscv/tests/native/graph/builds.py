# SPDX-License-Identifier: MPL-2.0
"""Check parallel and incremental native builds of the isolated fixture."""

import json
import subprocess
from pathlib import Path

TARGETS = {"native_limits", "native_lib", "native_cli", "jhash", "sparse_id_alloc"}
UNCHANGED = {"jhash", "sparse_id_alloc"}


def build(label, jobs, fresh, expected):
    target = Path(f"target-{jobs}").absolute()
    result = subprocess.run(
        [
            "cargo",
            "build",
            "--workspace",
            "--frozen",
            f"-j{jobs}",
            "--target-dir",
            target,
            "--message-format=json",
        ],
        check=False,
        capture_output=True,
        text=True,
        timeout=240,
    )
    Path(f"{label}.jsonl").write_text(result.stdout)
    if result.returncode:
        raise RuntimeError(result.stderr + result.stdout)
    records = [json.loads(line) for line in result.stdout.splitlines()]
    if records[-1] != {"reason": "build-finished", "success": True}:
        raise RuntimeError("missing successful Cargo completion")
    artifacts = [r for r in records if r["reason"] == "compiler-artifact"]
    states = {r["target"]["name"]: r["fresh"] for r in artifacts}
    print(label, jobs, json.dumps(states, sort_keys=True), flush=True)
    if len(artifacts) != len(TARGETS) or states != {
        name: name in fresh for name in TARGETS
    }:
        raise RuntimeError("unexpected build set")
    (binary,) = (r["executable"] for r in artifacts if r["executable"])
    if Path(binary) != target / "debug/native_cli":
        raise RuntimeError(binary)
    data = subprocess.check_output([binary], text=True, timeout=8)
    print(label, binary, data.strip(), flush=True)
    if data != f"{expected}\n":
        raise RuntimeError(data)


def main():
    leaf = Path("limits/src/lib.rs")
    original = leaf.read_text()
    if original != "// SPDX-License-Identifier: MPL-2.0\npub const START: u32 = 42;\n":
        raise ValueError("unexpected fixture")
    for jobs in (1, 4):
        Path(f"target-{jobs}").mkdir()
        build(f"clean-{jobs}", jobs, set(), 42)
    build("reuse", 4, TARGETS, 42)
    try:
        leaf.write_text(original.replace("42", "43"))
        build("changed", 4, UNCHANGED, 43)
    finally:
        leaf.write_text(original)
    build("restored", 4, UNCHANGED, 42)


if __name__ == "__main__":
    main()
