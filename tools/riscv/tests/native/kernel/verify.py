# SPDX-License-Identifier: MPL-2.0
"""Check a native kernel build before handing it to the boot tests."""

import argparse
import json
import re
import struct
from pathlib import Path

BARE_METAL = "riscv64imac-unknown-none-elf/release/"
REQUIRED = {"core", "alloc", "compiler_builtins", "ostd", "aster_core", "asterinas"}
BINARY = "asterinas-osdk-bin"


def check_artifacts(messages, *, rebuild=False):
    if not messages or messages[-1] != {"reason": "build-finished", "success": True}:
        raise ValueError("incomplete Cargo log")
    built = set()
    rebuilt = set()
    macros = set()
    for message in messages:
        if message["reason"] != "compiler-artifact":
            continue
        target = message["target"]
        name = target["name"]
        fresh = message["fresh"]
        if type(fresh) is not bool:
            raise ValueError(f"invalid freshness: {name}")
        if fresh and not rebuild:
            raise ValueError(f"reused artifact: {name}")
        if "proc-macro" in target["kind"]:
            macros.add(name)
        if not any(BARE_METAL in path for path in message["filenames"]):
            continue
        if name == BINARY and not (message["executable"] or "").endswith(
            BARE_METAL + BINARY
        ):
            raise ValueError("missing linked kernel")
        built.add(name)
        if not fresh:
            rebuilt.add(name)
    missing = (REQUIRED | {BINARY}) - built
    if missing or "component_macro" not in macros:
        raise ValueError(
            f"incomplete kernel graph: missing {sorted(missing)}, macros {len(macros)}"
        )
    # The build hostname embeds the source revision in aster-core.
    # Reusing the final binary would only retest a previous generation.
    if rebuild and not {"aster_core", "asterinas", BINARY} <= rebuilt:
        raise ValueError("missing kernel recompilation or link")
    return len(built), len(macros)


def check_image(image, revision):
    if not re.fullmatch("[0-9a-f]{40}", revision):
        raise ValueError("invalid source revision")
    if len(image) <= 64 or image[48:60] != b"RISCV\0\0\0RSC\x05":
        raise ValueError("invalid RISC-V header")
    if struct.unpack_from("<QQ", image, 8) != (0x200000, len(image)):
        raise ValueError("invalid load offset or image extent")
    marker = f"megrez-native-{revision[:9]}"
    if marker.encode() not in image:
        raise ValueError("missing native build marker")
    return marker


def main(root, output, *, rebuild=False):
    version = (root / "rustc-version").read_text().splitlines()
    commit = (root / "compiler-commit").read_text().strip()
    if "host: riscv64gc-unknown-linux-gnu" not in version or (
        f"commit-hash: {commit}" not in version
    ):
        raise ValueError("unexpected compiler host or version")
    with (root / "artifacts.jsonl").open() as log:
        messages = [json.loads(line) for line in log]
    targets, macros = check_artifacts(messages, rebuild=rebuild)
    reused = sum(m["fresh"] for m in messages if m["reason"] == "compiler-artifact")
    marker = check_image(
        (output / "kernel.Image").read_bytes(), (root / "revision").read_text().strip()
    )
    print(f"NATIVE_BUILD_OK targets={targets} macros={macros} marker={marker} reused={reused}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--rebuild", action="store_true")
    args = parser.parse_args()
    main(args.root, args.output, rebuild=args.rebuild)
