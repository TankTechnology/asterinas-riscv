# RISC-V Debian performance baseline

This directory contains the reproducible comparison contract for Asterinas and
Linux. It is intentionally separate from the existing x86 benchmark publisher:
the RISC-V baseline must keep the guest, QEMU, rootfs, and kernel provenance
alongside every measurement.

The [Megrez workstation plan (Chinese)](../../../docs/performance/2026-12-14-megrez-workstation.md)
defines the desktop workloads, display measurement limits, and weekly hardware
acceptance criteria for the first four weeks.

## Measurement contract

Run both systems with the same QEMU machine, CPU model, memory, SMP count,
virtio block/network topology, Debian userspace, and benchmark data. Build the
Asterinas kernel with `RELEASE=1`; record the Linux kernel and mitigation state
explicitly rather than assuming they match. Warm up each case, then collect at
least three samples (five is the default for the first baseline). Keep raw
samples and the exact QEMU command line in the retained artifact directory.

The first matrix is:

| Area | Initial cases |
| --- | --- |
| LMBench | syscall/process/fs/network latency |
| filesystem | fio ext4 sequential/random read/write; SQLite ext4 |
| network | iperf3 TCP throughput and connect latency |
| concurrency | hackbench and schbench on SMP |
| Debian hot paths | fork+exec+wait, stat, fstat, fsync |

Use `aggregate_results.py` after each case. Its output reports median, p95, and
population standard deviation for both systems plus
`ratio_asterinas_over_linux` for every statistic. The ratio is always
`Asterinas / Linux`; values above one mean slower latency for latency tests but
higher throughput for bandwidth tests, so the benchmark's `direction` must be
interpreted with its unit.

Use `collect_samples.py --output /artifacts/case/system -- command ...` to
retain every invocation's stdout, stderr, exit status and duration. The command
must emit exactly one `PERF_SAMPLE=<number>` line containing the measured guest
metric, not boot/build/wrapper wall time. The default is one discarded warmup
and five measured runs; non-zero exit, timeout, or invalid markers abort the
collection without publishing `samples.json`. Existing output directories are
never overwritten. Copy the resulting numeric arrays into the aggregation
input only after verifying the matching system provenance.

The timeout terminates local child processes only. A Docker/SSH wrapper must
also enforce its own in-container/remote deadline and cleanup; killing the
client does not guarantee that its guest QEMU has stopped. Before another run,
verify that no prior guest remains. This collector does not replace the input
manifest, kernel/rootfs retention, or fixed-configuration checks.

On Megrez kernels where `times(2)` and `PERF_SAMPLE_TIME` use the same tick
counter, run `collect_samples.py clock capture SECONDS > anchors.json` alongside
the recording. From the same boot and recording, feed
`perf script --ns -F tid,time,ip` into `collect_samples.py clock align anchors.json`.
Each result gives the monotonic nanosecond bounds from adjacent clock ticks when
the recording contains suitable anchors.

Before calling the matrix complete, run:

```sh
python3 tools/riscv/perf/audit_baseline.py /path/to/manifest.json
```

The audit exits non-zero until Debian LMBench coverage and a main-branch ext4
baseline are present. Stacked PR measurements remain useful optimization
controls, but cannot satisfy those two release-gate conditions.

The reported p95 across repeated run values describes run-to-run variation.
It is not per-operation tail latency; retain fio/schbench latency distributions
separately when reporting those tails.

Example input:

```json
{
  "schema_version": 1,
  "benchmark": "stat-ext4",
  "unit": "us",
  "direction": "lower_is_better",
  "configuration": {
    "target_arch": "riscv64",
    "smp": 4,
    "memory": "2G",
    "release": true,
    "qemu_cpu": "rv64",
    "mitigations": "recorded"
  },
  "samples": {
    "asterinas": [18.1, 17.9, 18.4, 18.0, 18.2],
    "linux": [9.6, 9.8, 9.7, 9.6, 9.7]
  }
}
```

```sh
python3 tools/riscv/perf/aggregate_results.py input.json \
  --output result.json
```

The existing native LMBench workflow in `tools/riscv/lmbench_native.py` is the
preferred first runtime source. Its compatibility smoke is a gate, not a
performance number; use the native `make results` run for the baseline. The
existing `bench_linux_and_aster.sh` remains useful for the suites that already
provide a Linux control, but its x86-oriented defaults must not be reused for a
RISC-V claim without recording the changed machine configuration.

## RISC-V Linux control progress

The Linux control uses Debian's official `linux-image-6.12.94+deb13-riscv64`
payload (Linux 6.12.94, `riscv64`) and the same benchmark binaries copied into
the Asterinas initramfs. `build_linux_initramfs.sh` repacks that userspace with
a Linux `/init`; `run_linux_lmbench_sample.sh` boots the guest and emits a
single `PERF_SAMPLE` marker for `collect_samples.py`.

The initial diagnostic control cases use `virt`, `rv64,svpbmt=true,zkr=true`, 8G,
SMP4, and `mitigations=off`. They intentionally do not attach a block device:
these syscall/process cases do not need one, while the Debian kernel package's
virtio block driver is not built into this minimal initramfs. Block-backed
ext4, network, and SMP cases must use a Linux initramfs/rootfs with the matching
virtio drivers before they are compared.

Diagnostic results currently include (not the formal Debian baseline):

| Case | Asterinas median | Linux median | Asterinas/Linux |
| --- | ---: | ---: | ---: |
| LMBench simple syscall | 5.5113 us | 1.2079 us | 4.56x |
| LMBench fork+exit | 3201.2 us | 2971.6667 us | 1.08x |

These are latency ratios (lower is better); the p95 and population standard
deviation remain in the external artifact directory alongside every raw run.
The existing Asterinas samples attach three block devices whereas the Linux
diagnostic samples attach none. Both use Nix-built benchmark initramfs binaries,
not the required Debian userspace. Recollect both systems with identical device
topology and Debian userspace before publishing baseline or optimization claims.

The fixed-topology LMBench diagnostic attaches the same Debian ext4 rootfs,
but still executes Nix-built binaries from the initramfs, not Debian chroot.
None of the following measurements satisfies the Debian userspace baseline.
The `lat_syscall null` diagnostic measured 5.7806 us on Asterinas
versus 1.2911 us on Linux (4.477x median, 4.521x p95). Raw samples and
provenance are retained in `lmbench-debian-syscall-comparison.json`; process,
filesystem, and network LMBench cases remain required before this section is
considered complete.

The matching `lat_proc fork` case measured 3,110.7 us on Asterinas versus
3,571.0 us on Linux (0.871x median, 1.125x p95); the p95 reversal is driven by
one retained Asterinas outlier. Full provenance is in
`lmbench-debian-process-comparison.json`.

The ext4 diagnostic (`lat_syscall stat`) measured 18.7352 us on
Asterinas versus 10.9409 us on Linux (1.712x median, 1.682x p95). Each sample
uses a fresh rootfs clone; repeated boots of the writable image reproducibly
returned ESTALE after the first successful run. This remains an unresolved
filesystem durability/reopen failure, not a proven fixture-only problem;
details are retained in `lmbench-debian-fs-comparison.json`.

The LMBench TCP loopback case measured 357.92 us on Asterinas versus 230.05 us
on Linux (1.556x median, 1.547x p95). The QEMU virtio-net device is present,
but this case measures guest loopback; host-facing virtio-net remains covered by
the iperf3 throughput/connect benchmark. Results are retained in
`lmbench-debian-net-comparison.json`.

The Debian ext4 control path is now available for Linux: the disposable Debian
13.7 rootfs contains Debian-native `fio` 3.39, `sqlite3` 3.46.1, and `iperf3`
3.18 packages, and the Linux initramfs loads the matching virtio-mmio,
virtio-blk, ext4, jbd2, and CRC32C modules. Four Linux fio cases have completed
one warmup plus five samples with a 256 MiB test file and fixed QEMU settings;
their arrays and raw logs are retained externally. `build_asterinas_initramfs.sh`
and `run_asterinas_fio_sample.sh` provide the matching Asterinas runner. On the
stacked ext4 PR #179 kernel, after journal recovery on a clean copy of the same
rootfs, all four Asterinas cases completed one warmup plus five samples. The
resulting throughput ratios were 0.182x (sequential read), 0.185x (sequential
write), 0.171x (random read), and 0.154x (random write). These are a stacked
ext4 control, not a claim about `main`: the current main-based kernel still
returns `ENODEV` for an ext4 mount. Retain the full comparison JSON and raw
logs before using the numbers for optimization decisions.

The native SQLite ext4 workload is provided by
`debian/sqlite_ext4_case.sh` (with `debian/sqlite_ext4.sh` as the chroot
wrapper). It measures a fixed 10,000-row transaction, full synchronous DELETE
journal, index creation, and count query in microseconds. Its stacked ext4
control result was 1.080x Asterinas/Linux at the median and 1.122x at p95;
the main-based kernel remains excluded until ext4 support lands on main.

The Debian `iperf3` network runner uses guest `10.0.2.15`, QEMU user networking,
and a `virtio-net-device` with the host as the fixed server. The stacked ext4
control reached 209.9 versus 596.1 Mbit/s (Asterinas/Linux **0.352x** median,
**0.361x** p95). A separate fixed one-second transaction around connection
setup measured **1.053x** median and **1.618x** p95. It is reported as
connect-plus-transaction latency because iperf3's one-byte mode exits with a
zero-duration error; raw failure evidence is retained and excluded.

PR #179 also includes a protocol-neutral virtio-net change (`321e6c3f5`) that
reclaims completed TX descriptors before checking queue capacity. It rebuilt
cleanly, but the fixed five-sample rerun measured 210.2 versus 596.1 Mbit/s
(Asterinas/Linux **0.353x** median), statistically unchanged from the previous
209.9 Mbit/s control (**1.002x** of the previous median). The optimization is
therefore retained as a correctness/progress fix, not claimed as a throughput
win; details and raw samples are in `iperf3-network-optimization-pr179.json`.

The common Debian operation controls are now collected on the same stacked
ext4 kernel and fixed QEMU configuration. Each value is the elapsed time for a
fixed loop inside the guest (one warmup plus five samples), so these are
workload-level controls rather than isolated syscall latencies:

| Case | Asterinas median | Linux median | Asterinas/Linux |
| --- | ---: | ---: | ---: |
| 100 fork+exec `/bin/true` | 429,418 us | 503,064 us | **0.854x** |
| 1,000 path `stat` calls | 6,929,490 us | 6,385,665 us | **1.085x** |
| 1,000 descriptor `fstat` calls | 434,910 us | 525,307 us | **0.828x** |
| 50 single-block `fsync` writes | 947,101 us | 576,596 us | **1.643x** |

The fstat case uses Python `os.fstat` because Asterinas does not currently
expose `/proc/self/fd` symlinks. The fsync case includes the fixed `dd`
process/command overhead. Full p95/stddev and raw logs are retained in
`common-ops-comparison-pr179.json` and the corresponding `*-common-*` sample
directories; these results point to fsync/writeback as the next optimization
target.

The SMP concurrency control now has a native Debian `hackbench` case using
`-g 8 -l 1000 -p -T` on four vCPUs. Its median turnaround was 23,721,000 us on
Asterinas versus 9,188,000 us on Linux (ratio **2.582x**); p95 and standard
deviation are retained in `hackbench-comparison-pr179.json`. The schbench
binary uses `-F 256 -n 5 -r 10 -i 20`; its request-latency 99th percentile
median was 70,528 us on Asterinas versus 37,824 us on Linux (ratio **1.865x**).
The host runner extracts this value from the retained QEMU log because the
minimal guest shell cannot reliably parse the multi-line report. Full
p95/stddev are in `schbench-comparison-pr179.json`.

The ext4 dirty-state optimization in PR #179 (`3990e528a`) was rebuilt in
RELEASE mode and rerun with the same fsync workload. Median elapsed time fell
from **947,101 us** to **625,985 us** (0.661x of the previous Asterinas run);
the Linux control is **576,596 us**, so the optimized Asterinas/Linux ratio is
**1.086x** at median and **1.065x** at p95. Full samples and provenance are in
`fsync-optimization-comparison-pr179.json`.

Evidence correction: the historical LMBench JSON files are diagnostic only;
their binaries ran from a Nix-built initramfs rather than a Debian chroot, and
the measured kernel predates the clean metadata fix. PR #179 commit
`43100fe79` now prevents the previously reproducible ext4 ESTALE-on-reopen
failure; formal Debian LMBench runs must be rebuilt after that commit with
exact binary and kernel hashes retained.

The formal runner is available at `debian/lmbench_chroot_case.sh`. It emits
`LMBENCH_EXECUTION_USERSPACE=debian_chroot` and invokes each benchmark through
`chroot /ext2`; `debian/prepare_lmbench_rootfs.sh` installs only binaries whose
interpreter has been patched to Debian's RISC-V loader. Pass the expected
userspace as the final argument to `run_lmbench_sample.sh` so a sample fails
if the benchmark escapes back into the initramfs. A first clean boot
validation of `lat_syscall null` completed on the ext4-fix kernel at 4.8344
microseconds, with the raw log and input hashes retained outside the
repository. `debian/build_lmbench_binaries.sh` can instead compile the four
needed binaries with `riscv64-linux-gnu-gcc` against the Debian RISC-V
sysroot; that path was validated in a clean boot at 4.7409 microseconds. Both
results validate the execution boundary, not the complete repeated comparison
matrix.

## Formal Debian-chroot LMBench samples

The first complete four-case LMBench run now uses source-built RISC-V binaries,
the same Debian ext4 rootfs, fixed `virt`/`rv64,svpbmt=true,zkr=true`/8G/SMP4
QEMU topology, one warmup, and five samples per system. The results below are
formal Debian-chroot evidence for the ext4-fix kernel in PR #179; they are not
yet a main-branch ext4 baseline.

| Case | Asterinas median | Linux median | Asterinas/Linux |
| --- | ---: | ---: | ---: |
| `lat_syscall null` | 5.1156 us | 1.2816 us | 3.992x |
| `lat_proc fork` | 2,989.29 us | 3,717.17 us | 0.804x |
| `stat` | 15.3043 us | 8.1289 us | 1.883x |
| TCP loopback latency | 383.0582 us | 219.8374 us | 1.742x |

Each comparison JSON records median, p95, standard deviation, exact kernel and
rootfs hashes, benchmark hash, userspace boundary, QEMU configuration, and raw
sample directories under the retained artifact directory. The audit now passes
all four LMBench cases; the overall goal remains incomplete solely because the
ext4/fio/SQLite/network/concurrency controls are still stacked on PR #179 rather
than measured from a merged main baseline.

## Paired Megrez measurements

Use a four-core release build. Record the kernel and initramfs digests, guest
userland, screen size and window manager with the results. Keep RAM, storage
and desktop runs separate. Every scene has three pairs of observations, in
off/on, on/off, off/on order. The observer reads up to 4096 bytes from
`/proc/stat` every 100 ms. This measures the cost of that observer only.
Use `observe.py calibrate` with the compiled `observe_workload.c` fixtures
for software perf sampling.

### Disposable RAM guest

Run `build_fio.sh` and `build_lmbench_subset.sh` in a build environment
with the RV64 musl cross compiler and GNU binutils. They check the pinned
source revisions. Existing binaries from the same revisions can be reused.
Run `stage_ram_bench.sh ROOT` in the RV64 cross-build container with
`ROOT` pointing to a fresh, unpacked test initramfs. It also needs the
GNU cross compiler. Keep the printed hashes with the packed image.

Run `/samples/ram_bench` under the RAM closeout init after mounting procfs
and private tmpfs at `/tmp`. Keep the guest watchdog and the outer test
timeout. The fixture needs BusyBox sh, grep, timeout, mkdir, cp and awk.
It runs three 4 KiB psync fio jobs on one 8 MiB file and four LMBench
latency cases. The exec target is a static program returning zero.
The fio summary is reduced in the guest so the write fields survive a
short UART line buffer. Require the successful guest exit and boot markers
in addition to a complete sample report.

### Desktop

Run `python3 desktop_scenes.py >desktop.jsonl` as the desktop account in
its existing X11 session with Python Xlib, xterm, PCManFM, D-Bus, and a
private temporary directory on tmpfs at `/dev/shm`. Use an idle desktop.
The script creates a directory with 1024 entries. Launch times end when a
matching new window becomes viewable. Directory enumeration may continue.
The default movement test requests frame positions from the window manager.
Use `--drag` only on an idle XTEST display with window decorations and live
window movement enabled. Both measure geometry acknowledgements. Physical
display latency requires separate instrumentation.

### Analysis

```sh
python3 scene_report.py ram serial.log
python3 scene_report.py desktop desktop.jsonl
python3 -m unittest test_scene_report
```

Each report retains raw samples, medians and ranges. Positive cost means
lower throughput or higher latency with observation enabled. A range over
10% of the median in either arm marks the result noisy. Retain the log and
investigate such cases before drawing speedup conclusions. Do not merge
measurements across kernel builds or desktop environments.

## Megrez workstation diagnostics

Use an idle, supervised desktop and a disposable test session. Keep the existing
serial owner reading from desktop readiness through the final SSH checks.
`megrez_board_session.watch_desktop_probe` accepts a UART reader and a process
poll callback. The caller owns the subprocess timeout and cleanup. It must
check that the boot ID and desktop service PIDs stayed unchanged. Archive the
post-ready serial log even on failure.

Run the following as the Debian desktop user in a directory containing both
scripts, on an Asterinas desktop with XTEST and native scanout counters. Use
an empty output file for each capture and stop on the first error. The X11
test injects input. The browser probe creates temporary tabs on the managed
Firefox instance and restores the prior tab. Do not run on a busy display.
The 1024-entry PCManFM exercise triggered a crash on b594c0488.
Verify the fixed libfm package and the running desktop's library mapping
before testing the active instance. Use a disposable guest for older builds.

```sh
set -eu
python3 -Bu workstation.py --rounds 4 S01 >idle.jsonl
python3 -Bu desktop_scenes.py --workstation --rounds 4 >windows.jsonl
python3 -Bu workstation.py --objects 40 --rounds 4 --mixed-desktop S06 S07 S10 >browser.jsonl
python3 -Bu workstation.py --rounds 4 S08 >x11perf.jsonl
python3 -Bu workstation.py --objects 40 --rounds 4 S09 >build.jsonl
cat idle.jsonl windows.jsonl browser.jsonl x11perf.jsonl build.jsonl >ten.jsonl
python3 scene_report.py workstation ten.jsonl --serial post-ready.log
```

The report excludes the warmup and uses the 38th of 40 sorted action times
per round. S03 includes the first successful directory navigation. S04 waits
for a geometry acknowledgement and an increase in the global submit counter.
S05 checks an interior X11 pixel, focus and a submit. Unrelated updates can
advance that counter. S06 times application callbacks. S07 and S10 include a
WebDriver request and a DOM title check. None measures physical display latency.
With `--mixed-desktop`, S10 also runs the S04 drag after the tenth input
and S03 navigation after the twentieth. All 40 inputs must finish while
the build is still running. The reducer checks nested boot IDs, display
settings, timestamps and action counts. Report older tab-only data
separately. Keep the object count identical across S09 and S10.
To evaluate background scheduling, pass `--idle-build` to **both** build
scenes in a separate capture. Only make and its children use SCHED_IDLE.
Compare against paired default runs and check the object hashes and
elapsed build time before interpreting any input latency change.

For the controlled pipe test, capture 32 consecutive successful runs of
`sched_trace` in one boot with distinct child PIDs. Reserve the trace
controls for this test and check they are restored after each run.
`python3 scene_report.py pipe-wakeups runs.log` pairs the parent's wakeup
with the child's switch by timestamp across per-CPU buffers. Inspect
`valid` (at least 31 of 32), exclusions and earlier switches separately.
The reported delay applies only to these pipe readers.

`python3 -IBu workstation_io.py` runs one warmup and three rounds of Git
restore, Python execution and SQLite readback in disposable directories.
It uses tmpfs on the board and a private ext2 overlay on the marked QEMU
guest. Report the storage type alongside the timings. The tmpfs path
cannot validate durability or estimate SD card throughput.

The EIC7700 counters describe cache maintenance on the native scanout buffer.
With `asterinas.drm_phase_profile`, timing continues after the first 64
submissions. Divide changes in `full_total_ns` and `dirty_total_ns` by changes
in `full_timed` and `dirty_timed`, respectively. A zero denominator means there
is no timing sample. A missing denominator on an older kernel also leaves
steady-state timing unverified.

### Checking desktop recovery

The online desktop session relaunches PCManFM at most once after a crash.
An exit or a replacement during ordinary measurement invalidates the run.
For a host-side, read-only SSH probe, call
`megrez_board_session.run_desktop_probe` **before leaving the boot controller's
UART context**, passing the same reader, a dedicated host command, a binary
log, and `initial=bytes(buffer[ready.end():])` from the read that matched
the ready line. Use an independent SSH connection with bounded remote
commands. Verify the boot ID and original desktop PIDs again at the end of
the observation window. The runner stops its local probe group on a serial
failure and keeps collecting evidence for 90 seconds. Do not send recovery
commands during this interval.

For an already running desktop, record the idle interval after releasing
the boot controller. Use the same lock file as the controller and a fresh
directory outside the checkout. The UART must already be in noncanonical
115200 mode with echo disabled.

```sh
python3 -m tools.riscv.megrez.board.megrez_board_session --observe-running \
    "$UART" --lock "$BOARD_LOCK" --output "$RUN/idle" --seconds 600
```

This mode opens the port read-only and does not change terminal settings.
`serial.raw` preserves the bytes and `receive.tsv` records host wall and
monotonic receive times, byte offsets and sizes. These are host receive
times, not guest event timestamps. The observer keeps a 90-second tail
after a failure marker. A silent line is inconclusive. Independently check
the boot ID and desktop PIDs before and after the interval.

Workstation samples include the guest boot ID. The reducer rejects captures
spanning boots or mixing labelled and unlabelled samples, including warmups.
For older captures without IDs it returns `boot_id: null`. Compare those
only when the boot identity can be established from separate evidence.

For deliberate fault injection use **only a disposable QEMU desktop** with
an isolated writable layer, root on `/dev/vda`, the test marker
`megrez.repaired_qemu=1`, and the updated online session in the boot overlay.
Check the overlay copy, since it can override the rootfs copy.
Install [the guest fixture](../tests/fixtures/desktop_recovery.sh) in
`/run` and run it with `timeout -k 3 105 runuser -u asterinas -- bash /run/desktop_recovery.sh`
after Firefox is ready. Expect one SIGSEGV for the recorded PID, a matching
exit status of 139, one new PCManFM PID, three directory round trips,
unchanged peers and exit status zero. Require clean timed shutdown and a
read-only filesystem check of the detached write layer.
Keep this run separate from performance results.

### Isolated PCManFM navigation

For CRASH-002 use a private daemon even on a supervised desktop. Set HOME,
TMPDIR, XDG_RUNTIME_DIR and the XDG config, cache and data homes to fresh
per-run directories on tmpfs. Run both commands in the same private
`dbus-run-session` as the desktop user. Start `pcmanfm --daemon-mode --profile Asterinas`,
wait for its socket in the private runtime directory and run
`python3 -Bu desktop_scenes.py --directory-pid "$pid" --rounds 4`.
The program checks the daemon command line, the new window's owner and
the active window before sending keys. Check the daemon PID again after
the last window closes, then stop and reap only that daemon. Keep
`S03-private` results separate from the normal S03 series.

The [experimental libfm patch](../debian/rootfs/libfm-defer-icon-scroll.patch)
targets Debian libfm 1.4.0-2. Apply with `patch -p1 --fuzz=0` in an unpacked
source tree and build with GTK 3. Scope LD_LIBRARY_PATH to the test daemon
and verify its mapping of libfm-gtk3.so.4 in /proc before testing.
This patch is not installed by the image builder. A separate list-view
control uses `view_mode=list` in the private profile's [ui] section.

### Native damage and timing comparison

On a supervised idle display, `desktop_scenes.py --windows-only --rounds 4`
runs just S02, S04 and S05. It never starts PCManFM. Its output is a
diagnostic subset and cannot pass the complete workstation gate.

For EIC7700, compare the same release kernel with
`asterinas.dc_exact_damage=0` and `asterinas.dc_exact_damage=1`.
Use `asterinas.drm_phase_profile=1` for timing both runs, then repeat with
timing disabled to measure application latency. The default policy cleans
entire rows for damage at least seven eighths of the display width.
The experimental policy limits those wide clips to intersecting cache
lines and keeps full-frame cleaning for initial display and buffer changes.

Capture `/proc/asterinas_drm_scanout` before and after each scene.
Keep configuration values separate from counter deltas. The report
rejects configuration changes, observed underflow and incomplete native
timing when profiling is enabled. A null `clean_ns` indicates no timed
measurement, even if the kernel timed a few early submissions. Reported
bytes describe requested cache maintenance ranges, not copied pixels.
Use the same physical display, resolution and workload for comparisons.
