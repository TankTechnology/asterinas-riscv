# RISC-V firmware boot validation

Where files live, and where new ones belong: [LAYOUT.md](LAYOUT.md).
Board network settings that are never committed: [board-addresses.md](../../docs/porting/board-addresses.md).
The tools tree index: [tools/README.md](../README.md).

This directory validates the firmware-to-kernel handoff without modeling a single development board in QEMU.
The same runner describes a machine contract, a boot flow, and the observable milestones expected from the guest.
The registered profiles currently cover QEMU `virt`, SiFive U, Sv39, and the Sv48/Svade/Svadu envelope used by the Megrez integration.

## Megrez single-mainline goal

After the upstream migration, use `main` as the only long-lived development branch.
Track official Asterinas changes through `upstream/main`.
Use annotated Git tags for validated releases and rollback points.
Reserve short-lived integration branches for major migrations.

During this migration, keep integration work on `rebase/upstream-main-megrez`.
Keep the current `main` and the board's default boot entry available for recovery.
Complete the following steps before retiring the integration branch.

1. Compare the candidate with `main`, `develop/megrez`, and `develop/megrez-ltp-desktop-15w`.
   Account for each unique feature with a port, an equivalent implementation, or a documented decision to retire it.
   Check behavior as well as syscall entries, including board drivers, desktop, perf, and eBPF.
2. Run the frozen LTP batches, targeted compatibility probes, and ext2 fault tests in QEMU.
   Resolve the board's storage errors before booting the candidate on Megrez.
   Use a one-time boot with a watchdog and fallback, then verify storage, networking, persistent logs, and desktop use.
   Record the tested commit, image digest, and results.
3. Tag the previous `main` for rollback and integrate the verified changes into `main`.
   Compare the resulting tree with the tested candidate and retest any differences before tagging the release.
   Archive and remove superseded branches only after verifying that no unique work remains.

## Index

Start here: [LAYOUT.md](LAYOUT.md) (where files live) ·
[board-addresses.md](../../docs/porting/board-addresses.md) (network settings) ·
[Unit tests](#unit-tests) · [Dependencies](#dependencies).

| Theme | Sections |
| --- | --- |
| QEMU / U-Boot and display | [reboot writeback](#qemu-reboot-writeback-gate) · [generic `booti`](#generic-u-boot-booti) · [SiFive U](#sifive-u) · [framebuffer boot](#qemu-framebuffer-display-boot) |
| Megrez board | [boot menu](#megrez-selectable-boot-menu) · [bounded desktop](#bounded-megrez-desktop-startup) · [persistent shell](#megrez-persistent-debian-shell) · [debug attempt](#simulation-first-megrez-debug-attempt) · [physical graphics](#current-main-megrez-physical-graphics) · [Firefox daily use](#physical-firefox-daily-use-baseline) · [fast probes](#megrez-fast-kernel-probes) · [boot stability](#megrez-unattended-boot-stability) · [one-command diagnosis](#one-command-megrez-desktop-and-firefox-diagnosis) · [SDHCI evidence](#megrez-sdhci-read-only-evidence) · [framebuffer handoff](#megrez-firmware-framebuffer-handoff) · [root serial console](#opt-in-asterinas-root-serial-console) |
| Kernel regressions | [SMP4 icache](#smp4-cross-hart-instruction-cache-regression) · [IP netns](#ip-socket-network-namespace-regression) · [netlink netns](#netlink-socket-namespace-regression) · [unit tests](#unit-tests) |
| Benchmarks | [LMBench smoke](#basic-lmbench-compatibility-smoke) · [native LMBench](#native-lmbench-make-results) |
| Conformance | [LTP syscall gate](#linux-test-project-syscall-gate) |
| Image and devices | [xHCI keyboard](#pci-xhci-usb-keyboard-gate) · [Debian persistent root](#debian-persistent-root) |
| DRM | [cursor](#virtio-gpu-hardware-cursor-gate) · [GEM](#gem-object-space-gate) · [render node](#render-node-gate) · [virgl](#virgl-capability-gate) |

Sections that report a frozen run keep their date and commit in the text;
they are evidence, not the current status.

The checks are evidence, not hardware emulation.
A passing profile proves the declared CPU, MMU, DTB, U-Boot `booti`, and userspace contracts.
It does not claim that QEMU reproduces unmodeled clocks, resets, cache controllers, or board peripherals.

## QEMU reboot writeback gate

The isolated gate below writes a new file to a scratch ext2 image, calls
`reboot(2)` directly without a userspace `sync(2)`, and reads the file after a
second boot in the same QEMU process. It then checks the disk with `e2fsck -fn`.
The `--watchdog` variant waits for `asterinas.reboot_after=3` instead of calling
`reboot(2)`. A responsive kernel syncs from a worker thread and reboots; if that
work cannot finish, the emergency reboot remains available after a ten-second
grace period.
The output directory must be new; the gate does not touch a board or an installed
root filesystem. This verifies orderly software reboot writeback, not power-loss
durability or SD-card cache behavior.

```bash
tools/docker/run_dev_container.sh -- make kernel TARGET_ARCH=riscv64 SMP=4 FEATURES=riscv_sv39_mode
tools/docker/run_dev_container.sh -- tools/riscv/rt reboot-sync \
  --output-dir target/reboot-sync-gate-$(date +%Y%m%d-%H%M%S)
tools/docker/run_dev_container.sh -- tools/riscv/rt reboot-sync \
  --watchdog --output-dir target/reboot-sync-watchdog-$(date +%Y%m%d-%H%M%S)
```

The output contains `qemu-serial.log`, `e2fsck.log`, `result.json`, and the
scratch image for review.

Two related fault-injection gates run on fresh scratch images in QEMU:

```bash
tools/riscv/rt journal-crash --kernel target/megrez-upstream/osdk/asterinas-osdk-bin.Image   --output-dir target/journal-crash-$(date +%Y%m%d-%H%M%S)
tools/riscv/rt cgroup-oom --kernel target/megrez-upstream/osdk/asterinas-osdk-bin.Image   --output-dir target/cgroup-oom-$(date +%Y%m%d-%H%M%S)
```

`journal-crash` stops a journaled ext4 mount at four JBD2 stages via
`asterinas.ext4_fault_stage` and kills QEMU at each stop marker to simulate
power loss, then checks transaction replay atomicity and offline `e2fsck -fn`.
`cgroup-oom` checks that exceeding cgroup `memory.max` SIGKILLs the over-limit
process with real `oom`/`oom_kill` events while other processes keep allocating.

For a short, clean-exit check of block flush errors, run one selected ext2
case on a fresh QEMU image. `blkdebug` injects one `EIO`; the guest must report
it from `fsync` or `msync(MS_SYNC)` and then shut down normally. These selected
cases do not run the separate directory-fsync cut-point experiment.

```bash
tools/riscv/rt fs-ext2 --case flush-eio \
  --output-dir .local-test/ext2-flush-eio-$(date +%Y%m%d-%H%M%S)
tools/riscv/rt fs-ext2 --case msync-eio \
  --output-dir .local-test/ext2-msync-eio-$(date +%Y%m%d-%H%M%S)
```

## Megrez selectable boot menu

The schema-v3 selector provides RockOS, Asterinas Basic, Probe, and Desktop.
It is qualified as a versioned canary before replacing `/extlinux/asterinas.conf`.
See the [design](../../docs/superpowers/specs/2026-09-12-megrez-selectable-boot-menu-design.md)
and [implementation status](../../docs/superpowers/plans/2026-09-12-megrez-selectable-boot-menu.md).

After promotion, routine startup needs only a reboot/reset and menu selection:

| Entry | Purpose | Recovery policy |
| --- | --- | --- |
| RockOS (default) | Maintenance and network file transfer | Normal RockOS shutdown |
| Basic | BusyBox shell in the small initramfs; no Debian disk required | `sync; reboot -f` |
| Probe | Automatic, non-writing boot check | Requests reboot; 90-second software deadline |
| Desktop | Existing Debian, X and Firefox | Explicit shutdown; no automatic deadline |

On a root image that includes the current `megrez-safe-reboot`, an operator
with the isolated root console can request a planned desktop reboot after the
current-boot desktop-ready marker has disarmed the kernel timer:

```bash
ASTERINAS_SAFE_REBOOT_MANUAL=1 ASTERINAS_SAFE_REBOOT_AFTER=1 \
  ASTERINAS_SAFE_REBOOT_CONSOLE=/dev/ttyS0 \
  /usr/lib/asterinas/megrez-safe-reboot
```

The manual mode refuses a stale marker or an armed watchdog. It stops known
writers, waits for the desktop user to exit, syncs the ext2 root, and requests
the software reboot. The automatic timer still exits without rebooting after
desktop handoff. Older installed root images do not have this manual mode;
update the root image before using the command above.

The menu defaults to RockOS after ten seconds. The board's preceding 30-second
firmware delay is unchanged. No routine build, upload, CRC command, manual DTB
patch, or `booti` sequence is required. A hard-locked kernel still requires a
physical reset; the software timer is not a hardware watchdog. Basic's shell
does not currently provide job control.

Desktop shares the kernel, prepared DTB and Stage1 with Basic/Probe. It mounts
the existing Debian partition and uses a temporary, UID-1000 desktop HOME;
browser profiles and caches do not persist across reboot. Other Debian rootfs
writes remain possible. Qualification checks X, framebuffer and Firefox process
readiness and a visible Firefox window, not webpage rendering, Internet access
or input responsiveness. The installed cold-profile ESR image still takes
minutes to expose its window. The test allows up to 300 seconds after the root
console appears; this is a timeout bound, not a performance target.

### Build profile for desktop performance

Use the existing optimized build for desktop performance qualification:

```bash
tools/docker/run_dev_container.sh --offline -- make kernel \
  TARGET_ARCH=riscv64 SMP=4 FEATURES=riscv_sv39_mode RELEASE=1
```

This is a build-time choice, not an additional step on every boot. Keep the
default `RELEASE=0` for unoptimized debugging when needed; do not use it as the
desktop performance baseline. The installed September 12 menu kernel was built
with `profile = "dev"`. Controlled QEMU measurements show substantial VM and
Firefox executable-loading overhead compared with the same source in release
mode. They do not yet establish full-window startup time on the board.

The subsequent release canary reached a visible Firefox window at menu +70–74 s
in two physical boots and passed a local-page JavaScript/DOM-event check with
a verified framebuffer screenshot.
The same-source dev comparison took approximately 282 s to expose its window.
The installed default kernel is still unchanged.
These offline observations do not qualify Internet browsing, USB input,
or the candidate's network-source parity with the deployed integration kernel.

Retain `target/osdk/aster-kernel/bundle.toml` with each candidate to record its
build profile, alongside the existing artifact hashes. The optimized candidate
must still pass the normal qualification before replacing the installed kernel;
do not overwrite the menu's frozen kernel in place. Reuse the existing Debian
image and Stage1. See the [measurements and short probe](../../docs/porting/evidence/2026-09-12-firefox-release-startup.md).

Maintenance commands below run in the persistent development container. They
are for changing/qualifying a generation, not commands to repeat each boot:

```bash
tools/docker/run_dev_container.sh -- make test_riscv_megrez_boot_menu_unit
tools/docker/run_dev_container.sh -- python3 -m tools.riscv.megrez.board.megrez_boot_menu --help
tools/docker/run_dev_container.sh -- python3 -m tools.riscv.megrez.board.megrez_menu_board --help
```

`megrez_boot_menu prepare-dtb` moves the existing framebuffer/USB fixups to
publication time. `prepare` now rejects a DTB unless those exact framebuffer
geometry and USB-host properties are present, so a Desktop selector cannot be
published with the raw board DTB. It records frozen local artifacts and the exact
vendor configuration. `megrez_menu_board stage --from-uboot` boots RockOS and transfers
only missing artifacts, verifies sizes/SHA-256, then publishes a canary. A
Desktop candidate may use `--root-init=systemd --debug-console=isolated-root`
with persistent HOME, matching the physically tested desktop control mode;
the selector rejects pairing that isolated console with `--volatile-home`.
This only prepares a candidate and does not change the installed menu.

A `cycle --mode basic|probe|desktop|rockos|fallback` records one physical test and
returns to U-Boot. `--check-root` optionally runs read-only `e2fsck -fn` from
RockOS, refusing a mounted Debian filesystem.

`promote --from-uboot --evidence DIRECTORY` requires three successful cycles
each for Basic, Probe, RockOS and fallback, and two for Desktop, all for the
same menu identity. It verifies installed files again, backs up the previous
selector, atomically replaces it, and observes an uninterrupted software reboot
through the persistent menu to RockOS. It never modifies the vendor extlinux
file, uses `saveenv`, or deploys a rootfs image. Cold power-on qualification is
separate and must be recorded from a real operator power cycle.

Supply RockOS credentials through `--password-fd`, or explicitly select
`--factory-login` only for the documented unchanged factory account. The board
must be in the state named by the command; failure does not trigger speculative
serial commands or forced resets. A failed cycle retains its `serial.log` and
`result.json` and does not count toward promotion.

## Bounded Megrez desktop startup

Use the fast desktop workflow for normal development boots. Publishing and
starting are deliberately separate: publish only after the kernel, Stage1,
prepared DTB, or expected root identity changes, then reuse that immutable
generation for daily starts.

```bash
make prepare_riscv_megrez_desktop_boot
make run_riscv_megrez_desktop
```

The defaults select
`target/megrez-desktop-boot/build/plan.json`, the stable FTDI
`/dev/serial/by-id/` path, and a timestamped evidence directory below
`target/megrez-desktop-boot/`. Every variable has a
`MEGREZ_DESKTOP_BOOT_*` override for another plan, serial device, host address,
port, or output directory. An existing output directory is rejected rather
than overwritten.

The plan defaults to a disposable home (`--volatile-home`) for repeatable
bring-up. Set `"persistent_home": true` in the plan to use the provisioned
Debian home, including its wallpaper and launcher settings. This changes the
boot arguments and therefore creates a distinct immutable generation; publish
that generation before starting it. The value must be a JSON boolean, not a
string. Keep the default for isolated tests that must not modify the user's
home.

The guest reaches the host and nothing beyond it, and glibc's resolver only
ever asks port 53, so the guest cannot be given a nameserver directly. A host
bridge carries its queries instead; start it beside the proxy and leave it
running:

```bash
python3 -m tools.riscv.megrez.network.megrez_proxy_bridge --dns
```

It listens on `10.100.19.216:15354` and forwards each query to a resolver that
speaks DNS over TCP. `start` warns, but does not refuse to boot, when nothing
answers there: the guest-side shim leaves `/etc/resolv.conf` alone unless its
tunnel has already answered a query, so a missing bridge costs the guest name
resolution without pointing it at a port nothing answers.

`run_riscv_megrez_desktop` performs only the bounded `start` action. It never
boots RockOS, transfers or installs artifacts, rewrites the root partition, or
runs a browser performance workload. Before `booti`, it verifies the byte count
and CRC32 of the immutable partition-3 kernel, Stage1, and DTB. During boot it
prints each observed phase with host elapsed time. Success requires the debug
console, X11/fbdev/Openbox, a visible UID-1000 Firefox window, and guest-local
watchdog disarm within 300 seconds; a successful guest stays running.

After a failed kernel entry, leave the command running: the armed watchdog
reboots the board and the host requires a fresh OpenSBI, U-Boot, and prompt
epoch within the bounded recovery allowance. Diagnose from the last printed
phase and the retained `serial.log`/`result.json`; do not physically reset an
ordinary failed boot. End a successful session from the debug console with
`sync; reboot -f`, which returns the board to U-Boot for the next start.

## SMP4 cross-hart instruction-cache regression

The formal RISC-V regression job runs with exactly four guest CPUs and sets
`RISCV_ICACHE_REQUIRE_SMP4=1`. The guest test pins its writer to one CPU, warms
and rewrites executable code on each of the other three CPUs for 1024
generations, and rejects any topology other than four available CPUs.

The host validates the complete `qemu.log`, not only its tail. A pass requires
one overall regression terminal marker, one exact four-distinct-CPU icache
marker, no skip, and no panic, unexpected exception, or failed SBI remote
`fence.i` marker anywhere in the transcript:

```bash
make run_kernel AUTO_TEST=regression TARGET_ARCH=riscv64 SMP=4 \
  RISCV_ICACHE_REQUIRE_SMP4=1
```

This QEMU test validates the syscall and cross-hart software protocol. Physical
instruction-cache behavior still requires a result from the exact board binary
and configuration being claimed.

## IP socket network namespace regression

Run the short RISC-V QEMU gate when changing IP interface selection or socket
network namespace behavior:

```sh
make run_kernel AUTO_TEST=ip_socket_netns TARGET_ARCH=riscv64 SMP=4 FEATURES=riscv_sv39_mode RELEASE=1
```

It checks inherited and newly created UDP/TCP sockets after `unshare(CLONE_NEWNET)`,
UDP automatic local-address selection, and TCP/UDP privileged-port binding.
[The red/green QEMU evidence](../../docs/porting/evidence/2026-09-24-ip-socket-netns.md)
records the observed behavior and separate dual-stack checks.

## Netlink socket namespace regression

Run this short RISC-V QEMU gate when changing netlink handling or network
namespace behavior:

```sh
make run_kernel AUTO_TEST=netlink_route_netns TARGET_ARCH=riscv64 SMP=4 FEATURES=riscv_sv39_mode RELEASE=1
```

It checks route link and address dumps from sockets created before and after
`unshare(CLONE_NEWNET)`, reuse of the same route and UEVENT port IDs across
namespaces, and rejection of duplicates within one namespace. It then runs
the existing `netlink_route`, `rtnl_err`, and `uevent_err` regressions.
[The request-namespace evidence](../../docs/porting/evidence/2026-09-24-netlink-route-netns.md)
and [the port-table evidence](../../docs/porting/evidence/2026-09-24-netlink-table-netns.md)
record the red/green runs and current multicast-test limit.

## Unit tests

Run the complete host-side suite in isolated workers before launching QEMU:

```bash
make test_riscv_host HOST_TEST_JOBS=32
```

The runner checks `tools/riscv/tests/expected_host_tests.json` for vanished
tests and unexpected skips. Use `make test_riscv_host_list` to print the exact
collected test IDs.

Run the repository-contract tests before launching QEMU:

```bash
make test_riscv_uboot_booti_unit
```

These tests validate immutable profile definitions, address ranges, generated commands, DTB policy, milestone accounting, result classification, cleanup, and artifact identity checks.

## Basic LMBench compatibility smoke

Build the repository-pinned LMBench package alone in the persistent dev container:

```sh
tools/docker/run_dev_container.sh -- nix-build test/initramfs/nix/default.nix \
  --argstr target riscv64 -A benchmark.lmbench \
  --out-link /root/asterinas/target/lmbench-riscv64
```

Install that package and its runtime closure in the guest.
Nix-built executables use an absolute `/nix/store/...` ELF interpreter;
copying only their `bin/` directory into a Debian guest is insufficient.
Use `nix-store -qR` on the package output to list the required store paths.
The existing benchmark initramfs already includes its Nix dependencies.

Copy `tools/riscv/lmbench_smoke.py` to a guest with Python 3.10 or newer,
then run it inside the guest:

```sh
python3 /path/to/lmbench_smoke.py \
  --bin-dir /nix/store/<lmbench-package>/bin \
  --output /tmp/lmbench-smoke.json
```

This executes 18 short checks: six syscalls, fork/exec/shell, pipe latency,
two-process context switching, signal install/catch, 1 MiB memory read/write/copy,
mmap, and page faults.
It uses `-P 1 -W 0 -N 1`, `ENOUGH=10000`, and a ten-second per-case timeout.
A missing measurement, nonzero exit, or timeout fails the run immediately.
The report retains commands, outputs, binary hashes, durations, and units.
`lat_proc` requires `/tmp/hello`; the runner verifies it with an empty environment
and refuses to replace an existing different file.

The Debian/QEMU smoke result establishes compatibility, not performance parity
with Linux or physical-board performance.
It is separate from the x86-oriented comparative benchmark runner and its
longer sampling settings.
[The first RISC-V run and replay instructions](../../docs/porting/evidence/2026-09-23-lmbench-basic.md)
record all 18 checks passing in 8.417 seconds, excluding VM startup and staging.

## Native LMBench `make results`

The native workflow uses [asterinas/lmbench](https://github.com/asterinas/lmbench)
at the same revision as the existing benchmark package. It runs upstream
`config-run`, `results`, and `lmbench`, retaining their benchmark selection,
sampling loops and raw result format. The native target is **`results`**;
our guest entry also accepts `result` as an alias.

Build a self-contained runtime archive inside the persistent container:

```sh
tools/docker/run_dev_container.sh -- tools/riscv/rt bench-native \
  package --output target/lmbench-native/runtime.tar.gz
```

Before booting a guest with an existing archive, check that it matches the
current packager and carries both declared script adaptations:

```sh
tools/riscv/rt bench-native verify \
  --archive target/lmbench-native/runtime.tar.gz
```

This read-only preflight checks the pinned revision, RISC-V platform, packaged
runner hash, GNUmakefile entry, and adapted scripts. It rejects older archives
before a roughly ten-minute native ALL run. Packaging performs the same check
before writing the checksum file; a changed runner requires rebuilding the
archive. The guest's `make results` command remains the single test trigger.

The archive contains the source, precompiled RISC-V executables, GNU make,
rpcbind, net-tools and their complete Nix runtime closure. Install it once in
a **disposable Debian guest**, with Python 3.10+, grep, awk, sed, tar and useradd.
The guest kernel must expose `/proc/sys/net/ipv4/ip_local_reserved_ports`
and preserve the script pathname in the interpreter's `argv` when running
the Debian `/usr/bin/egrep` wrapper. The latter is fixed by the
[shebang argument change](../../docs/porting/evidence/2026-09-24-shebang-script-argv/README.md).
Keep the archive's `.sha256` file when transferring it and verify before extraction:

```sh
sha256sum -c runtime.tar.gz.sha256
tar xzf runtime.tar.gz -C /
getent passwd rpc >/dev/null || useradd --system --no-create-home \
  --shell /usr/sbin/nologin rpc
. /opt/lmbench/activate
cd /opt/lmbench/src
make results
```

The GNUmakefile invokes the native Makefile with `-o lmbench`, which skips only
its compilation prerequisite. Native scripts still perform configuration and
execute the suite. Two declared script adaptations supply the server addresses
required by this fork and skip the two modern `netstat -i` table headings
before invoking `ifconfig`. The upstream `scripts/version` uses its original
`egrep` command. The native
RISC-V package uses the pinned fork's original `lat_rpc` binary, including its
25 ms total RPC deadline and 2.5 ms UDP retry interval. The original Makefile
and native configuration/results scripts remain intact. Package identities,
original script hashes, the `lat_rpc` hash and every adaptation are recorded
in `asterinas-runtime.json`. Because the RPC retry interval is short, avoid
sending repeated management-console commands while collecting native results;
such commands caused intermittent RPC/UDP timeouts in QEMU diagnostics.
The [current qualification](../../docs/porting/evidence/2026-09-24-native-lmbench-no-egrep/README.md)
records the clean 109/109 QEMU run with these two adaptations and the original
version probe.

The automated configuration selects native **ALL**, one copy, 8 MiB, FASTMEM,
file-system tests enabled, and loopback networking including RPC/HTTP.
ALL means the native driver's selection, not every executable in the repository:
for example `lat_fcntl`, `lat_fifo`, `lat_sem`, `lat_unix_connect`, and `lat_usleep`
are additional standalone benchmarks. It does
not select raw disks or remote machines, and always disables mailing results.
Native repetitions are retained. This is an on-demand suite qualification;
use the separate 18-case smoke for cheap daily checks. The default deadline is
900 seconds; an explicit `LMBENCH_TIMEOUT=600 make results` tightens the bound.
TCG output is not a physical hardware performance score.

Raw native results remain in `results/riscv64-unknown-linux-gnu/`. Each attempt
also creates `asterinas-runs/run-*/` with its configuration, input answers,
stdout/stderr, rpcbind log, raw-result copy and `report.json`. Upstream scripts
can exit zero despite individual failures: our entry additionally audits expected
measurements, table sizes, curves and diagnostic output, returning nonzero for
missing measurements, errors or timeout. A TLB estimate absent under TCG is
reported as missing rather than invented. Failed attempts retain their evidence.
The runner reserves `/tmp/hello` and refuses an existing file or symbolic link;
it reaps its process groups and cleans its own helper on normal exit or interruption.

[Native workflow evidence and remaining gaps](../../docs/porting/evidence/2026-09-23-lmbench-native.md)
record the tested kernel and suite identities.

## Linux Test Project syscall gate

The isolated LTP gate cross-builds the pinned LTP `20260529` syscall suite,
boots it through the guarded U-Boot runner,
and stores its evidence below `target/ltp/`.
It does not reuse `target/qemu-uboot/current`,
so running it cannot replace the prepared desktop boot disk.

Run its host tests with:

```bash
make test_riscv_ltp_unit
```

After building the RISC-V kernel and LTP initramfs,
record a baseline with:

```bash
tools/riscv/rt ltp-run run \
  --kernel target/osdk/aster-kernel-osdk-bin.Image \
  --smp 1 --run-id baseline-m1-smp1 --skip-build --baseline
```

See [the LTP gate operator guide](ltp/README.md)
for the exact containers, strict mode, SMP=4 runs, result schema,
and evidence-provenance rules.

## PCI xHCI USB keyboard gate

The PCI xHCI gate boots QEMU `virt` in Sv39 mode with `smp=4`, one PCI
`qemu-xhci` controller, and one USB HID boot keyboard. It proves the
DT-routed INTx, xHCI, USB enumeration, input-core, and evdev path with an exact
press/release sequence and no VirtIO or i8042 keyboard fallback.

Run its host tests with:

```bash
make test_riscv_xhci_input_unit
```

See [the PCI xHCI keyboard operator guide](xhci/README.md) for the Sv39 build,
private U-Boot disk, bounded QEMU command, evidence schema, verified M1 hashes,
and the physical-board limitations.

## Debian persistent root

The Debian M1 gate validates a signed Trixie `riscv64` ext2 root, hands off
from a minimal stage-1 initramfs into Debian `/bin/bash`, and boots the same
writable root twice to prove persistence. It is an infrastructure gate: four
harts, Sv39, two VirtIO block devices, no network, display, USB, or input.

Run its local contract tests with:

```bash
make test_riscv_debian_rootfs_unit
```

See [the Debian persistent-root operator guide](debian/rootfs/README.md) for
the signed root build, current-main kernel/U-Boot/DTB/stage-1 preparation,
explicit two-boot target, and evidence inspection commands.

## Megrez persistent Debian shell

This workflow freezes separate current kernels for the two MMU contracts:
generic QEMU is built with `FEATURES=riscv_sv39_mode`, while Megrez uses the
default Sv48 build. Never reuse one artifact for the other platform. The
bundle also binds the signed Debian root, Stage1, both four-hart DTBs, and
U-Boot to one clean Git commit.

The physical order is deliberately read-only first: run ` inventory ` before
` install-if-needed `. A matching inventory skips installation. A measured
mismatch may authorize the Asterinas-only installer to write exactly
`/dev/mmcblk0p2`; this workflow must not boot Linux as an installer or runtime.
The short EIC7700X watchdog is forbidden during a full-device hash or install;
the bounded Asterinas reboot timer and fresh U-Boot recovery epoch are used
instead. `gate` performs two boots with one persistence nonce, and `handoff`
is allowed only after that physical result passes.

The physical boot transport is serial YMODEM for the compressed current
kernel and Stage1, plus a read-only, CRC-checked load of
`eic7700-milkv-megrez.dtb` from eMMC partition 1. The board's U-Boot GMAC at
`0x50400000` is not the RJ45 path used by Asterinas, so TFTP is deliberately
not used for inventory, the two-boot gate, or handoff. The network installer
starts only after Asterinas owns its verified RJ45 GMAC.

Use one stable evidence directory:

```bash
RUN="$PWD/target/megrez-debian-shell/$(git rev-parse --short=12 HEAD)"
python3 -m tools.riscv.megrez.image.megrez_debian_shell check "$RUN/plan.json"
sudo -E python3 -m tools.riscv.megrez.image.megrez_debian_shell qemu \
  "$RUN/plan.json" --output "$RUN/qemu"
python3 -m tools.riscv.megrez.image.megrez_debian_shell permit \
  "$RUN/plan.json" --qemu-evidence "$RUN/qemu/qemu-evidence.json" \
  --output "$RUN/permit.json"
sudo -E python3 -m tools.riscv.megrez.image.megrez_debian_shell inventory \
  "$RUN/plan.json" /dev/ttyUSB0 --permit "$RUN/permit.json" \
  --output "$RUN/inventory-before" --yes
sudo -E python3 -m tools.riscv.megrez.image.megrez_debian_shell install-if-needed \
  "$RUN/plan.json" /dev/ttyUSB0 --permit "$RUN/permit.json" \
  --inventory "$RUN/inventory-before/result.json" --output "$RUN/install" --yes
if jq -e '.status == "needs-install"' "$RUN/inventory-before/result.json"; then
  sudo -E python3 -m tools.riscv.megrez.image.megrez_debian_shell inventory \
    "$RUN/plan.json" /dev/ttyUSB0 --permit "$RUN/permit.json" \
    --prior-inventory "$RUN/inventory-before/result.json" \
    --install-result "$RUN/install/result.json" \
    --output "$RUN/inventory-after" --yes
  cp "$RUN/inventory-after/result.json" "$RUN/inventory-current.json"
else
  cp "$RUN/inventory-before/result.json" "$RUN/inventory-current.json"
fi
sudo -E python3 -m tools.riscv.megrez.image.megrez_debian_shell gate \
  "$RUN/plan.json" /dev/ttyUSB0 --permit "$RUN/permit.json" \
  --inventory "$RUN/inventory-current.json" --output "$RUN/physical" \
  --host-interface enp12s0 --yes
sudo -E python3 -m tools.riscv.megrez.image.megrez_debian_shell handoff \
  "$RUN/plan.json" /dev/ttyUSB0 --result "$RUN/physical/result.json" \
  --host-interface enp12s0 --yes
picocom --baud 115200 --flow n --parity n --databits 8 /dev/ttyUSB0
```

This milestone proves a persistent interactive Debian shell. The next scope is
systemd, network, and desktop; none is claimed by this gate.

## VirtIO-GPU hardware cursor gate

The DRM R1 gate boots current-main Asterinas with the generic Sv39, SMP=4
profile and one `virtio-gpu-device`. Its guest performs a 64x64 Cursor2 set,
legacy cursor move, and cursor hide. A pass requires the guest markers and the
QEMU VirtIO cursor traces in the exact order; networking, USB, and input-device
fallbacks are absent.

Run the host contract tests with:

```bash
make test_riscv_drm_cursor_unit
```

Build the dedicated initramfs and a matching Sv39 kernel, then prepare a
private U-Boot disk:

```bash
tools/riscv/drm/build_cursor_gate.sh \
  target/qemu-uboot/drm-cursor/initramfs.cpio.gz
make kernel TARGET_ARCH=riscv64 SMP=4 FEATURES=riscv_sv39_mode

ASTERINAS_RISCV_BOOTI="$PWD/target/osdk/aster-kernel/aster-kernel-osdk-bin.Image" \
ASTERINAS_INITRAMFS="$PWD/target/qemu-uboot/drm-cursor/initramfs.cpio.gz" \
QEMU_UBOOT_PROFILE=generic-sv39-drm-cursor-smp4 \
QEMU_UBOOT_OUT_DIR="$PWD/target/qemu-uboot/drm-cursor/prepared" \
QEMU_UBOOT_BUILD_DIR="$PWD/target/qemu-uboot/cache/u-boot-build" \
tools/riscv/qemu/prepare_qemu_uboot_booti.sh prepare
```

Run the bounded evidence gate:

```bash
make test_riscv_drm_cursor \
  DRM_CURSOR_UBOOT="$PWD/target/qemu-uboot/cache/u-boot-build/u-boot" \
  DRM_CURSOR_BOOT_DISK="$PWD/target/qemu-uboot/drm-cursor/prepared/boot.ext4" \
  DRM_CURSOR_MANIFEST="$PWD/target/qemu-uboot/drm-cursor/prepared/artifacts.json" \
  DRM_CURSOR_GATE_OUTPUT="$PWD/target/qemu-uboot/drm-cursor/evidence"
```

This gate proves the current-main VirtIO transport and DRM cursor ioctl path;
it is not evidence for the Megrez display controller or physical scanout.

## GEM object-space gate

The GEM gate boots the same generic Sv39, SMP=4 profile with one
`virtio-gpu-device` and proves that handles name objects in a single
device-wide space rather than buffers owned by one open file. Its guest
allocates one dumb buffer, flinks it, reopens the name under a second handle,
and requires that handle to map to the same pool offset; it then closes one
handle and requires the other to stay usable, and requires a released handle
and a never-created name to be rejected.

Run the host contract tests with:

```bash
make test_riscv_drm_gem_unit
```

Build the initramfs and prepare a boot disk the same way as the cursor gate,
substituting the `drm-gem` profile:

```bash
tools/riscv/drm/build_gem_gate.sh \
  target/qemu-uboot/drm-gem/initramfs.cpio.gz

ASTERINAS_RISCV_BOOTI="$PWD/target/osdk/aster-kernel-osdk-bin.Image" \
ASTERINAS_INITRAMFS="$PWD/target/qemu-uboot/drm-gem/initramfs.cpio.gz" \
QEMU_UBOOT_PROFILE=generic-sv39-drm-gem-smp4 \
QEMU_UBOOT_OUT_DIR="$PWD/target/qemu-uboot/drm-gem/prepared" \
QEMU_UBOOT_BUILD_DIR="$PWD/target/qemu-uboot/cache/u-boot-build" \
tools/riscv/qemu/prepare_qemu_uboot_booti.sh prepare

make test_riscv_drm_gem \
  DRM_GEM_UBOOT="$PWD/target/qemu-uboot/cache/u-boot-build/u-boot" \
  DRM_GEM_BOOT_DISK="$PWD/target/qemu-uboot/drm-gem/prepared/boot.ext4" \
  DRM_GEM_MANIFEST="$PWD/target/qemu-uboot/drm-gem/prepared/artifacts.json" \
  DRM_GEM_GATE_OUTPUT="$PWD/target/qemu-uboot/drm-gem/evidence"
```

Unlike the cursor gate, this one has no QEMU-side trace to cross-check: GEM
handles are kernel bookkeeping the emulator never observes. Its evidence is the
guest sequence plus the object-identity claims the probe itself makes, and the
probe's own self-test runs on the host so a wrong ioctl number or struct layout
fails before QEMU is involved.

## Render-node gate

The render node gate proves `/dev/dri/renderD128` exists and that it grants the
narrower permission set Linux gives it, rather than being a second name for
`card0`.

Its guest opens the render node and checks both halves of the split. The
permitted half must not be refused — `VERSION` and `GET_CAP` must succeed, and
`GEM_CLOSE` must reach its handler and fail with `EINVAL` on a handle the node
never had, which is itself the evidence that the call was allowed through.
The withheld half must be refused with `EACCES`: `SET_CLIENT_CAP`, `SET_MASTER`,
`DROP_MASTER`, `GEM_FLINK`, `GEM_OPEN`, and every modeset ioctl. These mirror
the entries of Linux's `drm_ioctls[]` that lack `DRM_RENDER_ALLOW`.

The gate then re-runs the withheld set against `card0`, where none of them may
be refused. That control is what makes the result mean anything: without it, a
kernel that refused those ioctls on *every* node would pass.

```bash
make test_riscv_drm_render_node_unit
make test_riscv_drm_render_node \
  DRM_RENDER_NODE_UBOOT="$PWD/target/qemu-uboot/cache/u-boot-build/u-boot" \
  DRM_RENDER_NODE_BOOT_DISK="$PWD/target/qemu-uboot/drm-render-node/prepared/boot.ext4" \
  DRM_RENDER_NODE_MANIFEST="$PWD/target/qemu-uboot/drm-render-node/prepared/artifacts.json" \
  DRM_RENDER_NODE_GATE_OUTPUT="$PWD/target/qemu-uboot/drm-render-node/evidence"
```

`tools/riscv/drm/build_render_node_gate.sh` and the
`generic-sv39-drm-render-node-smp4` profile prepare the boot disk, exactly as
for the two gates above.

## virgl capability gate

The virgl gate proves the driver negotiates the host's 3D feature and reports
it correctly, which is the first thing a 3D client asks: Mesa calls
`VIRTGPU_GETPARAM` and falls back to software rendering when the answer says
there is no 3D.

The guest opens `/dev/dri/renderD128` — where a 3D client belongs, and where the
render-node permission split has to let the queries through — and walks the
same path a client does:

1. three parameters via `VIRTGPU_GETPARAM`: `3D_FEATURES`, `CAPSET_QUERY_FIX`,
   and `SUPPORTED_CAPSET_IDs`, with an unknown parameter required to be refused
   rather than answered with a zero the kernel invented;
2. the capability blob via `VIRTGPU_GET_CAPS`, which must be real: the probe
   fills its buffer with a pattern first, so a returned success that copied
   nothing leaves the probe's own bytes in place and is rejected;
3. a context via `VIRTGPU_CONTEXT_INIT`, which must succeed once and be refused
   with `EEXIST` the second time, matching the one-context-per-file contract.

On a host without 3D the same three steps must be *refused* with `EINVAL`
rather than half-work, so the probe asserts the direction its own report calls
for.

**The device is what decides the answer, so the gate derives its expectation
from the device rather than taking one as configuration.** `drm-virgl` launches
`virtio-gpu-gl-device` with `-display egl-headless,gl=on`; a host GL context is
what makes QEMU offer the virgl feature bit at all. Running the *same boot disk*
with `--device-set drm-gem` launches a plain `virtio-gpu-device` and the same
probe must report no 3D — a control that needs no second kernel build.

```bash
make test_riscv_drm_virgl_param \
  DRM_VIRGL_UBOOT="$PWD/target/qemu-uboot/cache/u-boot-build/u-boot" \
  DRM_VIRGL_BOOT_DISK="$PWD/target/qemu-uboot/drm-virgl/prepared/boot.ext4" \
  DRM_VIRGL_MANIFEST="$PWD/target/qemu-uboot/drm-virgl/prepared/artifacts.json" \
  DRM_VIRGL_GATE_OUTPUT="$PWD/target/qemu-uboot/drm-virgl/evidence"

# the control, against the same boot disk
make test_riscv_drm_virgl_param DRM_VIRGL_DEVICE_SET=drm-gem \
  DRM_VIRGL_GATE_OUTPUT="$PWD/target/qemu-uboot/drm-virgl/evidence-control" \
  DRM_VIRGL_UBOOT=... DRM_VIRGL_BOOT_DISK=... DRM_VIRGL_MANIFEST=...
```

A pass reads `3d=1 capsets=0x2` with a non-empty capability blob, a 3D resource
with both handles, and a verified backing on the GL device (bit 1 is the virgl
capset); and `3d=0 capsets=0x0` with no blob, no resource, and no backing on the
control.

### Recorded timings

Each run reports the microseconds spent in three phases, and the gate records
them in `result.json`:

| phase | what it covers | GL device | control |
|---|---|---|---|
| `caps_context_us` | capability blob + context creation | 19,319 | 3,842 |
| `resource_us` | 3D resource + backing attach + context attach | 160,980 | 2,723 |
| `submit_us` | command stream submission (+ fence) | 17,946 | 1,808 |
| `backing_us` | mmap 4 KiB, write, msync, read back, munmap | 19,021 | — |

Measured 2026-09-18 under QEMU TCG emulation, SMP=4, `-m 2G`.

**These describe the emulator as much as the driver and are recorded, not
thresholded** — no gate holds them to a bound. Two things to read carefully:
the ~10x gap between the GL and control runs is mostly the three extra host
round-trips that only a 3D device answers (each a virtqueue notify plus a
spin-wait for the used entry), and `resource_us` is much the largest because it
is three round-trips where the other phases are one or two. They are a
regression baseline for this path, not a statement about rendering speed.

This gate covers capability negotiation, contexts, 3D resources, and
submission. A client can walk the whole path: read the renderer's description,
open a context against it, create a buffer the host can read, and submit a
command stream.

**A client that asks for a completion fence gets a real descriptor.** Setting
`VIRTGPU_EXECBUF_FENCE_FD_OUT` installs an anonymous `[drm-fence]` file and
returns its fd; the probe polls it and requires `POLLIN` immediately.

There is no wake-up machinery because there is nothing to wake up for. The
submission is synchronous — the driver waits for the host before returning — so
the fence is created in the state a client is waiting to reach. The alternative,
answering `fence_fd = -1`, is what a client would then `poll`, and `poll(-1)` is
`EBADF`: it would not fail, it would wait forever. That was the hang the earlier
fence work diagnosed, and this is the shape that avoids it.

`CONTEXT_INIT` accepts the parameters this driver implements and refuses the
rest rather than accepting and ignoring them: a second ring count is rejected
because submission is single-ring, and a non-zero ring-poll mask is rejected
because polling is not implemented.

## Simulation-first Megrez debug attempt

The Megrez debug workflow binds one immutable Asterinas artifact plan to a
generic Sv39/SMP=4 QEMU fast result before touching the board. The physical
step holds one serial descriptor, verifies the kernel, stage-1 initramfs, and
Megrez DTB already in RAM by exact CRC32, and transfers only cache misses over
XMODEM. It patches the live DTB for the firmware framebuffer and USB host,
runs exactly one `booti`, and waits for the plan's guest marker followed by
the automatic U-Boot recovery prompt.

It never transfers the 1-GiB Debian root image, runs `saveenv`, resets the
board, or boots Linux. A failed or interrupted attempt publishes
`passed:false`; `result.json` is written after the serial and transport
evidence.

```bash
make test_riscv_megrez_debug_board \
  MEGREZ_DEBUG_PLAN="$PWD/target/megrez-debug/debug-plan.json" \
  MEGREZ_DEBUG_DEVICE=/dev/ttyUSB0 \
  MEGREZ_DEBUG_SIMULATION_RESULT="$PWD/target/qemu-uboot/megrez-debug/fast/result.json"
```

The command has one declining timeout, capped at 900 seconds. Its default
is 120 seconds. A desktop plan using `asterinas.reboot_after=600` must use
`--timeout 900`: the Megrez guest clock can advance more slowly than host
monotonic time, so a 660-second host budget can expire before the bounded guest
recovery. Reusing RAM is safe only when U-Boot reports the exact planned
size/address CRC; otherwise the artifact is retransmitted and verified again
before `booti`.

For a diagnostic boot that may hang before Asterinas can arm
`asterinas.reboot_after`, add `--hardware-watchdog`. This is an explicit
pre-boot recovery option, not the desktop default:

```bash
PYTHONPATH="$PWD" python3 -m tools.riscv.megrez.board.megrez_debug board \
  /absolute/path/to/plan.json /dev/ttyUSB0 \
  --simulation-result /absolute/path/to/fast/result.json \
  --output-directory /absolute/path/to/physical-evidence \
  --timeout 120 \
  --hardware-watchdog
```

The option follows the EIC7700X TRM's Synopsys DesignWare watchdog contract at
`0x50800000`. Before touching that block, it reads the system-controller clock
gate at `0x51828200` and active-low reset at `0x51828444`, preserves unrelated
bits, deasserts only WDT0 reset when required, and verifies both values again.
It then verifies component type `0x44570120`, selects maximum `TOP=0xf`
(`TORR[7:4]` is reserved on EIC7700X), kicks with `0x76`, enables
interrupt-then-reset mode, and reads the control registers back. Any
prerequisite, type, or readback mismatch aborts before the kernel starts. It
writes neither storage nor U-Boot environment. A watchdog recovery that occurs
after the first current-guest marker but before the terminal marker is reported
immediately as `guest-reboot-before-terminal`; a bare pre-boot prompt is not
mistaken for current-attempt evidence. The host retains its independent
300-second cap even though the current DT describes a 200 MHz watchdog clock.

## Current-main Megrez physical graphics

This gate is based on `origin/main` commit
`69a7b6e41ca74932f79d917f3638199da573b1e9`. The candidate branch adds the
opt-in debug-root console and physical-interaction witness without importing a
different RISC-V kernel baseline. Record both `git rev-parse origin/main` and
`git rev-parse HEAD` with every run so that the upstream base and candidate
source remain distinguishable.

Before building, require a clean tracked worktree and confirm that the pinned
base is an ancestor. The QEMU and physical results record artifact SHA-256
values; retain this source record beside those results:

```bash
set -euo pipefail
PINNED_MAIN=69a7b6e41ca74932f79d917f3638199da573b1e9
EVIDENCE_ROOT="$PWD/target/current-main-physical-graphics"
SOURCE_RECORD="$EVIDENCE_ROOT/source-identity.txt"
mkdir -p -m 0700 "$EVIDENCE_ROOT"
test ! -e "$SOURCE_RECORD"
test -z "$(git status --porcelain --untracked-files=all)"
test "$(git rev-parse origin/main)" = "$PINNED_MAIN"
git merge-base --is-ancestor "$PINNED_MAIN" HEAD
SOURCE_TMP=$(mktemp "$EVIDENCE_ROOT/.source-identity.XXXXXX")
trap 'rm -f -- "$SOURCE_TMP"' EXIT
{
  printf 'origin_main=%s\n' "$(git rev-parse origin/main)"
  printf 'candidate_head=%s\n' "$(git rev-parse HEAD)"
  printf 'tracked_and_untracked_clean=true\n'
} >"$SOURCE_TMP"
chmod 0600 "$SOURCE_TMP"
mv -- "$SOURCE_TMP" "$SOURCE_RECORD"
trap - EXIT
```

The QEMU run binds the source-built current-main `--kernel` to seven immutable
supporting inputs: `--uboot`, `--dtb`, `--stage1-initramfs`, `--root-image`,
`--root-manifest`, `--packages-lock`, and `--package-checksums`. Use one set of
these exact paths for the debug-console, browser-web, and interaction gates;
do not rebuild or replace an input between runs.

```bash
make test_riscv_physical_graphics_unit

QEMU_INPUTS=(
  "DEBIAN_KERNEL=$PWD/target/osdk/aster-kernel-osdk-bin.Image"
  "DEBIAN_UBOOT=$PWD/target/qemu-uboot/cache/u-boot-build/u-boot"
  "DEBIAN_DTB=$PWD/target/qemu-uboot/current/qemu-virt.dtb"
  "DEBIAN_STAGE1_INITRAMFS=$PWD/target/debian-riscv/stage1/initramfs.cpio"
  "DEBIAN_ROOT_IMAGE=$PWD/target/debian-riscv/browser-web/rootfs/debian-root.ext2"
  "DEBIAN_ROOT_MANIFEST=$PWD/target/debian-riscv/browser-web/rootfs/rootfs-manifest.json"
  "DEBIAN_PACKAGES_LOCK=$PWD/target/debian-riscv/browser-web/rootfs/packages.lock"
  "DEBIAN_PACKAGE_CHECKSUMS=$PWD/target/debian-riscv/browser-web/rootfs/source-metadata/package-checksums"
)
make test_riscv_debian_debug_console_qemu_gate "${QEMU_INPUTS[@]}" \
  DEBIAN_DEBUG_CONSOLE_QEMU_GATE_OUTPUT="$PWD/target/current-main-physical-graphics/qemu-debug-console"
make test_riscv_debian_browser_web_qemu_gate "${QEMU_INPUTS[@]}" \
  DEBIAN_BROWSER_WEB_QEMU_GATE_OUTPUT="$PWD/target/current-main-physical-graphics/qemu-browser-web"
make test_riscv_physical_graphics_qemu_gate "${QEMU_INPUTS[@]}" \
  RISCV_PHYSICAL_GRAPHICS_QEMU_GATE_OUTPUT="$PWD/target/current-main-physical-graphics/qemu-interaction"
```

The QEMU adapter injects keys through HMP and absolute pointer events through
a private QMP socket into the VirtIO keyboard and tablet.
HMP relative mouse moves cannot drive the tablet.
It validates three nonce-bound browser cycles and captures pixels, but its
result always records `"physical":false`: QEMU cannot satisfy the physical
result or prove the Megrez display scanout and real USB xHCI/HID paths.

The interaction adapter enters the Stage1 `isolated-root` console first. Fixed
boot parameters mask competing evidence/network and getty units, while Stage1
provides the volatile browser home. The host completes the low-load
kernel/rootfs probe before issuing one bounded Firefox start request. That
administrator-only request uses systemd's
`ignore-dependencies` job mode because the production browser unit requires
the online evidence service that this local interaction gate intentionally
masks.  The desktop and timeline prerequisites are enqueued explicitly, and
the browser script's own `wait-x` check remains the display-readiness barrier.
All subsequent preflight, browser-start, interaction-cycle, and final-state
requests call the fixed-action Stage1 `physical-graphics-control` helper. Each
request is below 128 bytes; the helper accepts only validated numeric and
nonce arguments and preserves the existing result markers. At the configured
10 ms per serial byte, this removes about 45 seconds of command transmission
from one interaction cycle compared with the former inline shell programs.
Python probes use an ephemeral `/run` bytecode-cache prefix, so repeated
cycles reuse memory-backed bytecode and do not mutate the installed ext2
cache.
This ordering and transport boundary avoid both multi-kilobyte serial commands
and the start-stop-restart race that let Firefox starve the diagnostic shell.
The measured per-cycle UART request time fell from about 48.2 seconds to 2.92
seconds, while an incremental menu update transfers only Stage1 and the menu
in about 55 seconds. The persistent offline development container reuses the
cross toolchain and Cargo/Rustup/Nix caches; neither operation rebuilds the
root image or downloads dependencies.

Never infer keyboard and pointer roles from `/dev/input/eventN`. The two
physical xHCI controllers initialize concurrently: retained runs on the same
board observed both keyboard=`event1`, pointer=`event0` and the reverse. The
rootfs device-access helper matches the Linux input bus, name, and physical
path, creates `/run/asterinas-input/keyboard` and
`/run/asterinas-input/pointer`, and only then allows Xorg to start. Missing or
duplicate identities fail closed. It reads the `EVIOCGID`, `EVIOCGNAME`, and
`EVIOCGPHYS` ioctls implemented by Asterinas instead of assuming Linux sysfs
identity files exist. When an older partition-2 root is reused,
the Stage1 control helper derives the same identities and supplies a transient
Xorg provider configuration under `/run`; it does not rewrite partition 2.
Readiness is accepted only when Xorg has both resolved evdev nodes open. The
interaction page is likewise carried by Stage1, preventing its DOM evidence
schema from drifting from the Stage1 gate.
The Stage1 initramfs must come from the same source revision so that the
`isolated-root` debug-console mode is available; an older cached Stage1 is
rejected instead of silently falling back to the normal desktop boot.

Browser evidence also publishes
`browser-performance-provenance.json`, which binds the observed display
provider, framebuffer geometry, Xorg package versions, and Firefox JIT-overlay
selection to the exact rootfs manifest. Completed physical interaction cycles
carry trusted-input-to-frame samples plus nearest-rank p50/p95 values. Keep the
same page and evidence schema when comparing the current `fbdev` provider with
a future `drm` provider; the desktop session selects a provider-specific Xorg
configuration through `ASTERINAS_DISPLAY_PROVIDER`. This integration adds the
selection and evidence boundary only and intentionally does not modify DRM
code.

The physical guest keeps its fixed 900-second safety reboot. The gate defaults
to three cycles for release-grade repeatability, but accepts `--cycles 1` for
one information-rich experimental interaction. Graphical setup, the requested
cycles, display evidence, and final verification share that lifetime, with 30
seconds reserved before reboot.
Per-phase timeout settings are upper bounds, not extensions of the board's
remaining lifetime; an exhausted budget fails closed and proceeds to recovery.

The real run consumes a schema-2 `debian-browser` debug plan. Its canonical
order is `kernel`, `initramfs`, `qemu_dtb`, `megrez_dtb`, `u_boot`,
`root_image`, `root_manifest`, `packages_lock`, `package_checksums`, and
`in_release`; the prepare target recomputes every size, SHA-256, and CRC32.
The plan's `megrez_dtb` must already pass `megrez_boot_menu prepare-dtb`.
The gate verifies that immutable file on the host, checks its MMC CRC, and
boots it directly; it no longer repeats framebuffer and USB `fdt set`
commands at every experiment.
Use a stable `/dev/serial/by-id/...` path. The release-grade mode asks an HDMI
capture program to atomically create or replace the `--hdmi-capture` file only
after the gate asks for the cyan final-cycle image. First validate every plan
artifact and print the exact command, without opening the serial device or
changing U-Boot state:

```bash
make prepare_riscv_megrez_physical_graphics \
  MEGREZ_PHYSICAL_GRAPHICS_PLAN="$PWD/target/megrez-debug/debug-plan.json" \
  MEGREZ_PHYSICAL_GRAPHICS_DEVICE=/dev/serial/by-id/usb-REPLACE_ME \
  MEGREZ_PHYSICAL_GRAPHICS_HDMI_CAPTURE="$PWD/target/current-main-physical-graphics/physical/operator-hdmi.png" \
  MEGREZ_PHYSICAL_GRAPHICS_OUTPUT="$PWD/target/current-main-physical-graphics/physical/evidence"
```

Run the command printed by that target. For each of the three 180-second
interaction windows, type the displayed random 16-hex-digit nonce on the
physical USB keyboard, then move the physical USB mouse and click the amber
button. The guest is booted with `asterinas.reboot_after=1140`; the host uses a
1170-second recovery wait so it can retain the final HDMI image and still
observe the fresh U-Boot prompt. The printed command makes every deadline
explicit: opening the serial link is bounded at 60 seconds, artifact
preparation at 300 seconds, graphical readiness at 300 seconds, each cycle at
180 seconds, a measured non-JIT Marionette setup at 540 seconds, and the
post-cycle HDMI update at 60 seconds. These are caps, not reserved waiting
periods; respond to each prompt immediately. The capture
must be a complete 1-byte-to-64-MiB PNG or JPEG that remains unchanged for at
least 0.5 seconds. A missing input record, DOM transition,
screenshot, HDMI update, recovery prompt, or any panic/xHCI/framebuffer fatal
marker produces `passed:false` while retaining the diagnostic evidence.

The external-HDMI path also needs host `ffmpeg` and `ffprobe`. It decodes the
final Firefox screenshot and HDMI capture, requires both to be 1920 × 1080,
checks that the Firefox image contains the cyan test page, and compares a
96 × 54 pixel sample. At least 95% of sampled pixels must agree within 32 per
channel and mean absolute channel error must be at most 12. A fresh image of
the wrong display now fails the gate; passing comparison metrics are retained
as `hdmi-pixel-check.json`. These conservative thresholds need validation
against the actual capture device before release qualification. Browser frame
callbacks still do not measure physical input-to-visible-frame latency.

When external capture hardware is unavailable during experimental development,
select the explicitly weaker `operator-attested` mode. It preserves real USB
evdev input, trusted Firefox DOM state, the serial guest PNG, final Firefox PID
and restart checks, and recovery, but it does not claim that an HDMI image was
captured. Existing versioned MMC files can be selected so this path performs no
artifact transfer or image rebuild:

```bash
make prepare_riscv_megrez_physical_graphics \
  MEGREZ_PHYSICAL_GRAPHICS_PLAN="$PWD/target/current-main-physical-graphics/physical/plan-firefox-77d7e42c.json" \
  MEGREZ_PHYSICAL_GRAPHICS_DEVICE=/dev/serial/by-id/usb-REPLACE_ME \
  MEGREZ_PHYSICAL_GRAPHICS_DISPLAY=operator-attested \
  MEGREZ_PHYSICAL_GRAPHICS_CYCLES=1 \
  MEGREZ_PHYSICAL_GRAPHICS_MMC_KERNEL=asterinas-77d7e42c-220572e8.Image \
  MEGREZ_PHYSICAL_GRAPHICS_MMC_INITRAMFS=asterinas-78c4a36c-f4d9b349-stage1.cpio \
  MEGREZ_PHYSICAL_GRAPHICS_MMC_DTB=dtbs/linux-image-6.6.87-win2030/eswin/eic7700-milkv-megrez.dtb \
  MEGREZ_PHYSICAL_GRAPHICS_OUTPUT="$PWD/target/current-main-physical-graphics/physical/operator-attested-evidence"
```

After the single keyboard/mouse cycle reaches cyan PASS, visually inspect the
physical monitor and enter exactly the printed nonce-bound line,
`confirm-cyan-pass <suffix>`. A successful one-cycle result
proves one complete interaction path. Such a result does not prove three-cycle repeatability.
The evidence is published as `operator-display-attestation.json`, with `hdmi: null`; no file is
presented as an HDMI capture.

## Physical Firefox daily-use baseline

The daily-use baseline is a closed, three-run experiment. Build the current
Sv39/SMP=4 kernel in the persistent project container, then build Stage1 twice
with the pinned offline rootfs image. The two Stage1 hashes must match before a
board run is admitted:

```bash
tools/docker/run_dev_container.sh --workspace "$PWD" -- \
  make kernel TARGET_ARCH=riscv64 SMP=4 FEATURES=riscv_sv39_mode
mkdir -p target/firefox-daily-use-physical/stage1-a \
  target/firefox-daily-use-physical/stage1-b
for copy in a b; do
  tools/docker/run_dev_container.sh \
    --image asterinas/asterinas:0.18.0-20260702-riscv-rootfs --offline -- \
    tools/riscv/debian/rootfs/build_stage1.sh \
    "target/firefox-daily-use-physical/stage1-${copy}/initramfs.cpio"
done
sha256sum target/firefox-daily-use-physical/stage1-{a,b}/initramfs.cpio
```

Create and check `target/firefox-daily-use-physical/plan.json` as described by
the Megrez debug-plan workflow. Before touching serial or U-Boot, validate the
frozen plan, all artifact hashes, the stable serial path, fixture addresses,
and a new output directory. This prepare command performs validation only and
prints the exact real command; it does not open the serial device:

```bash
make prepare_riscv_megrez_firefox_daily_use \
  MEGREZ_FIREFOX_DAILY_USE_PLAN="$PWD/target/firefox-daily-use-physical/plan.json" \
  MEGREZ_FIREFOX_DAILY_USE_DEVICE=/dev/serial/by-id/usb-FTDI_FT232R_USB_UART_AL02XYO2-if00-port0 \
  MEGREZ_FIREFOX_DAILY_USE_OUTPUT="$PWD/target/firefox-daily-use-physical/run-a1" \
  MEGREZ_FIREFOX_DAILY_USE_FIXTURE_BIND=10.100.19.216 \
  MEGREZ_FIREFOX_DAILY_USE_BOARD_PEER=10.100.19.200
```

Preflight the dedicated host Ethernet address and board peer before the first
run. The fixture is fixed at `10.100.19.216:17894`, the board peer is
`10.100.19.200`, and the serial link must resolve through the stable by-id path:

```bash
ip address show | grep -F 10.100.19.216
ping -c 1 -W 2 10.100.19.200
test -e /dev/serial/by-id/usb-FTDI_FT232R_USB_UART_AL02XYO2-if00-port0
```

Run exactly one profile per boot. These are three distinct one-shot commands;
do not reuse an output directory or combine profiles in one guest lifetime:

```bash
python3 -m tools.riscv.megrez.desktop.megrez_firefox_daily_use \
  /dev/serial/by-id/usb-FTDI_FT232R_USB_UART_AL02XYO2-if00-port0 \
  --plan target/firefox-daily-use-physical/plan.json \
  --output-directory target/firefox-daily-use-physical/run-a1 \
  --fixture-bind 10.100.19.216 --fixture-port 17894 --board-peer 10.100.19.200
python3 -m tools.riscv.megrez.desktop.megrez_firefox_daily_use \
  /dev/serial/by-id/usb-FTDI_FT232R_USB_UART_AL02XYO2-if00-port0 \
  --plan target/firefox-daily-use-physical/plan.json \
  --output-directory target/firefox-daily-use-physical/run-a2 \
  --fixture-bind 10.100.19.216 --fixture-port 17894 --board-peer 10.100.19.200
python3 -m tools.riscv.megrez.desktop.megrez_firefox_daily_use \
  /dev/serial/by-id/usb-FTDI_FT232R_USB_UART_AL02XYO2-if00-port0 \
  --plan target/firefox-daily-use-physical/plan.json \
  --output-directory target/firefox-daily-use-physical/run-a3 \
  --fixture-bind 10.100.19.216 --fixture-port 17894 --board-peer 10.100.19.200
```

Each command must observe the fresh U-Boot prompt after the safety reboot; a
missing recovery prompt makes that run unqualified. Generate the report only
from three distinct `qualified` run directories with identical immutable
deployment identity. The reporter validates every private manifest and never
repairs evidence:

```bash
python3 -m tools.riscv.megrez.desktop.megrez_firefox_daily_use_report \
  target/firefox-daily-use-physical/run-a1 \
  target/firefox-daily-use-physical/run-a2 \
  target/firefox-daily-use-physical/run-a3 \
  --json-output target/firefox-daily-use-physical/baseline-report.json \
  --markdown-output target/firefox-daily-use-physical/baseline-report.md
```

## Megrez fast kernel probes

Use the fast probe path for routine kernel work that does not need Debian,
systemd, Firefox, network access, or partition 2.
For a lightweight simulation on both the developer host and the running RockOS,
use one kernel/Stage1 pair with the dual-host QEMU gate:

```bash
make test_riscv_dual_host_probe ROCKOS_SSH=debian@10.100.19.200
```

The developer run uses the already-running persistent Docker container's
RISC-V QEMU; RockOS uses its installed QEMU in TCG mode.
On the tested artifact pair, the developer probe took 6–8 seconds and
RockOS TCG about 140–190 seconds; without KVM, do not treat the board run as a
low-latency substitute for the developer gate.
The command copies only a kernel Image and small Stage1 archive into a
hash-named RockOS `/tmp/asterinas-qemu-probe/` cache.
Before either guest starts, it copies the pair into a unique, read-only local
snapshot and checks that both copies still match the source hashes. This keeps
the Docker and SCP opens tied to the same verified bytes even if build outputs
are replaced during the run.
After the first copy, the full size and SHA-256 are checked on every run;
unchanged bytes are not transferred again.
Both guests are diskless and networkless, run `boot,syscall213`, and have a
bounded reboot/exit deadline.
Independent serial logs and JSON results are written under
`target-ubuntu/dual-host-qemu-probe/runs/` with `physical:false`.
QEMU `virt` does not exercise the real Megrez DTB, MMC, HDMI, USB, or Firefox.
It is a lightweight kernel regression gate, not a replacement for the physical test.

If the pair has not been built yet, prepare it once in the cached project
containers (the RISC-V rootfs-builder image supplies the cross libc headers):

```bash
tools/docker/run_dev_container.sh --offline -- make kernel \
  TARGET_ARCH=riscv64 SMP=4 FEATURES=riscv_sv39_mode
tools/docker/run_dev_container.sh \
  --image asterinas/asterinas:0.18.0-20260702-riscv-rootfs --offline -- \
  tools/riscv/debian/rootfs/build_stage1.sh \
  target/dual-host-qemu-probe/artifacts/initramfs.cpio
```

Set `DUAL_HOST_PROBE_KERNEL` and `DUAL_HOST_PROBE_INITRAMFS` on the `make`
command when comparing another prebuilt pair.
The dual-host gate never changes RockOS boot configuration or partitions,
and does not need `/dev/kvm`.

Build and deploy a versioned kernel, Stage1 initramfs, and DTB only when their
identity changes, then select them once with `configure`.
Routine runs use only the immutable bundle and the files already on MMC
partition 1:

```bash
python3 -m tools.riscv.megrez.board.megrez_probe boot syscall213
```

The default bundle is `target/megrez-probe/current.json`; private evidence is
written below `target/megrez-probe/latest` by default.
The guest has one 90-second timer, recovery is independently bounded, and the
host sends one newline after the new U-Boot banner to stop its autoboot
countdown before requiring the prompt.
The normal probe registry is fixed and read-only.
A bounded shell is available only when explicitly requested for a physical
diagnostic run.

Run the host and Stage1 regression tests in the persistent container:

```bash
tools/docker/run_dev_container.sh -- make test_riscv_megrez_probe_unit
```

The same lifecycle has two QEMU gates: one executes `boot syscall213`, and one
sends no request so the Stage1 kernel timer must reboot the guest. Override the
three artifact variables only when testing a non-default build:

```bash
tools/docker/run_dev_container.sh -- make test_riscv_megrez_probe_qemu \
  MEGREZ_PROBE_BUNDLE=target/megrez-probe/current.json \
  MEGREZ_PROBE_KERNEL=target/osdk/aster-kernel-osdk-bin.Image \
  MEGREZ_PROBE_INITRAMFS=target/megrez-probe/build/initramfs.cpio
```

Deployment is a separate maintenance operation.  Every kernel, Stage1, and
DTB basename must contain the first 12 hexadecimal digits of that artifact's
SHA-256.  The extlinux label contains the first 12 digits of the plan SHA-256.
Keep the generated configuration at
`<staged-directory>/extlinux/asterinas.conf` and validate the complete staged
tree before opening the serial port.

Render that configuration atomically from the frozen plan and the three
partition-relative paths:

```bash
python3 -m tools.riscv.megrez.board.megrez_boot_manifest render \
  --plan "$PWD/target/megrez-debug/current/plan.json" \
  --mmc-kernel /asterinas-KERNEL_SHA12.booti \
  --mmc-initramfs /stage1-INITRAMFS_SHA12.cpio \
  --mmc-dtb /dtb/megrez-DTB_SHA12.dtb \
  --output "$PWD/target/megrez-boot-manifest/current/extlinux/asterinas.conf"
```

With that directory already served read-only on the private board network,
publish it once through RockOS:

```bash
python3 -m tools.riscv.megrez.board.megrez_rockos_attestation publish \
  /dev/serial/by-id/usb-FTDI_FT232R_USB_UART-REPLACE-if00-port0 \
  --plan "$PWD/target/megrez-debug/current/plan.json" \
  --extlinux-config "$PWD/target/megrez-boot-manifest/current/extlinux/asterinas.conf" \
  --staged-directory "$PWD/target/megrez-boot-manifest/current" \
  --base-url http://10.100.19.216:18081/current \
  --output-directory "$PWD/target/current-main-physical-graphics/physical/publication"
```

The command checks that `/boot` is `/dev/mmcblk1p1`, verifies or installs only
new immutable artifact names, and replaces `/boot/extlinux/asterinas.conf`
atomically last.  A failure leaves the previous configuration in place and
still attempts a normal reboot to U-Boot.  It never accesses partition 2.
The serial driver enters one password-authenticated root shell before
transaction logging starts; `/boot` mutations then use non-interactive
`sudo -n`, and recovery uses that root shell directly.  Do not replace this
with ordinary-user writes or sudo timestamp caching: `MEGREZ-ROCKOS-PUBLISH-001`
covered two fail-closed attempts, first when `install` returned
`Permission denied` on `/boot/asterinas-*.booti`, then when this RockOS image
discarded the `sudo -v` ticket before `sudo -n install`.  The transaction latch
skipped every remaining mutation and recovered to U-Boot both times.  Unit
tests now require the root-shell boundary, privileged non-interactive writes,
and the 1024-byte serial command bound.

After the RockOS receipt succeeds, select exactly those persistent bytes once:

```bash
python3 -m tools.riscv.megrez.board.megrez_probe configure \
  --plan "$PWD/target/megrez-debug/current/plan.json" \
  --device /dev/serial/by-id/usb-FTDI_FT232R_USB_UART-REPLACE-if00-port0 \
  --mmc-kernel asterinas-KERNEL_SHA12.booti \
  --mmc-initramfs stage1-INITRAMFS_SHA12.cpio \
  --mmc-dtb dtb/megrez-DTB_SHA12.dtb \
  --extlinux-config "$PWD/target/megrez-boot-manifest/current/extlinux/asterinas.conf" \
  --mmc-extlinux extlinux/asterinas.conf
```

The probe bundle is schema 2 and binds the extlinux contents and its
size/SHA-256/CRC32 in addition to the three artifacts.  Each physical probe
loads and CRC-checks the persistent extlinux file first; a mismatch stops
before `booti`.  Schema 1 remains accepted only by the explicit diskless QEMU
adapter.

This prevents `MEGREZ-BOOT-MANIFEST-001`, where the reset entry referenced the
missing `asterinas-sv48-fe1dcfdf7.booti` and
`initramfs-full-712208ba4.cpio`.  The host-side fixture reports
`kernel: staged file is missing`; a physical MMC mismatch reports an extlinux
size/CRC failure and does not try another kernel.

The schema-2 RockOS attestation below remains the full Debian/browser release
workflow.  The lightweight probe does not start RockOS, Firefox, network, or
partition 2 during routine runs.
A firmware or
SBI hard lock that prevents all serial progress still requires a manual board
reset.

### Review policy for the experimental RISC-V fork

This RISC-V support is experimental development in the `asterinas-riscv` fork.
The fork intentionally does not carry or invoke the former repository-local
`aster-code-review` skill, its automation, or its compatibility symlink.
Use normal human-readable diff review plus the existing tests and hardware
gates instead.
When integrating future upstream changes, keep this removal as an explicit
fork policy unless the project owner decides to adopt a replacement review
workflow.

## Megrez unattended boot stability

The unattended gate separates deployment from acceptance. The schema-2
`DebugPlan` is the immutable deployment manifest; its sizes, SHA-256 values,
CRC32 values, and versioned MMC paths identify one release. A routine gate run
loads only the existing kernel, Stage1 initramfs, and DTB from MMC partition 1.
It does not build, upload, or fall back to serial transfer;
partition 2 is never written.

Keep compilation and all unit tests in the persistent development container:

```bash
tools/docker/run_dev_container.sh -- \
  make test_riscv_megrez_boot_stability_unit
```

Boot RockOS only when the next `DebugPlan` names a kernel or initramfs that is
not already present on partition 1.
Transfer only changed, versioned files,
then verify them with the controlled measurement tool below. It boots RockOS,
uses native `stat` and `sha256sum`, binds every output to a fresh random nonce
and the plan identity, performs a normal reboot, and requires a new
OpenSBI/U-Boot epoch before publishing. The private raw serial source is kept
as `deployment-measurement.serial.log`; the derived schema-2
`deployment-attestation.json` binds its SHA-256, RockOS boot ID,
`/dev/mmcblk1p1`, filenames, sizes, and observed SHA-256 values.

With the board at a fresh U-Boot prompt, generate the receipt once. The
password prompt is read from the terminal and is never placed in argv, an
environment variable, or the retained transcript:

```bash
python3 -m tools.riscv.megrez.board.megrez_rockos_attestation \
  /dev/serial/by-id/usb-FTDI_FT232R_USB_UART-REPLACE-if00-port0 \
  --plan "$PWD/target/current-main-physical-graphics/physical/plan-isolated-resolved.json" \
  --output-directory "$PWD/target/current-main-physical-graphics/physical/rockos-attestation" \
  --mmc-kernel asterinas-COMMIT-CRC.Image \
  --mmc-initramfs asterinas-COMMIT-CRC-stage1.cpio \
  --mmc-dtb dtbs/linux-image-VERSION/eswin/eic7700-milkv-megrez.dtb
```

The receipt and raw log are reused by every later boot of the same immutable
deployment. Retain the preceding plan, files, receipt, and log for rollback. A
kernel update does not require rebuilding or reinstalling the partition-2
Debian root. This is an auditable maintenance receipt, not a hardware root of
trust: the host controlling the exclusive serial port, this tool, and RockOS
remain inside the deployment trust boundary.

Run the gate directly on the host as the `dialout` user. The routine gate
validates the frozen plan and RockOS SHA-256 receipt, then observes the MMC
size/CRC32 at U-Boot. It does not reread local build outputs or require the
plan's original container paths to exist.
This keeps serial ownership and the private evidence files with the host user.
With the board at a fresh U-Boot prompt, run three unattended Asterinas boot
and recovery epochs using the frozen plan and the filenames already verified
on MMC:

```bash
python3 -m tools.riscv.megrez.board.megrez_boot_stability \
  /dev/serial/by-id/usb-FTDI_FT232R_USB_UART-REPLACE-if00-port0 \
  --plan "$PWD/target/current-main-physical-graphics/physical/plan-isolated-resolved.json" \
  --output-directory "$PWD/target/current-main-physical-graphics/physical/boot-stability" \
  --deployment-attestation "$PWD/target/current-main-physical-graphics/physical/rockos-attestation/deployment-attestation.json" \
  --deployment-measurement-log "$PWD/target/current-main-physical-graphics/physical/rockos-attestation/deployment-measurement.serial.log" \
  --mmc-kernel asterinas-COMMIT-CRC.Image \
  --mmc-initramfs asterinas-COMMIT-CRC-stage1.cpio \
  --mmc-dtb dtbs/linux-image-VERSION/eswin/eic7700-milkv-megrez.dtb
```

Each cycle verifies the MMC byte count and CRC32, reaches the isolated root
debug console, masks the external network-evidence workload, and bind-mounts
the volatile `/run/asterinas-physical-home` over `/home/asterinas`. Xorg,
Openbox, and Firefox therefore keep logs, profiles, and caches on tmpfs instead
of relying on unsupported partition-2 writeback. The gate then requires
systemd, `/dev/fb0`, Xorg using that framebuffer, Openbox, and an active Firefox
service with zero restarts. It has no keyboard, mouse, HDMI, or network-success
requirement.

Serial shell work is split into short, idempotent, acknowledged steps. A lost
acknowledgement is detected after 15 seconds; the host sends Control-C and a
newline to restore the shell boundary before retrying. Before an immediate
`reboot -f`, the gate retains a bounded snapshot of the kernel ring buffer,
mounts, failed systemd units, graphical unit state, process tree, full service
status, journal, and Xorg/Firefox logs. An oversized diagnostic snapshot fails
closed instead of dropping the earlier kernel log. `cycle-1.diagnostics.log`
and its peers contain those snapshots; `deployment-measurement.serial.log`,
`deployment-attestation.json`, `deployment.json`, `sha256sums.txt`, and the
per-cycle serial logs bind them to the release.

`result.json` is replaced last and reports pass only after all three cycles
return to distinct fresh U-Boot epochs without a panic, oops, fatal exception,
out-of-memory event, ext2 error, or block I/O error. To roll back, select the
previous plan and its retained versioned filenames, then run the same gate.

The default 240-second readiness deadline covers the measured cold-start
variance; it is an upper bound and does not delay a successful cycle. Remaining
`systemd-random-seed`/`systemd-sysctl` failures, read-only block writeback
attempts, syscalls 213/272, and `SA_NOCLDSTOP` warnings are retained as kernel
compatibility work. They are not hidden by the deployment gate and are not
treated as proof of a fatal graphics failure.

## One-command Megrez desktop and Firefox diagnosis

For a render driver candidate, `/usr/lib/asterinas/gles-pixel-probe` gives a
short, independent hardware-render check. Run it against the intended render
node with an explicit renderer identity, for example
`timeout 20 /usr/lib/asterinas/gles-pixel-probe /dev/dri/renderD128
--expect-renderer PowerVR`. It creates a GBM-backed GLES2 context, draws a
white left half over black, and reads two pixels. Exit status zero requires
both the requested renderer and correct pixels; a software fallback or absent
node fails. This measures GPU drawing, not the HDMI scanout. The separate
physical HDMI pixel gate is still required to qualify visible output.
For the RockOS vendor reference, the existing `perf/ioctltrace.c` shim can
also decode the 32-byte PowerVR bridge envelope when
`ASTERINAS_IOCTLTRACE_PVR_BRIDGE=1` is set alongside
`ASTERINAS_IOCTLTRACE_OUT` and `LD_PRELOAD`. It records bridge/function IDs
and byte counts, never the pointed-to payload. This is a diagnostic trace,
not an ioctl conformance test; the bridge's inner status is not decoded.

Configure the already deployed, measured MMC release once. This operation is
local-only: it validates and hashes the existing plan, RockOS receipt, and
measurement log, then writes one private bundle. It does not open the serial
device, build an image, transfer a file, boot RockOS, or write either MMC
partition:

The bundle records the plan's canonical semantic SHA-256 identity. The receipt
and measurement-log fields record their exact byte SHA-256 identities; loading
the bundle cross-validates all three before opening the serial device.

```bash
python3 -m tools.riscv.megrez.desktop.megrez_desktop configure \
  --plan "$PWD/target/current-main-physical-graphics/physical/plan-isolated-resolved.json" \
  --device /dev/serial/by-id/usb-FTDI_FT232R_USB_UART_AL02XYO2-if00-port0 \
  --deployment-attestation "$PWD/target/current-main-physical-graphics/physical/rockos-attestation-isolated-resolved/deployment-attestation.json" \
  --deployment-measurement-log "$PWD/target/current-main-physical-graphics/physical/rockos-attestation-isolated-resolved/deployment-measurement.serial.log" \
  --mmc-kernel asterinas-790ab694-34bc1cc0.Image \
  --mmc-initramfs asterinas-78c4a36c-f4d9b349-stage1.cpio \
  --mmc-dtb dtbs/linux-image-6.6.87-win2030/eswin/eic7700-milkv-megrez.dtb \
  --evidence-root "$PWD/target/megrez-desktop/evidence" \
  --output "$PWD/target/megrez-desktop/current.json"
```

After that one-time configuration, the routine desktop boot is one command:

```bash
python3 -m tools.riscv.megrez.desktop.megrez_desktop start
```

`start` reads only the three named files already on MMC partition 1, verifies
their U-Boot byte counts and CRC32 values, and reaches the existing systemd,
framebuffer, Xorg, Openbox, and Firefox readiness contract. A successful run
closes the host serial descriptor and leaves the desktop running; it does not
arm the 900-second diagnostic reboot timer. A failure after Asterinas starts
collects bounded `dmesg`, systemd, process, Xorg, and Firefox evidence, requests
`reboot -f`, and checks for a new U-Boot epoch. Complete firmware/SBI loss is
reported as `manual-reset-required`; without an independent reset controller,
software cannot recover that state remotely.

For one unattended real-web check, use the same configured bundle:

```bash
python3 -m tools.riscv.megrez.desktop.megrez_desktop browse-firefox
```

`browse-firefox` owns a temporary host bridge from `10.100.19.216:17893` to
the local proxy (port `7890` by default), boots the existing three MMC files
once, and retains the frozen network and static-neighbor boot arguments. It
synchronizes the guest clock from a validated plain-HTTP `Date` header before
any HTTPS request, waits for Marionette with a real loopback TCP connection,
and uses one WebDriver session to validate and capture only the Baidu homepage.
It does not run the 20-request fixture stress test, rewrite partition 2, or use
`/proc/net/tcp` as a readiness oracle. The JSON and PNG are transferred with
nonce, byte-count, and SHA-256 framing, after which the action requests a reboot
and verifies a fresh U-Boot prompt. The PNG is a Marionette content-viewport
capture, not an HDMI framebuffer dump: it must be a complete decodable image of
at least 1024x700, while the paired JSON and ready marker independently bind the
same WebDriver session to Baidu HTTPS, verified TLS timing, and the required DOM.
The real-web action has a 1050-second terminal recovery timer and stops its page
gate early enough to export failure evidence. It records payload-free
Marionette command boundaries plus at most 128 kernel TCP events for loopback
port 2828; routine `start` keeps its existing non-diagnostic behavior.
Increasing the terminal bound does not delay a successful page. On a host with
a different local proxy port, pass `--proxy-upstream-port PORT`.

The two experiment helpers are carried by the small Stage1 initramfs and
bind-mounted into the ephemeral `/run/asterinas-tools` path. Updating this
workflow therefore replaces only the versioned Stage1 file on MMC partition 1
(about 650 KiB); deployment does not rewrite the Debian root image on
partition 2.

Use the heavier action only for one explicitly falsifiable Firefox experiment:

```bash
python3 -m tools.riscv.megrez.desktop.megrez_desktop diagnose-firefox \
  --hypothesis "The physical Firefox Marionette greeting completes and WebDriver:NewSession is fully sent but produces no response-header byte before the fixed 300-second deadline." \
  --contrary-outcome "The listener does not become ready, NewSession is not fully sent, a response is partial or rejected, or NewSession returns a valid session."
```

The diagnostic records a stable Firefox identity, captures the before snapshot,
then lets the one selected `WebDriver:NewSession` operation perform the loopback
connection, Marionette greeting, request, and response under one 300-second
absolute deadline. It does not send `WebDriver:Status` because that command is
not part of Firefox ESR 140's direct Marionette command table. Exact offline
NewSession error output is enabled only for this bounded diagnostic. It also
captures during/after Firefox-tree and syscall snapshots, kernel/service logs,
and payload-free Marionette transport counters, then always requests recovery.
The complete physical experiment is capped at 15 host minutes before the
independent recovery wait. It records zero QEMU runs, exactly one physical boot,
and requires zero artifact-transfer bytes.

Every runtime identity is admitted once in the mode-`0600`
`target/megrez-desktop/evidence/experiments.jsonl` ledger. Rewording the
hypothesis does not permit another identical boot. A repeat requires a proven
observer defect and a changed, regression-tested diagnostic protocol identity.
Each run gets a new mode-`0700` directory; raw evidence is mode `0600`, and
`result.json` is published last with hashes for every retained input and file.
The frozen partition-2 image is not reinstalled. Because
`/home/asterinas` is backed by the physical run's volatile tmpfs, Firefox still
starts with a cold profile on every boot; current measured graphical readiness
is approximately 175–220 seconds, not an instant warm resume.

Protocol v7 writes result schema version 2. Its classifier reports only the first
observed boundary: listener unavailable, NewSession not sent, response absent,
response partial, response rejected, response complete, or evidence incomplete.
Older `mmc-graphics-final-19` evidence predates transport records and therefore
classifies only as `evidence-incomplete`; it is not proof of a TCP, `poll`,
scheduler, or Firefox deadlock. If a new run is also incomplete, fix and replay
the observer before any further live Firefox boot.

Run the focused host tests in the persistent development container. The tests
use local loopback sockets, so do not pass the container launcher's `--offline`
network-isolation flag; the command still performs no dependency download:

```bash
tools/docker/run_dev_container.sh -- make test_riscv_megrez_desktop_unit
```

## Megrez SDHCI read-only evidence

The Megrez SDHCI gate classifies a bounded Asterinas serial transcript. It
requires an aligned 512 KiB SDMA buffer whose CPU and device addresses are
identical inside `0xc0000000..0x100000000`, the EIC7700 removable-card
controller, a nonzero SDHC capacity, the exact negotiated record
`[mmc] timing=high-speed clock=50000000`, and read-only `mmcblk0` registration
in that order. For the physical data-path gate it then requires one exact
32 MiB read whose CRC32 matches the value measured by U-Boot. That read covers
the partition table and is stronger than the old, never-implemented
`partition-table sha256` log requirement. The identity address is the RockOS
U-Boot handoff contract; Linux's `0x20000000` IOVA requires SMMUv3 SID 16 and
is not usable as a fixed offset while Asterinas RISC-V has no IOMMU. Panic,
fatal, probe-failure, writable, default-speed fallback, translated, misaligned,
duplicate, and out-of-order evidence is rejected. Linux boot output is not an
accepted substitute.

`asterinas.mmc_default_speed` is the recovery escape hatch. It skips optional
SCR/CMD6 promotion and retains 4-bit 25 MHz default-speed operation. A run with
this flag is useful for recovery or an A/B diagnosis, but cannot pass the High
Speed physical gate.

Run the host tests with:

```bash
python3 -m unittest tools.riscv.tests.test_megrez_sdhci_gate -v
```

After a real Asterinas board run has completed the bounded read, publish the
complete log and atomic JSON result with the U-Boot CRC32 bound explicitly:

```bash
python3 tools/riscv/megrez/board/megrez_sdhci_gate.py \
  --transcript /absolute/path/to/megrez.serial.log \
  --output-dir /absolute/path/to/evidence \
  --expected-crc32 5f85f90e
```

The 2026-08-29 physical gate completed the exact 32 MiB read in 5.195899
seconds with CRC32 `5f85f90e`, then returned to U-Boot through the pre-boot
hardware watchdog. Both the board lifecycle result and this independent SDHCI
classifier reported pass.

## Megrez firmware framebuffer handoff

`megrez_board_session.py` can add the physically established 1920x1080
scanout at `0xfd800000` to the live DTB before `booti`. The change is RAM-only:
the tool never runs `saveenv`, and the default serial-only path remains
unchanged unless `--firmware-framebuffer` is present.

Asterinas currently selects only the first `console=` value for `/dev/console`.
The framebuffer gate therefore requires `console=tty0` to be first. The closed
`firmware-framebuffer` final profile returns success when the serial log has
observed the kernel register the handoff; Debian/systemd output after that is
expected on HDMI rather than on the serial console.

```bash
PYTHONPATH=tools/riscv:tools/riscv/qemu python3 tools/riscv/megrez/board/megrez_board_session.py /dev/ttyUSB0 \
  --booti ASTERINAS_IMAGE_ON_BOOT_FS \
  --initrd STAGE1_INITRAMFS_ON_BOOT_FS \
  --dtb DTB_ON_BOOT_FS \
  --expected-crc32 booti=8hex,dtb=8hex,initrd=8hex \
  --bootargs "console=tty0 loglevel=info init=/init asterinas.reboot_after=600 -- --root-init=systemd" \
  --firmware-framebuffer \
  --final-profile firmware-framebuffer \
  --yes \
  --log /absolute/path/to/megrez-framebuffer.serial.log
```

This proves the current-main firmware framebuffer registration boundary. It
does not by itself prove Xorg, a desktop session, or native EIC7700 DRM.

## Opt-in Asterinas root serial console

The `debug-root-console` profile verifies a one-boot-only root shell created by
Stage1 under the `/run` tmpfs. It does not change the rootfs shadow database,
install a password, or persist a sudo rule. The exact selectors are accepted
only together:

```text
-- --root-init=systemd --debug-console=root
```

The physical graphics orchestrator instead uses
`--debug-console=isolated-root`. Stage1 then creates a transient
`/run/systemd/system.control/default.target` that points at the debug-console
target. The `system.control` lookup tier takes precedence over the rootfs's
`/etc/systemd/system/default.target`, so no rootfs service can start before the
orchestrator installs transient `/run/systemd/system.control` masks for the
competing network evidence services and starts the graphical target. The
same high-priority tier masks the generated serial getty so it cannot take the
UART away from the debug shell. The kernel command line deliberately does not
declare `console=ttyS0`; Stage1 gives the debug service explicit ownership with
`TTYPath=/dev/ttyS0`, without inviting systemd's console generator to create a
second owner. The physical boot combines `loglevel=off` with
`asterinas.klog_capture=info`: kernel records remain available to later
`dmesg` probes, while repeated writeback failures cannot saturate the
115200-baud control channel. This does not depend on systemd's
optional kernel-command-line generators, and the ordinary
`--debug-console=root` mode continues to boot the rootfs's normal default
target.

First run the bounded acceptance boot. Resolve the stable FTDI path rather
than relying on the current `ttyUSB0` number, retain the 120-second Asterinas
recovery timer, and require a fresh U-Boot epoch:

```bash
SERIAL=/dev/serial/by-id/usb-FTDI_FT232R_USB_UART_AL02XYO2-if00-port0
PYTHONPATH=. python3 tools/riscv/megrez/board/megrez_board_session.py "$SERIAL" \
  --booti ASTERINAS_IMAGE_ON_BOOT_FS \
  --initrd STAGE1_INITRAMFS_ON_BOOT_FS \
  --dtb DTB_ON_BOOT_FS \
  --expected-crc32 booti=8hex,dtb=8hex,initrd=8hex \
  --bootargs "console=tty0 console=ttyS0 loglevel=off init=/init asterinas.reboot_after=120 -- --root-init=systemd --debug-console=root" \
  --firmware-framebuffer \
  --final-profile debug-root-console \
  --milestone-timeout 150 \
  --require-recovery \
  --yes \
  --log /absolute/path/to/megrez-debug-root-bounded.serial.log
```

The gate sends only five fixed, read-only commands. It requires UID 0, PID 1
`systemd`, `/dev/mmcblk0p2 ext2`, and active desktop evidence/session units.
It also retains the complete framed exchange in the serial log on failure.

After that bounded gate passes, an operator handoff may omit only the recovery
timer and `--require-recovery`. The runner closes its descriptor after the
fixed probes, so the same root prompt can then be opened interactively:

```bash
PYTHONPATH=. python3 tools/riscv/megrez/board/megrez_board_session.py "$SERIAL" \
  --booti ASTERINAS_IMAGE_ON_BOOT_FS \
  --initrd STAGE1_INITRAMFS_ON_BOOT_FS \
  --dtb DTB_ON_BOOT_FS \
  --expected-crc32 booti=8hex,dtb=8hex,initrd=8hex \
  --bootargs "console=tty0 console=ttyS0 loglevel=off init=/init -- --root-init=systemd --debug-console=root" \
  --firmware-framebuffer \
  --final-profile debug-root-console \
  --milestone-timeout 120 \
  --yes \
  --log /absolute/path/to/megrez-debug-root-handoff.serial.log
picocom --baud 115200 "$SERIAL"
```

`ASTERINAS_DEBUG_CONSOLE_READY uid=0` identifies the Asterinas root console;
it requires no username or password. The `debian` / `debian` credentials below
belong only to the unrelated RockOS recovery system and never authenticate to
Asterinas.

This profile requires exactly one `loglevel=off`. On Megrez, asynchronous
kernel diagnostics and the shell share the physical UART; sustained block
errors can otherwise splice bytes into a framed shell response. Suppressing
kernel logging is limited to this fixed-command acceptance and operator
handoff profile. Use a separate diagnostic boot when kernel logs are the
evidence under investigation.

## Generic U-Boot `booti`

Build the deterministic marker initramfs, then provide it with a RISC-V Linux Image.

```bash
python3 tools/riscv/qemu/make_qemu_uboot_initramfs.py \
  target/qemu-uboot/marker-initramfs.cpio.gz
make test_riscv_uboot_booti \
  ASTERINAS_RISCV_BOOTI="$PWD/target/osdk/aster-kernel/aster-kernel-osdk-bin.Image" \
  ASTERINAS_INITRAMFS="$PWD/target/qemu-uboot/marker-initramfs.cpio.gz"
```

Generated U-Boot, DTB, disk, logs, and JSON evidence stay below `target/`.

## SiFive U

Use the same Asterinas artifacts to validate the SiFive UART path through U-Boot and userspace.

**The kernel must be built in Sv39 mode** (`FEATURES=riscv_sv39_mode`): the
QEMU `sifive_u` machine models only Sv39-capable harts (see the contract's
`mmu_types`), and a default Sv48 image page-faults on the early DTB read.
This is the single most common cause of a failed sifive_u run.

```bash
make kernel TARGET_ARCH=riscv64 FEATURES=riscv_sv39_mode
python3 tools/riscv/qemu/make_qemu_uboot_initramfs.py target/qemu-uboot/marker-initramfs.cpio.gz
make test_riscv_sifive_u \
  ASTERINAS_RISCV_BOOTI="$PWD/target/osdk/aster-kernel-osdk-bin.Image" \
  ASTERINAS_INITRAMFS="$PWD/target/qemu-uboot/marker-initramfs.cpio.gz"
```

An optional Linux control run uses the same machine and evidence path.

```bash
make test_riscv_sifive_u_linux_reference \
  RISCV_LINUX_IMAGE=/absolute/path/to/Image \
  RISCV_LINUX_INITRAMFS=/absolute/path/to/initramfs
```

The Asterinas run is accepted only after its userspace marker appears.
Firmware output alone is not sufficient.

## QEMU framebuffer display boot

Boot the kernel through U-Boot with a bochs display, inject a
`simple-framebuffer` DTB node, and watch the VT console render on the QEMU
display. This validates the firmware-framebuffer handoff software chain
(bochs -> U-Boot -> simple-framebuffer -> Asterinas VT) without hardware.
See `docs/porting/riscv-qemu-desktop.md` for the full setup and pitfalls.

The kernel must be Sv39 (`FEATURES=riscv_sv39_mode`) and the initramfs must
be the real marker initramfs (not the nix-build stub). Then run the driver:

```bash
make kernel TARGET_ARCH=riscv64 FEATURES=riscv_sv39_mode
python3 tools/riscv/qemu/make_qemu_uboot_initramfs.py target/qemu-uboot/initramfs.cpio.gz
# ... prepare_qemu_uboot_booti.sh prepare (see the doc for env vars)
python3 tools/riscv/qemu/qemu_desktop_boot.py             # headless + screendump
python3 tools/riscv/qemu/qemu_desktop_boot.py --display-gtk  # open a window
```

## Dependencies

Use the repository development container.
Preparing U-Boot additionally needs the RISC-V cross compiler, `dtc`, OpenSSL/GnuTLS development packages, and the Python development headers and `setuptools` used to build `pylibfdt`.
The unit tests use only the Python standard library and repository files.

### Host-side Megrez debugging

#### RockOS recovery login

The public factory-default credentials for the Milk-V Megrez RockOS/Debian
maintenance system are:

```text
username: debian
password: debian
```

A serial session on 2026-07-16 confirmed that this pair reaches
`debian@rockos-eswin`. It applies only to the board's RockOS recovery system,
not to the Debian root filesystem running on Asterinas. In particular, it
cannot unlock an Asterinas account whose shadow entry is `!` or `*`.
If an operator replaces the factory password, do not record the replacement in
the repository, shell history, or controller logs.

Keep builds and QEMU runs in the pinned development container.
On the host, install only the tools that observe the physical serial and Ethernet paths:

```bash
sudo apt-get install -y ethtool iperf3 arping
```

`ethtool` reports the host-side link state, negotiated speed, and error counters.
`arping` separates layer-2/ARP reachability from DNS, TCP, and the browser.
`iperf3` provides a controlled throughput test when a matching guest endpoint has explicitly been installed;
it is not a substitute for the HTTPS browser gate.

Packet decoding and screenshot OCR are optional:

```bash
sudo apt-get install -y tshark tesseract-ocr tesseract-ocr-chi-sim
```

The repository workflow already uses `picocom`/Python for serial I/O,
`tcpdump` for packet capture,
`dtc`/`fdtget` for device trees,
`gdb-multiarch` for debugging,
and e2fsprogs for Debian root images.
Do not install a second host QEMU merely for this workflow:
use the pinned container so that the emulator and cross-toolchain versions remain reproducible.

Verify the host once before a physical session:

```bash
for tool in docker picocom socat tcpdump ethtool iperf3 arping; do
  command -v "$tool" >/dev/null || { echo "missing: $tool" >&2; exit 1; }
done
id -nG | tr ' ' '\n' | grep -qx dialout
test -r /dev/ttyUSB0 && test -w /dev/ttyUSB0
MEGREZ_HOST_IFACE=${MEGREZ_HOST_IFACE:-enp12s0}
ip -br link show "$MEGREZ_HOST_IFACE"
ethtool "$MEGREZ_HOST_IFACE"
```

The `dialout` check avoids running the serial gate as root.
`ttyUSB0` is the currently validated path;
resolve the actual USB-serial node again after unplugging or re-enumerating the adapter.
Broad passwordless `sudo` access is not required.

Profiles are reviewed code objects; command-line CPU, memory, bootarg, and resource-gate overrides are intentionally restricted.
Add a new machine by defining its contract and tests instead of adding board-specific branches to the runner.
