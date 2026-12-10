# SPDX-License-Identifier: MPL-2.0
"""Build the upstream desktop entry points with the pinned native riscv64 esbuild."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import tarfile
import sys
import tempfile

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument(
    "--runtime",
    type=Path,
    default=Path("/data/apps/vscodium-1.143.17232"),
    help="unpacked VSCodium 1.143.17232 riscv64 distribution",
)
runtime = parser.parse_args().runtime.resolve()
board = Path.cwd().resolve()
commit = "2d0b7506a36c1d6db9a466440131a8e01eab2289"
prefix = "vscode-" + commit
if platform.machine() != "riscv64" or os.geteuid() == 0:
    sys.exit("Run as the ordinary desktop user on the RISC-V board.")
subprocess.run(
    ["sha256sum", "-c", Path(__file__).with_name("inputs.sha256")], check=True
)
if (
    shutil.disk_usage("/tmp").free < 900_000_000
    or shutil.disk_usage(board).free < 2_000_000_000
):
    sys.exit("Need 900 MB in /tmp and 2 GB in the build workspace.")
if not (runtime / "codium").is_file():
    sys.exit(f"Missing Electron executable in {runtime}")
scratch_dir = tempfile.TemporaryDirectory(prefix="code-oss-build-", dir="/tmp")
scratch = Path(scratch_dir.name)
print(
    "machine",
    platform.machine(),
    "boot",
    Path("/proc/sys/kernel/random/boot_id").read_text().strip(),
    "scratch",
    scratch,
    flush=True,
)
with tarfile.open(board / "source.tar.gz", "r|gz") as archive:
    for item in archive:
        relative = Path(item.name).relative_to(prefix)
        if relative.parts and (
            relative.parts[0] in ("src", "build")
            or relative.as_posix()
            in ("product.json", "package.json", "LICENSE.txt", ".npmrc")
        ):
            archive.extract(item, scratch, filter="data")
src = scratch / prefix
os.chdir(src)


def extract_file(tar, member, destination):
    with tarfile.open(board / "npm-tar" / (tar + ".tgz")) as f:
        with f.extractfile("package/" + member) as input_file:
            destination.parent.mkdir(parents=True, exist_ok=True)
            with destination.open("wb") as out:
                shutil.copyfileobj(input_file, out)


extract_file(
    "codicons",
    "dist/codicon.ttf",
    src / "src/vs/base/browser/ui/codicons/codicon/codicon.ttf",
)
extract_file("minimist", "index.js", src / "node_modules/minimist/index.js")
extract_file("minimist", "package.json", src / "node_modules/minimist/package.json")
product = json.loads(Path("product.json").read_text())
package = json.loads(Path("package.json").read_text())
product.update(
    version=package["version"], commit=commit, date="2026-12-04T00:00:00.000Z"
)


def inject(filename, marker, value):
    f = Path(filename)
    s = f.read_text()
    assert s.count(marker) == 1
    f.write_text(s.replace(marker, value))


inject(
    "src/vs/platform/product/common/product.ts",
    "/*BUILD->INSERT_PRODUCT_CONFIGURATION*/",
    json.dumps(product)[1:-1],
)
inject(
    "src/vs/workbench/services/extensionManagement/browser/builtinExtensionsScannerService.ts",
    "/*BUILD->INSERT_BUILTIN_EXTENSIONS*/",
    "",
)
index = Path("build/next/index.ts").read_text()


def array(text, key):
    return re.findall(
        r"'([^']+)'", text.split("const " + key + " = [", 1)[1].split("];", 1)[0]
    )


groups = [
    "workerEntryPoints",
    "desktopWorkerEntryPoints",
    "desktopEntryPoints",
    "codeEntryPoints",
]
entries = [e for k in groups for e in array(index, k)]
bootstrap = re.findall(
    r"'([^']+)'",
    Path("build/lib/esbuild.ts")
    .read_text()
    .split("case 'desktop':", 1)[1]
    .split("];", 1)[0],
)
standalone = array(
    Path("build/next/standalone.ts").read_text(), "desktopStandaloneFiles"
)
out = scratch / "out"
out.mkdir(exist_ok=True)
esbuild = scratch / "bin/esbuild"
extract_file("linux-riscv64", "bin/esbuild", esbuild)
esbuild.chmod(0o700)
env = {**os.environ, "GOMAXPROCS": "2"}


def run(args):
    subprocess.run([str(esbuild), *args], env=env, check=True)


run(["--version"])
common = [
    "--target=es2024",
    "--log-level=warning",
    "--log-override:unsupported-require-call=silent",
    "--minify",
    '--tsconfig-raw={"compilerOptions":{"experimentalDecorators":true,"useDefineForClassFields":false}}',
]


def compile_entry(e, flags):
    print("compile", e, flush=True)
    run(["src/" + e + ".ts", "--outfile=" + str(out / (e + ".js")), *common, *flags])


for e in bootstrap:
    flags = [
        "--bundle",
        "--platform=node",
        "--format=esm",
        "--packages=external",
        "--alias:minimist=./node_modules/minimist/index.js",
    ]
    if e == "main":
        flags.append("--external:./mainImpl.js")
    compile_entry(e, flags)
css = {
    "vs/workbench/workbench.desktop.main",
    "vs/code/electron-browser/workbench/workbench",
    "vs/sessions/sessions.desktop.main",
    "vs/sessions/electron-browser/sessions",
}
for e in entries:
    flags = [
        "--bundle",
        "--platform=neutral",
        "--format=esm",
        "--packages=external",
        "--loader:.ttf=file",
        "--loader:.svg=file",
        "--loader:.png=file",
        "--loader:.sh=file",
        "--asset-names=media/[name]",
    ]
    if e not in css:
        flags.append("--external:*.css")
    compile_entry(e, flags)
for e in standalone:
    compile_entry(e[:-3], ["--format=cjs", "--platform=node"])
# Preserve paths for runtime resources described by the upstream desktop recipe.
resources = Path("build/next/resources.ts").read_text()
patterns = array(resources, "commonResourcePatterns") + array(
    resources, "desktopResourcePatterns"
)
for pattern in patterns:
    if "{" in pattern:
        before, rest = pattern.split("{", 1)
        choices, after = rest.split("}", 1)
        expanded = [before + c + after for c in choices.split(",")]
    else:
        expanded = [pattern]
    for pat in expanded:
        for f in Path("src").glob(pat):
            if not f.is_file() or f.name.endswith("-dev.html") or "test" in f.parts:
                continue
            target = out / f.relative_to("src")
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(f, target)
# This English build keeps messages inline and has no numeric message indices.
(out / "nls.messages.json").write_text("[]")
(out / "date").write_text(product["date"])
target = board / "builds" / scratch.name
app = target / "resources/app"
app.mkdir(parents=True)
shutil.copytree(out, app / "out")
shutil.copy2("package.json", app / "package.json")
shutil.copy2("LICENSE.txt", app / "LICENSE.txt")
(app / "product.json").write_text(json.dumps(product, indent=2) + "\n")
for f in runtime.iterdir():
    if f.name in ("bin", "resources", "codium", "chrome-sandbox"):
        continue
    (target / f.name).symlink_to(f)
shutil.copy2(runtime / "codium", target / "code-oss")
for f in (runtime / "resources").iterdir():
    if f.name != "app":
        (target / "resources" / f.name).symlink_to(f)
for name in (
    "node_modules",
    "node_modules.asar",
    "node_modules.asar.unpacked",
    "extensions",
    "resources",
    "policies",
):
    # Chromium and Node resolve dependencies from the real application directory.
    asset = runtime / "resources/app" / name
    if asset.is_dir():
        shutil.copytree(asset, app / name, symlinks=True)
    else:
        shutil.copy2(asset, app / name)
assert (app / "out/vs/code/electron-browser/workbench/workbench.html").is_file()
manifest = {
    "upstream": commit,
    "version": package["version"],
    "machine": platform.machine(),
    "boot": Path("/proc/sys/kernel/random/boot_id").read_text().strip(),
    "esbuild": "0.27.2",
    "runtime": str(runtime),
    "target": str(target),
    "bootstrap": bootstrap,
    "desktop": entries,
    "preload": standalone,
    "compiled": {
        str(f.relative_to(app)): hashlib.sha256(f.read_bytes()).hexdigest()
        for f in (app / "out").rglob("*.js")
    },
}
(target / "build.json").write_text(json.dumps(manifest, indent=2) + "\n")
with tempfile.NamedTemporaryFile(mode="w", dir=board, delete=False) as selection:
    selection.write(str(target) + "\n")
os.replace(selection.name, board / "selected-build")
scratch_dir.cleanup()
print("BOARD_BUILD_PASS", target, flush=True)
