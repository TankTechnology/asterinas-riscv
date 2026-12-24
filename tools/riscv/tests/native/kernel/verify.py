# SPDX-License-Identifier: MPL-2.0
"""Check a clean native kernel build before handing it to the boot tests."""

import json
import re
import struct
import sys
from pathlib import Path

BARE_METAL = "riscv64imac-unknown-none-elf/release/"
REQUIRED = {"core", "alloc", "compiler_builtins", "ostd", "aster_core", "asterinas"}
BINARY = "asterinas-osdk-bin"


def check_artifacts(messages):
    if not messages or messages[-1] != {"reason": "build-finished", "success": True}:
        raise ValueError("incomplete Cargo log")
    built = set()
    macros = set()
    for message in messages:
        if message["reason"] != "compiler-artifact":
            continue
        target = message["target"]
        name = target["name"]
        if message["fresh"] is not False:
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
    missing = (REQUIRED | {BINARY}) - built
    if missing or "component_macro" not in macros:
        raise ValueError(
            f"incomplete kernel graph: missing {sorted(missing)}, macros {len(macros)}"
        )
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


def main(root, output):
    version = (root / "rustc-version").read_text().splitlines()
    commit = (root / "compiler-commit").read_text().strip()
    if "host: riscv64gc-unknown-linux-gnu" not in version or (
        f"commit-hash: {commit}" not in version
    ):
        raise ValueError("unexpected compiler host or version")
    with (root / "artifacts.jsonl").open() as log:
        targets, macros = check_artifacts([json.loads(line) for line in log])
    marker = check_image(
        (output / "kernel.Image").read_bytes(), (root / "revision").read_text().strip()
    )
    print(f"NATIVE_BUILD_OK targets={targets} macros={macros} marker={marker}")


if __name__ == "__main__":
    main(Path(sys.argv[1]), Path(sys.argv[2]))
