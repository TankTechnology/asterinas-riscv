# SPDX-License-Identifier: MPL-2.0
"""Export the exact archives named by Cargo and check the ELF object headers."""

import hashlib
import json
import shutil
import subprocess
from pathlib import Path

expected = {"sparse_id_alloc", "jhash", "int_to_c_enum", "cpio_decoder"}
output = Path("archives")
output.mkdir()
dependencies = output / "deps"
dependencies.mkdir()
records = [json.loads(line) for line in Path("build.jsonl").read_text().splitlines()]
if records[-1] != {"reason": "build-finished", "success": True}:
    raise RuntimeError("build did not finish")
for record in records:
    if record["reason"] != "compiler-artifact":
        continue
    if record["target"]["name"] not in expected:
        # Keep the target dependency closure for standalone rustc consumers.
        for filename in record["filenames"]:
            source = Path(filename)
            if source.suffix == ".so" and "proc-macro" in record["target"]["kind"]:
                shutil.copyfile(source, dependencies / source.name)
            if (
                source.suffix == ".rlib"
                and "riscv64imac-unknown-none-elf" in source.parts
            ):
                shutil.copyfile(source, dependencies / source.name)
        continue
    name = record["target"]["name"]
    (source,) = (Path(f) for f in record["filenames"] if f.endswith(".rlib"))
    if "riscv64imac-unknown-none-elf" not in source.parts or record["fresh"]:
        raise ValueError(source)
    archive = output / f"lib{name}.rlib"
    shutil.copyfile(source, archive)
    members = subprocess.check_output(["ar", "t", archive], text=True).splitlines()
    objects = [o for o in members if o.endswith(".o")]
    if not objects or len(set(objects)) != len(objects):
        raise ValueError(members)
    for member in objects:
        obj = subprocess.check_output(["ar", "p", archive, member])
        if (
            obj[:6] != b"\x7fELF\x02\x01"
            or obj[16:20] != b"\x01\0\xf3\0"
            or obj[48] & 6
        ):
            raise ValueError(member)
    print(
        hashlib.sha256(archive.read_bytes()).hexdigest(),
        archive,
        len(objects),
        "RISC-V ELF64 soft-float",
    )
    expected.remove(name)
if expected:
    raise RuntimeError(expected)
