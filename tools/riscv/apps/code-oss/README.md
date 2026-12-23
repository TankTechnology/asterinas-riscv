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
