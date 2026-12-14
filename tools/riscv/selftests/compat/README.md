# RV64 compatibility probes

Build in the project development container with
`make -C tools/riscv/selftests/compat -j4`.
The default target cross-compiles the regression programs and standalone probes in
`target/rv64-compat`. No target runs a program or installs it in the default
initramfs. The four manifests in `../../ltp/manifests` for fs, mm, sched and
observability-base are optional LTP selections. These standalone programs
do not count towards LTP results.

Run `group_counts` in a disposable guest with procfs and a writable cgroup2
root at `/sys/fs/cgroup`. It verifies short reads and checks the hierarchy
size across nested directory creation, failed removal and cleanup. Pass
`linux` on Linux, where the procfs list may omit v2-only controllers.

Run `inotify_accounts` and `inotify_limits_compat` as root only in an isolated
test guest with private kernel state and writable `/tmp`. They temporarily
change system-wide inotify limits. Keep them separate from desktop sessions.
Check UID accounting, inheritance, concurrent allocation, overflow delivery,
watch reuse and restoration of the original limits.

Run `device_stats` to compare per-CPU IRQ activity with `/proc/stat`.
Pass `linux` for the Linux control. In the disposable Asterinas RAM guest
described below, `device_stats ram` also verifies the diskstats and sysfs
views after 32 reads by four workers. It does not write to any device.

Run `io_stats` as root in a disposable guest with procfs and a private tmpfs
at `/tmp`. Use `linux` for the Linux reference, or no arguments on Asterinas.
The optional `ram` argument requires a new, unmounted Asterinas test RAM disk
with `asterinas.ramdisk_kib=8192` and no MMC mounts. It reads a 4 KiB zero
block from `/dev/ram0` and writes the same zeros back to check byte counts.
Run it before initializing any filesystem on that test device.

Run `thread_diagnostics` as root in a disposable guest with procfs.
Use no arguments on a default Asterinas boot, `enabled` with the
`asterinas.syscall_diag` boot flag, or `linux` for the common blocked-read
checks on Linux. Invoke it by path so that it can execute itself.
The Asterinas checks include permission changes, repeated snapshot reads,
and stale descriptors after exec and exit.

The historical RV64 programs came from the regression trees at 583a7e228 and
c2f864760. Five programs share their sources with the regular regression
tree. The two cross-hart tests have separate executable names for instruction
cache coherence and page access. The others
preserve historical behavior checks, including known failures. In particular
`rseq` and `quotactl` expect ENOSYS on Asterinas. The route namespace test
uses Linux netlink headers directly to avoid a target libnl dependency.
The current `syslog` probe writes 513 records to overrun the 512-record
ring. Keep older results for the 300-write probe separate. Run `trace_pipe`
in an isolated guest with tracing events disabled. It drains the ring.

The current UNIX socket probes check that unprivileged recipients can use
passed descriptors. The historical binaries that expected EPERM reflect a
retired policy. The unbindable mount probe checks that namespace copies
retain the unbindable flag and distinguish locked descendants from ordinary
ones. Keep results for the original executables separate when comparing
branches. The standard network regression `scm_rights_close` checks that
an unread descriptor is released on the last receiver close, including
pre-accept connections and concurrent sends. `rights_probe` checks the
lifetime of unread self-references and cycles across multiple sockets,
including fork, exec, MSG_PEEK and listener handoff.

## Disposable QEMU guests

Use a four-hart RV64 release kernel, a fresh guest root, procfs, sysfs,
writable /tmp and a private ext2 disk mounted at /var/tmp with /ext2 pointing
there. Configure eth0 as 10.0.2.15/24 with gateway 10.0.2.2 on an isolated
user network. Copy the selected binaries to /samples and run as guest root
from /var/tmp. For example, run `timeout -k 1 15 /samples/route_get`.
Pass a new private scratch path to `fsync_smoke`. For `capacity` and
`tmpfs_capacity_compat`, pass a fresh tmpfs mount with size=64k as the
only argument and provide a separate tmpfs on `/dev/shm`. Record the exit status
per case. Treat 77 or an explicit architecture skip as skipped, even if the program
exits successfully. Count timeouts and fatal signals as failures. Record
the kernel digest and keep the console log. Use a fresh guest for each
group of network, signal and IPC diagnostics. Some tests change namespace,
process, or mount state. Do not run these groups on the host or board.

Additional build targets are explicit.

* `faults` builds the four EIO and durability fixtures. Use the separate
  `fault-initrd` target to package them for QEMU.
* `pressure` builds the bounded pressure experiment. Run only in a separate
  guest using `pressure_io --qemu-only`. Exit 2 means the data check passed
  without an observed increase in I/O pressure.
* `perf` builds the syscall, spawn, copy, cache and system inspection tools.
  Use a release build and the same userspace for any performance comparison.

The optional Python rename test in `tests/` needs Python 3, Git and a private
temporary directory. It runs independently of the cross-compiled probes.

### Storage fault tests

Build with `make -C tools/riscv/selftests/compat fault-initrd` in the development
container. Run in an isolated container with QEMU for RV64, OpenSBI,
e2fsprogs, exfatprogs and Python 3. Use a release kernel, a new output
directory and no host device mounts.

```sh
python3 tools/riscv/selftests/compat/fault_gate.py --kernel /path/to/kernel.Image \
    --initrd target/rv64-compat/faults.cpio.gz --out /tmp/storage-results
```

The runner creates temporary image files and attaches only one as vda.
Never boot this initrd on hardware or with a real disk. The runner stops
only its own VM at each cut marker. It saves the input hashes, console logs,
offline checks and payload comparisons. It exits nonzero on any failure.
The file-only cut checks a stronger condition than file fsync guarantees.
Report it separately from the rename followed by directory fsync.
The exFAT verification boot reuses the clean boot's image.

Use the separate `tcp-retry` target to build `tcp_bound_retry` and `ifflags`.
The latter verifies loopback flags, UDP route availability, privilege checks
and namespace isolation using a private interface. Run it as guest root.
For `tcp_bound_retry`, choose one of the following modes.
With no arguments it checks eight loopback connections, active closes and
listener port reuse. The `netns` argument repeats this in eight private
network namespaces with their own loopback interfaces. Run as guest root.
The `retry` argument is for a disposable, instrumented QEMU kernel only.
Fail TCP buffer reservations 1, 5 and 8 in an otherwise idle guest, counting
both receive and transmit buffers. This checks ENOBUFS and reuse of the same
descriptor after failed listen and connect, then the recovery of the
listener after an incoming connection runs out of buffers.

### Optional LTP filesystem and memory probes

After building the pinned musl LTP library as described in
[the LTP guide](../../ltp/README.md), use the same cross-build environment
and run `make -C tools/riscv/selftests/compat ltp-extras`. The target uses
a temporary copy of two files from the LTP 20260529 tag and leaves the
source checkout and frozen syscall packages untouched.

Run `openfile -f10 -t10` in a private temporary directory. The musl build
caps the on-stack array at 8192 files per thread and flushes the result
on normal exit. Require both exit status zero and the TPASS line.
Run `shm_test_tcg16 -l 10 -t 2` in a disposable guest with a time limit.
It chooses 1 to 16 pages per segment instead of 1 to 1000. Check for 20
successful attaches and exit status zero. Report both builds separately
from the standard LTP matrix.
