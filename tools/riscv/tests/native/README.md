# Native component builds on Megrez

Use these tests to separate three questions.
Can the installed compiler run the original tests?
Can a matching RISC-V nightly build procedural macros and their consumers?
Can the board produce libraries for the OSDK bare-metal target?

## Prepare on the build host

Run from the repository root in the persistent development container.
Use a locally available commit and the nightly from that commit.
The Cargo cache must contain its locked dependencies.
Python 3.12 or later, Git, Cargo and coreutils are required.
The example uses a new directory on the mounted workspace.
Preserve successful bundles outside the build tree before cleaning it.

```sh
set -eu
mkdir -p target
out=$(mktemp -d "$PWD/target/native-check.XXXXXXXX")
for suite in base graph decoder metal; do
    python3 tools/riscv/tests/native/prepare.py "$suite" "$out/$suite" --revision HEAD
    tar czf "$out/$suite.tgz" -C "$out/$suite" .
done
sha256sum "$out"/*.tgz
python3 -m unittest tools.riscv.tests.native.test_prepare
```

For a differently owned container bind mount, set
`GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0="$PWD"`
for the export command only after checking the repository path and owner.
Run the exporter from the same revision as the test fixtures.
It takes the Rust components from Git, copies the local test fixtures,
preserves inherited workspace fields and selects the required dependency declarations.
It checks resolved external packages against the source lockfile
and vendors them for the two cases with registry dependencies.
It refuses an existing output directory.
The export deliberately omits the full workspace, kernel build scripts and toolchain override.

## Run on the board

Use a verified idle, healthy board and an ordinary account.
Allow one controller and one workload at a time.
Verify each archive's digest, unpack it in a new private directory on executable tmpfs,
and run the following inside that directory.
Keep the console, command log and exit status outside it.
Use an external time limit and check available memory and space before each run.
The build and testing here are local and offline.

```sh
set -eu
test "$(id -u)" -ne 0
test ! -e target
unset CARGO_TARGET_DIR RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER
export CARGO_HOME="$PWD/.cargo-home" CARGO_NET_OFFLINE=true
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0
timeout 600 bash run
```

| Suite | Required tools | Assertions |
| --- | --- | --- |
| base | Installed Cargo and rustc with edition 2024, rustdoc, cc | Build jhash and sparse-id-alloc and run all their tests, including doctests |
| graph | Same tools and Python 3 | Compare clean builds with one and four jobs, a no-op build, a changed leaf and its restoration |
| decoder | Matching nightly, rustdoc, Cargo, host standard library, cc, find, GNU cpio | Test cpio-decoder and int-to-c-enum including its derive crate, then read a newc archive and verify both names, contents and end of stream |
| metal | Matching nightly and Cargo, cc, ar, Python 3 and target libraries | Build four Release archives for riscv64imac-unknown-none-elf, check every object for ELF64, little-endian RISC-V, relocatable type and soft-float ABI |

For decoder and metal, put the private nightly bin directory first in PATH
and verify `rustc -vV`, `cargo --version` and `rustc --print sysroot`.
The compiler host must be riscv64gc-unknown-linux-gnu on Megrez.
Stage the matching host standard library and, for metal, the bare-metal rust-std component
under the private sysroot's lib/rustlib directory.
Keep the installed system toolchain unchanged.
Do not enable unstable features on a stable compiler to stand in for the pinned nightly.

Require the command to exit successfully and check the expected end marker.
Compare test names, ignored counts and snapshots with a reference run in a separate directory.
The graph case records Cargo JSON messages and expects the two unchanged repository libraries
to stay fresh after a fixture change.
This checks reuse of complete Cargo artifacts with incremental rustc compilation disabled.
The metal case uses the paths reported by Cargo, preserves build.jsonl and copies the
four archives to archives/. Keep archives/deps alongside the libraries.
The pinned nightly otherwise leaves a metadata stub in each Cargo archive.
The metal build asks rustc to embed metadata, then builds consumer.rs using
only the exported dependencies and matching sysroot.
The proc-macro shared libraries must match the machine running rustc.
Do not mix x86-64 and RISC-V compiler hosts when using this bundle.
Save the exported tree, compiler identity, consumer and build log before cleanup.
A library containing only metadata and an empty object can be valid.
This test does not link or boot the full kernel.

The separate cmake fixture needs a private, writable copy of that directory,
CMake, CTest, Ninja, GCC, G++, and readelf.
Use `NATIVE_TOOLS` for a private prefix with bin, lib and share directories.
Run `bash run` in the copy. The test edits only the copy of answer.c.
Check the executable architecture, both CTest runs, the no-op rebuild and the unchanged C++ object.
