# RV64 compatibility probes

Build in the project development container with
`make -C tools/riscv/selftests/compat -j4`.
The default target builds 70 regression programs and ten standalone probes in
`target/rv64-compat`. No target runs a program or installs it in the default
initramfs. The four manifests in `../../ltp/manifests` for fs, mm, sched and
observability-base are optional LTP selections. These standalone programs
do not count towards LTP results.

The RV64 programs came from the regression tree at 583a7e228. Five also
run in the regular regression tree and share that source. The others
preserve historical behavior checks, including known failures. In particular
`rseq` and `quotactl` expect ENOSYS on Asterinas. The route namespace test
uses Linux netlink headers directly to avoid a target libnl dependency.

## Disposable QEMU guests

Use a four-hart RV64 release kernel, a fresh guest root, procfs, sysfs,
writable /tmp and a private ext2 disk mounted at /var/tmp with /ext2 pointing
there. Configure eth0 as 10.0.2.15/24 with gateway 10.0.2.2 on an isolated
user network. Copy the selected binaries to /samples and run as guest root
from /var/tmp. For example, run `timeout -k 1 15 /samples/route_get`.
Pass a new private scratch path to `fsync_smoke`. Record the exit status
per case. Treat 77 as skipped, timeouts and signals as failures. Record
the kernel digest and keep the console log. Use a fresh guest for each
group of network, signal and IPC diagnostics. Some tests change namespace,
process, or mount state. Do not run these groups on the host or board.

Additional build targets are explicit.

* `faults` builds the four EIO and durability fixtures. They need a separate
  fault-injection harness and disposable filesystems.
* `pressure` builds the bounded pressure experiment. Run only in a separate
  guest using `pressure_io --qemu-only`. Exit 2 means the data check passed
  without an observed increase in I/O pressure.
* `perf` builds the syscall, spawn, copy, cache and system inspection tools.
  Use a release build and the same userspace for any performance comparison.

The optional Python rename test in `tests/` needs Python 3, Git and a private
temporary directory. It runs independently of the cross-compiled probes.
