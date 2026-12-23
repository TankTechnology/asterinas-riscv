# Completing the Megrez Code - OSS runtime

The source build uses external Node packages from VSCodium 1.143.17232.
The pinned Code - OSS revision also imports three packages missing from that runtime.
The keyboard module uses Node-API and X11.
Agent Host unconditionally imports the JavaScript SDK and API.
The optional Copilot executable has no Linux riscv64 entry in this source lockfile.
The checks below cover offline application startup and shutdown only.

## Prepare an offline overlay

Use Python 3.12 or newer, the pinned source archive from
[inputs.sha256](inputs.sha256), and a local npm tarball cache.
Keep the original basenames from the source archive's root `package-lock.json`.
The required entries are `native-keymap`, `@github/copilot-sdk`,
`@vscode/copilot-api`, `koffi`, `@koromix/koffi-linux-riscv64`,
`vscode-jsonrpc` and the SDK's nested `zod`.
The packager verifies the archive and each tarball and runs no npm lifecycle scripts.

In a RISC-V cross-build container, put Node-API headers and the X11 include
directory under `include/`, and riscv64 `libX11.so.6` and `libxkbfile.so.1`
under `lib/`. Use a fresh output directory per package.
The tested compiler was `riscv64-linux-gnu-g++` from the local
`asterinas/firefox-esr153-trixie-cross:20261202-native` image.

```sh
set -eu
for part in keymap sdk api; do
    python3 "$tools/package_runtime.py" "$part" source.tar.gz npm-tar "$part"
done
```

Install into an inactive build as the ordinary desktop user.
Verify the target directory from the build manifest.
Copy the three new package directories under `resources/app/node_modules`,
preserving their relative paths and the SDK's private dependencies.
Refuse existing packages or symlinked destinations.
Keep hashes of the installed files for rollback.
The packager never writes into a selected build or changes a user profile.

## Verify on the desktop

Launch the desktop entry on a throwaway text file.
Check the window PID, executable and loaded `native-keymap/build/Release/keymapping.node`
in the main process maps.
Type punctuation, save with the keyboard and reopen the file.
Repeat an offline launch and normal close twice.
Check that Agent Host started, the window and all child processes exited,
and the fresh logs contain no missing imports or forced termination.
Use `check-rust.sh` and `check-workbench.sh` for the separate Rust workflow.

## Identify a renderer

Start from an idle X11 desktop with no Code - OSS process for UID 1000.
Resolve the selected build and compare it with the expected local build
manifest and executable hash before running the test.

```sh
workspace=/data/workspaces/code-oss-2d0b7506
build=$(cat "$workspace/selected-build")
timeout 170 python3 -IB tools/riscv/apps/code-oss/check_renderer.py "$build/code-oss"
```

The script opens one disposable profile, file and window. It matches the
visible X11 title and owning executable with the workbench page on a private
debugging pipe. Both snapshots must identify the same single renderer.
A zygote, several renderers or an ambiguous title cannot pass.
Compare the recorded UID, NoNewPrivs, Seccomp and namespace IDs with
[the original acceptance criteria](acceptance-megrez.json).
Require `RENDERER_VERIFIED` and normal process exit.

## Check a two-crate workspace

In the same desktop session, verify the Rust tool directory and the local,
offline rust-analyzer extension as for `check-workbench.sh`.
The following command creates a new test workspace and a dedicated editor
profile. Only the generated project is trusted in that profile.

```sh
sh tools/riscv/apps/code-oss/check-workspace.sh /data/workspaces/code-oss-2d0b7506
```

Inspect the printed evidence directory. The test must navigate from
`cli/src/main.rs` to `lib/src/lib.rs` and observe external atomic saves
in the same active document. The test follows the URI and range
returned by the definition provider and verifies the active selection.
It does not send F12. Separately, it saves a type error at line 2,
checks the diagnostic range and then verifies its removal.
`builds.jsonl` records the Cargo artifacts. Both targets should be fresh only
on the second build. The three executions should print 42, 42 and 43.
`events.jsonl` records navigation, edits, diagnostics and the integrated
terminal test. Check `tests.rc`, `tests.log` and the final `WORKSPACE_OK`.
The build directory is temporary. Save `sources.sha256` outside the board.
After normal recovery, compare the manifest against the saved copy and run
`sha256sum -c ../sources.sha256` from the fixture's `project` directory.
