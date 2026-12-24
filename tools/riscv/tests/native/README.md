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

## Build the full kernel in an Asterinas Debian session

The kernel suite builds the OSDK boot crate, kernel, OSTD, their dependencies,
procedural macros, target core and alloc, and the Image encoder on RISC-V.
It uses a prebuilt RISC-V compiler, a host-prepared OSDK manifest and linker
script, and the Linux vDSO. It does not build rustc, the OSDK CLI, firmware,
the initial RAM disk or the Debian filesystem.

### Export the inputs

Start in the persistent project container with a clean kernel source tree,
the pinned nightly, rust-src, the matching cargo-osdk and the vDSO directory.
Use the same target directory and checkout for both commands.
The exporter archives HEAD. Local kernel edits are excluded.
An existing output directory is rejected.

```sh
set -eu
make kernel TARGET_ARCH=riscv64 SMP=4 FEATURES=riscv_sv39_mode RELEASE=1
stage=$(mktemp -d)
bash tools/riscv/tests/native/kernel/prepare "$stage/kit"
tar czf "$stage/source.tgz" -C "$stage/kit" .
sha256sum "$stage/source.tgz"
```

The offline Cargo cache must cover the main and generated lockfiles.
The component macro runs Cargo metadata against the kernel workspace.
Omitting that workspace, Components.toml, or its dependencies can let a partial
build start and then fail during macro expansion.

Prepare a separate archive of the RISC-V Linux tools. Verify the cargo, rustc
and rust-std archives against the trusted nightly manifest for the pinned date
before extraction. Use the host triple `riscv64gc-unknown-linux-gnu`.
For example, from the directory containing those three verified archives:

```sh
set -eu
host=riscv64gc-unknown-linux-gnu
stage=$(mktemp -d)
mkdir "$stage/toolroot"
for package in cargo rustc rust-std; do
    tar -xJf "$package-nightly-$host.tar.xz" -C "$stage"
done
cd "$stage"
cp -r "rustc-nightly-$host/rustc"/{bin,lib} toolroot/
cp -r "rust-std-nightly-$host/rust-std-$host/lib/." toolroot/lib/
cp "cargo-nightly-$host/cargo/bin/cargo" toolroot/bin/
for name in rust-lld rust-objcopy; do
    test -x "toolroot/lib/rustlib/$host/bin/$name"
done
tar czf tools.tgz toolroot
sha256sum tools.tgz
```

### Compile and verify

Use an unprivileged board account with Bash, GNU binutils, GCC, Python 3
and enough executable temporary storage for the toolchain and a clean build.
Finish file transfers and verify both archive hashes against the host records
before starting the build. Keep the serial log running independently.

```sh
set -eu
umask 077
build=$(mktemp -d /tmp/asterinas-native.XXXXXXXX)
tar xzf tools.tgz -C "$build"
tar xzf source.tgz -C "$build"
cd "$build"
JOBS=2 bash build >build.log 2>&1 || { tail -60 build.log; exit 1; }
set -- output.????????
test "$#" = 1
(cd "$1" && sha256sum -c SHA256SUMS)
python3 -IB verify.py . "$1"
```

Preserve the output directory, build.log, artifacts.jsonl, revision,
compiler-commit, rustc-version and the input hashes outside tmpfs before reboot.
The verifier requires a successful Cargo build with no reused artifacts,
the component procedural macro, target libraries, the linked boot binary,
the matching compiler host and revision, and a valid Image size and build marker.
The marker identifies the source revision. Check the full Image digest separately.

Run the exact saved Image with the matching desktop initramfs on an isolated
QEMU overlay first. For a one-time board trial, verify the recovery entry,
boot files, filesystem checks and RAM transfer before booting. Check the new
boot ID, trial argument, `/proc/version` marker, systemd, desktop, network and
persistent files. Return through the normal shutdown path, recheck both
unmounted filesystems and verify the default entry. These scripts neither
install a kernel nor change the boot selection.

### Repeat a build from a board checkout

Keep a full Git checkout, the kit, and one output directory per build on
persistent storage. Use a trusted kit and local cache owned by the build
account. The cache contains executable host artifacts.
In the kit directory on the build host, record the digests before transfer.

```sh
sha256sum tools.tgz source.tgz >archives.sha256
```

If the native linker tools were packaged separately in `extras.tgz`,
append `sha256sum extras.tgz >>archives.sha256` on that host.
Copy the manifest with the archives and verify it against the host copy.
The following commands assume that `main` and `kit` are sibling directories
on the board and that `/tmp` is an executable tmpfs with at least 3.2 GiB free.
Install Git, GNU tar, zstd and util-linux in addition to the prerequisites above.

```sh
native=main/tools/riscv/tests/native/kernel
bash "$native/iterate" main kit first
bash "$native/cache" first
```

After a normal reboot, edit and test the sources, then commit in `main`.
The checkout must be clean and descend from the exported revision.
Rebuild after confirming that the previous output and its cache are intact.

```sh
native=main/tools/riscv/tests/native/kernel
bash "$native/iterate" main kit second first
bash "$native/cache" second
```

The last argument selects a previous output. Cargo needs the same absolute
build path for cache reuse. The script refuses an occupied path. Omit the
last argument for a cold build in a new directory. Cache snapshots use GNU
tar's pax format to retain subsecond timestamps.
The rebuild check allows fresh dependencies but requires a new build of
`aster_core`, `asterinas` and the linked boot binary. Check `artifacts.jsonl`
for the changed component as well. Use the same compiler, features and kit
for the entire chain. Run the boot checks above for each new image.

The refresh step accepts additions and edits to regular Rust files under `kernel/` and
`ostd/`. It reconstructs the entry point and verifies the linker script
against the OSDK templates. The generated manifest, lockfile, vDSO, Rust
sources and vendored dependencies still come from the seed kit.
For deletions, other file types, dependencies, configuration, or toolchain changes, prepare
a new kit and start with a cold build.

## Paired development with a build host

Use `tools/riscv/rt native-dev` from a clean, trusted main checkout on each
machine. The examples use a local launcher called `aster` for that command.
Run `aster status` and `aster sync` on the host. Sync sends a Git bundle
to the older checkout and fast-forwards it. It never pushes to a remote,
switches branches or resolves divergence. Review incoming commits before
syncing. Save edits and commit on the machine where you made them first.

| Command | On the host | On the board |
| --- | --- | --- |
| `aster test` | Container tests and board tests in parallel | Sparse allocator tests and 768 combinations, EIC7700 display contracts, file and pipe I/O, subprocess and loopback TCP checks |
| `aster build` | Cached RISC-V release build | Request the host build |
| `aster run` | Host build and board tests, followed by isolated QEMU | Request the host pipeline |
| `aster selfhost` | Start the native build on the board | Build from the local kit and save a cache |

For requests initiated on the board, start `aster serve` on the host first.
Use `--once` for a single request. The foreground process polls over the
existing board connection. It accepts only build or run for the exact clean
host revision. It cannot sync or boot hardware. Interrupting the board client
does not cancel an accepted host build. A transport failure or a timeout
requires checking the host logs before retrying.

The board launcher sets `ASTER_BOARD_WORKSPACE` to the private directory
containing `main` and `kit`. Native builds accept `--previous OUTPUT` after
a reboot, subject to the kit restrictions above. The host launcher uses
`ASTER_RESULTS` for artifacts (default `~/aster-results`). Each job has its
own logs and revision file. Only successful jobs write `passed.json`.
Adapters may record non-fatal diagnostics in `warnings.log`. The command
reports the warning on both machines and includes it in the result.

Keep machine-specific paths, SSH identities, addresses and recovery assets
outside Git. Configure three executable adapters under `~/.config/aster-dev`
or `ASTER_CONFIG` on the host.

- `board COMMAND ARG...` runs argv as the ordinary build user at the board
  checkout root with the board environment. Pin the SSH host key, disable
  interactive prompts and preserve binary stdin and stdout for Git bundles.
- `host ACTION DIRECTORY` runs the persistent project container. Run host
  tests for test and run, and write the built `kernel.Image` to DIRECTORY
  for build and run. Use an independent Cargo target directory per machine.
- `qemu DIRECTORY` boots that exact image in an isolated guest, checks the
  application and shutdown markers and verifies the post-boot filesystem.
  Exit nonzero on missing evidence. Physical boot is a separate operation.

The host holds a job lock. Use one editor per checkout during a build.
Do not edit sources until the job finishes. A successful QEMU run does
not qualify a kernel for installation on the board.
