# SPDX-License-Identifier: MPL-2.0
"""Prepare offline Node modules for the pinned Code - OSS build, without npm scripts."""

import argparse
import base64
import hashlib
import json
import shutil
import subprocess
import tarfile
import tempfile
from pathlib import Path


def unpack(lock, name, cache, dest):
    entry = lock["node_modules/" + name]
    archive = cache / Path(entry["resolved"]).name
    digest = base64.b64encode(hashlib.sha512(archive.read_bytes()).digest()).decode()
    if entry["integrity"] != "sha512-" + digest:
        raise ValueError(f"lockfile mismatch for {archive.name}")
    with tempfile.TemporaryDirectory(dir=dest.parent) as folder:
        with tarfile.open(archive) as source:
            for member in source:
                if not member.isdir() and not member.isfile():
                    raise ValueError(member.name)
                source.extract(member, folder, filter="data")
        package = Path(folder) / "package"
        manifest = json.loads((package / "package.json").read_text())
        if (
            manifest["version"] != entry["version"]
            or manifest["name"] != name.split("node_modules/")[-1]
        ):
            raise ValueError(name)
        package.rename(dest)


def prepare(args):
    pins = Path(__file__).with_name("inputs.sha256").read_text().splitlines()
    expected = next(
        line.split()[0] for line in pins if line.split()[1] == "source.tar.gz"
    )
    with args.source.open("rb") as f:
        if hashlib.file_digest(f, "sha256").hexdigest() != expected:
            raise ValueError("source archive does not match inputs.sha256")
    with (
        tarfile.open(args.source) as source,
        source.extractfile(source.next().name + "/package-lock.json") as f,
    ):
        lock = json.load(f)["packages"]
    args.output.mkdir()
    if args.module == "api":
        (args.output / "@vscode").mkdir()
        unpack(
            lock, "@vscode/copilot-api", args.cache, args.output / "@vscode/copilot-api"
        )
        return
    if args.module == "sdk":
        # The JS imports are unconditional. The optional native Copilot runtime
        # has no Linux riscv64 build. Never start it or request a login here.
        (args.output / "@github").mkdir()
        sdk = "@github/copilot-sdk"
        dest = args.output / sdk
        unpack(lock, sdk, args.cache, dest)
        modules = dest / "node_modules"
        modules.mkdir()
        (modules / "@koromix").mkdir()
        for name in ("koffi", "@koromix/koffi-linux-riscv64", "vscode-jsonrpc", "zod"):
            key = sdk + "/node_modules/" + name if name == "zod" else name
            unpack(lock, key, args.cache, modules / name)
        return

    with tempfile.TemporaryDirectory(dir=args.output) as folder:
        src = Path(folder) / "native"
        unpack(lock, "native-keymap", args.cache, src)
        dest = args.output / "native-keymap"
        target = dest / "build/Release/keymapping.node"
        target.parent.mkdir(parents=True)
        for file in (
            "package.json",
            "index.js",
            "License.txt",
            "ThirdPartyNotices.txt",
        ):
            shutil.copyfile(src / file, dest / file)
        # This module only needs Node-API. Avoid a dependency on host V8 headers.
        binding = src / "src/keymapping.cc"
        binding.write_text(
            binding.read_text().replace("#include <node.h>", "#include <node_api.h>")
        )
        subprocess.run(
            [
                args.compiler,
                "-std=c++17",
                "-O2",
                "-fstack-protector-strong",
                "-fPIC",
                "-fvisibility=hidden",
                "-shared",
                "-Wl,-z,relro,-z,now",
                "-DNODE_GYP_MODULE_NAME=keymapping",
                "-DNAPI_VERSION=8",
                "-I" + str(args.headers),
                "-I" + str(src / "src"),
                binding,
                src / "src/string_conversion.cc",
                src / "src/keyboard_x.cc",
                src / "deps/chromium/x/keysym_to_unicode.cc",
                "-L" + str(args.libs),
                "-l:libX11.so.6",
                "-l:libxkbfile.so.1",
                "-o",
                target,
            ],
            check=True,
        )
        elf = target.read_bytes()
        if elf[:6] != b"\x7fELF\x02\x01" or elf[18:20] != b"\xf3\0":
            raise ValueError("expected a 64-bit little-endian RISC-V shared object")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("module", choices=("keymap", "sdk", "api"))
    parser.add_argument(
        "source", type=Path, help="verified source.tar.gz from inputs.sha256"
    )
    parser.add_argument(
        "cache", type=Path, help="offline tarballs named as in the npm lockfile"
    )
    parser.add_argument(
        "output", type=Path, help="new directory for the node_modules overlay"
    )
    parser.add_argument("--headers", type=Path, default=Path("include"))
    parser.add_argument("--libs", type=Path, default=Path("lib"))
    parser.add_argument("--compiler", default="riscv64-linux-gnu-g++")
    prepare(parser.parse_args())
