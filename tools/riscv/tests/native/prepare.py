# SPDX-License-Identifier: MPL-2.0
"""Export a small, offline Megrez build test from one local Git revision."""

import argparse
import hashlib
import json
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
from pathlib import Path

FIXTURES = Path(__file__).resolve().parent
BASE = ["kernel/libs/jhash", "kernel/libs/sparse-id-alloc"]
DECODER = ["kernel/libs/cpio-decoder", "ostd/libs/int-to-c-enum"]
MEMBERS = {
    "base": BASE,
    "decoder": ["archive-check", *DECODER],
    "graph": ["lib", "cli", "limits", *BASE],
    "metal": [*BASE, *DECODER],
}
DEPENDENCIES = {
    "int-to-c-enum",
    "int-to-c-enum-derive",
    "lending-iterator",
    "proc-macro2",
    "quote",
    "syn",
}


def subset(manifest, members):
    # Preserve workspace inheritance and feature choices without bringing in
    # OSDK, unrelated kernel crates or the repository toolchain override.
    lines = ["[workspace]", 'resolver = "2"', "members = " + json.dumps(members)]
    sections = {
        "[workspace.lints.rust]",
        "[workspace.lints.clippy]",
        "[workspace.package]",
    }
    selected = set()
    section = None
    for line in manifest.splitlines():
        if line.startswith("["):
            section = line
        if section in sections and line and not line.startswith("#"):
            lines.append(line)
        if section == "[workspace.dependencies]" and DECODER[0] in members:
            if line == section:
                lines.append(line)
            elif (key := line.partition("=")[0].strip()) in DEPENDENCIES:
                selected.add(key)
                lines.append(line)
    if DECODER[0] in members and selected != DEPENDENCIES:
        raise ValueError("missing dependency in workspace manifest")
    result = "\n".join(lines) + "\n"
    original = tomllib.loads(manifest)["workspace"]
    reduced = tomllib.loads(result)["workspace"]
    for key in ("resolver", "lints", "package"):
        if original[key] != reduced[key]:
            raise ValueError(f"changed workspace {key}")
    for key in selected:
        if original["dependencies"][key] != reduced["dependencies"][key]:
            raise ValueError(f"changed dependency {key}")
    return result


def external(lock):
    packages = tomllib.loads(lock)["package"]
    return {
        (p["name"], p["version"], p["source"], p.get("checksum"))
        for p in packages
        if "source" in p
    }


def export(revision, case, dest):
    if dest.exists():
        raise FileExistsError(dest)
    packages = [m for m in MEMBERS[case] if m in BASE + DECODER]
    with tempfile.TemporaryDirectory(dir=dest.parent) as temp:
        root = Path(temp)
        with tempfile.TemporaryFile() as archive:
            subprocess.run(
                [
                    "git",
                    "archive",
                    revision,
                    "--",
                    "Cargo.toml",
                    "Cargo.lock",
                    *packages,
                ],
                stdout=archive,
                check=True,
            )
            archive.seek(0)
            with tarfile.open(fileobj=archive) as tar:
                for item in tar:
                    if not item.isfile() and not item.isdir():
                        raise ValueError(item.name)
                    tar.extract(item, root, filter="data")
        files = []
        for package in packages:
            for file in sorted((root / package).rglob("*")):
                if file.is_file():
                    files.append(
                        f"{hashlib.sha256(file.read_bytes()).hexdigest()}  {file.relative_to(root)}\n"
                    )
        (root / "original.sha256").write_text("".join(files))
        manifest = root / "Cargo.toml"
        manifest.write_text(subset(manifest.read_text(), MEMBERS[case]))
        shutil.copytree(
            FIXTURES / case,
            root,
            dirs_exist_ok=True,
            ignore=shutil.ignore_patterns("__pycache__"),
        )
        for template in (FIXTURES / case).rglob("Cargo.toml.in"):
            copied = root / template.relative_to(FIXTURES / case)
            copied.rename(copied.with_suffix(""))
        lock = root / "Cargo.lock"
        pinned = external(lock.read_text())
        subprocess.run(
            ["cargo", "metadata", "--offline", "--format-version=1"],
            cwd=root,
            check=True,
            stdout=subprocess.DEVNULL,
        )
        if external(lock.read_text()) - pinned:
            raise ValueError("dependency is not pinned by the original Cargo.lock")
        if DECODER[0] in packages:
            (root / ".cargo").mkdir()
            with (root / ".cargo/config.toml").open("x") as config:
                subprocess.run(
                    ["cargo", "vendor", "--offline", "--locked", "vendor"],
                    cwd=root,
                    stdout=config,
                    check=True,
                )
        subprocess.run(
            ["sha256sum", "--quiet", "-c", "original.sha256"], cwd=root, check=True
        )
        root.rename(dest)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("case", choices=MEMBERS)
    parser.add_argument("output", type=Path)
    parser.add_argument("--revision", default="HEAD")
    args = parser.parse_args()
    revision = subprocess.check_output(
        [
            "git",
            "rev-parse",
            "--verify",
            "--end-of-options",
            args.revision + "^{commit}",
        ],
        text=True,
    ).strip()
    export(revision, args.case, args.output.absolute())
    print(revision, args.case, args.output)


if __name__ == "__main__":
    main()
