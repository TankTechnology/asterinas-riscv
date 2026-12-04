# Code - OSS on the Milk-V Megrez

The board compiled the 28 desktop, bootstrap and preload entry points from
[microsoft/vscode 1.143.0](https://github.com/microsoft/vscode/commit/2d0b7506a36c1d6db9a466440131a8e01eab2289).
The build uses the Debian riscv64 userspace and the upstream project's esbuild version.
The Electron 43.7.3 runtime, native Node modules and built-in extensions come from VSCodium 1.143.17232.
The upstream Electron target is 43.7.7. This recipe builds the English workbench.

## Kernel and acceptance status, December 4, 2026

| Kernel image (SHA-256 prefix) | Result |
|---|---|
| Board default `6142073a` | Native build and CLI pass. The graphical launch exits with Electron's `No usable sandbox!`. |
| Trial `e9febb5a` | On both QEMU and physical Megrez, rust-analyzer activated, Go to Definition moved from line 2 to line 1, the editor saved the file, and the integrated terminal passed one offline Cargo test. |

On the physical display the app ran as UID 1000.
Its renderer used seccomp filter mode, NoNewPrivs and separate user, PID and network namespaces.
The board returned to its default entry by timer. Three SSH connections, Firefox and Debian HTTPS succeeded after reboot.
On a later hardware trial the desktop user launched the installed entry in their normal profile,
edited and saved a file, closed the window, reopened it in a new process,
appended to the existing text and saved again.
A separate mouse click on **Development → Code - OSS** in LXPanel opened another native window.
The two observed window closes took 13.65 s and 13.44 s.
An earlier 12 s close deadline expired after the edit was already saved.
Another boot returned to firmware before reaching the desktop;
its last kernel message was at 9.028 s and the reset cause remains undetermined.
Daily use on the default kernel still requires a stable release with sandbox support.
The [recorded results](../../tools/riscv/apps/code-oss/acceptance-megrez.json) identify the source tree and both kernel images.

The Git branch `release/megrez-code-oss-candidate` names the tested kernel source snapshot
`1bb34ba3aa7570e325aa055f31176e9a875c876a`, based on `583a7e2289`.
To inspect the kernel and its regression tests, use
`git diff 583a7e2289 1bb34ba3aa -- kernel test tools/riscv/nsmatrix`.
The snapshot reconstructs the frozen patch whose SHA-256 is
`3f4419566725f726b8bb8aba27441431de8984b490152e893629f023646f960f`.
The acceptance results describe this specific candidate image.

## Boot diagnosis on December 5

Two additional physical boots used the same trial kernel and initramfs as the
menu trial. Each reached the desktop and responded to the Firefox Marionette
probe. With a host monotonic clock starting at the U-Boot `printenv bootcmd`
command, the desktop marker arrived at 29.221 s with a watchdog message every
three kicks and at 30.010 s with the original quiet settings. These runs
checked boot and recovery. The editor and Cargo results above are from December 4.

The failed run had no per-read host timestamps. The host recorded 49.624 s
from parking U-Boot until it detected the next firmware boot. Aligning each
of two quiet successful boots at the first submitted TCP data message (the
last line of the failed boot) gives estimated remaining intervals of 30.712 s
and 30.576 s. The same board previously reset about 31 s after a deliberate
stop in watchdog feeding. The true silent interval and the reason for the
restart remain unknown. The TCP message occurred on healthy boots as well.

For the next candidate window, the serial bridge accepts `--rx-timing PATH`
to index each received block by host monotonic time, byte offset and length.
Timestamp a complete line at the block containing its final byte. This works
with the ordinary quiet boot settings. The board's default remains `6142073a`.

## Reproduce the application build

Run the following in the ordinary user's board session with Python 3.12 or newer and GNU coreutils.
Use the absolute path to this repository's tools in `recipe`.
The tested board already has the unpacked runtime at `/data/apps/vscodium-1.143.17232`.
For a fresh board, the [upstream riscv64 runtime archive](https://github.com/VSCodium/vscodium/releases/download/1.143.17232/VSCodium-linux-riscv64-1.143.17232.tar.gz)
has SHA-256 `afee6330c093e80477a2495acb33926dd3579014a5e6728ab72f031d8c33ed81`.
Use `--runtime /absolute/path` with the builder for a different unpack location.
Keep the unpacked runtime available after building.

```sh
recipe=/absolute/path/to/tools/riscv/apps/code-oss
workspace=/data/workspaces/code-oss-2d0b7506
mkdir -p "$workspace/npm-tar"
cd "$workspace"
curl -fL https://codeload.github.com/microsoft/vscode/tar.gz/2d0b7506a36c1d6db9a466440131a8e01eab2289 -o source.tar.gz
curl -fL https://registry.npmjs.org/@esbuild/linux-riscv64/-/linux-riscv64-0.27.2.tgz -o npm-tar/linux-riscv64.tgz
curl -fL https://registry.npmjs.org/@vscode/codicons/-/codicons-0.0.46-46.tgz -o npm-tar/codicons.tgz
curl -fL https://registry.npmjs.org/minimist/-/minimist-1.2.8.tgz -o npm-tar/minimist.tgz
nice -n 10 python3 "$recipe/build.py"
install -m 0755 "$recipe/run-code-oss" "$workspace/run-code-oss"
install -d "$HOME/.local/share/applications"
install -m 0644 "$recipe/megrez-code-oss.desktop" "$HOME/.local/share/applications/"
```

A workspace with the four cached inputs can start at the Python command.
The builder checks their SHA-256 digests and places each new build in a separate directory.
It copies runtime dependencies inside the app so Electron can resolve modules and themes relative to the application root.
It publishes `selected-build` once packaging finishes.
The integration check ran riscv64 esbuild under QEMU user-mode on the development host.
All 314 regular files in the original board-built application archive matched byte for byte,
including 29 JavaScript files.
Allow the board's filesystem to finish writing the many small files before rebooting.

## Launch and check Rust editing

The tested Rust profile uses `/data/apps/megrez-rust-1.85.1/bin` for cargo, rustc and rust-analyzer,
and the installed `rust-lang.rust-analyzer` 0.3.2228 extension in
`/data/asterinas-development/users/$(id -u)/vscodium-rust/extensions`.
The application menu entry **Code - OSS** uses the workspace path and runtime icon shown above.
On the provisioned board with the candidate kernel you can also open a project from the graphical session:

```sh
"$workspace/run-code-oss" /path/to/your/project
```

For the automated check, run `"$recipe/check-workbench.sh" "$workspace"` as the same user.
It creates a fresh Rust project and editor profile under the Rust profile's `acceptance.*` directory,
trusts that test directory, and uses the workbench's definition command and integrated terminal.
It prints the session path containing the result, cursor trace and Cargo output.
