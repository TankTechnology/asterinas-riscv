# T1-A Protocol and Frozen Gate Rules (frozen before 1024 baseline)

This protocol is committed before the 1024-item syscall baseline runs and before
any group root-cause fixes for the 1024 suite. T1-B and T1-C are not opened here.

## 1. Named three LTP items (completed gate)

- Items: `sched_getattr01`, `sched_setattr01`, `mmap18`.
- Kernel commit `9fe0d14076ee8469d6ec1f533f47e46f97b5b959` (short `9fe0d1407`),
  image sha256 `2eabe116f934bfd94fbe078cfb21d0fc7016f2db96dadaf6d8b2323fb5c4b66e`.
- QEMU and Megrez board must both report `PASS` for all three with zero
  `FAIL`/`TCONF`/`CRASH`/`TIMEOUT`, and board health must be 10/10 `ALL PASS`.

## 2. Frozen 1024-item syscall manifest

- Suite name: `syscalls1024`, enabled list
  `tools/riscv/ltp/manifests/syscalls1024-t1a.txt` (1024 tag names, one per line,
  sorted alphabetically).
- Source: LTP `20260529`, commit `3a64d78f58bdceba93ed321e91215fb969a047ed`,
  `runtest/syscalls` sha256 recorded in the baseline snapshot.
- Result-independent deterministic selection rule:
  1. Pool `P` = tags in `runtest/syscalls` whose test binary exists in LTP stage
     (`target/ltp/stage/opt/ltp/testcases/bin`), 1490 tags.
  2. Core `C` = the 768 runnable tags of `syscalls-m27.txt` present in `P`.
  3. Extension `E` = first 256 tags of `P \ C` ordered by
     `(sha256("t1a-syscalls1024:" + tag).hexdigest(), tag)`.
  4. Final enabled list = sorted `C ∪ E`, exactly 1024 unique tags.
- Selected runtest manifest sha256 (must match `ltp_manifest.py select` output):
  recorded in `package.json` / freeze commit message and verified in baseline.
  Expected selected = 1024, expected unavailable = 0.
- The manifest may not be edited after baseline. Tests may not be moved to
  `TCONF` by test-harness or LTP-option changes; `TCONF` sets are frozen from
  baseline and post-fix `TCONF` must be a subset of baseline `TCONF`.

## 3. Kernel and execution environment for 1024 baseline and final runs

- Baseline kernel commit: `9fe0d14076ee8469d6ec1f533f47e46f97b5b959` (the named-3
  commit). Freeze-only commits touch only manifest/tool/doc files and do not
  change the kernel image.
- QEMU: `rt ltp-run build --suite syscalls1024 --skip-compile`, then
  `rt ltp-run run --kernel <image> --suite syscalls1024 --smp 4 --skip-build --baseline --boot-timeout 3600 --run-id <unique>`.
  Suite runner defaults (`LTP_PER_TEST_TIMEOUT` default 300, `LTP_TIMEOUT_MUL` default 8).
- Board (Megrez): byte-identical stripped test binaries, helper binaries, and
  `libltp.so` from `target/ltp/rootfs` packed into an isolated bundle under
  `/data/ltp-1024` with a runner built from `ltp_runner.c` using that bundle's
  `BIN_DIR` and `LD_LIBRARY_PATH` (system `/opt/ltp` is not mutated).
  Parameters fixed for baseline and final:
  `LTP_PER_TEST_TIMEOUT=60 LTP_TIMEOUT_MUL=4`, outer `timeout -s KILL 3600`.
- QEMU and board are both run for baseline and final. The numeric pass targets
  apply to the QEMU 1024 suite; board runs are also evaluated against the same
  numeric targets and recorded side-by-side, with mandatory board health 10/10
  and no boot-id change during the suite.

## 4. 1024 LTP acceptance metrics (per environment)

Counts come from `parse_ltp_serial` / suite `result.json` over the frozen 1024
manifest (PASS/FAIL/TCONF/CRASH/TIMEOUT mutually exclusive):

- `PASS >= 900`
- `PASS / (PASS + FAIL) >= 0.96`
- `CRASH == 0` and `TIMEOUT == 0` (and suite boot completed / infrastructure pass)
- `TCONF_final ⊆ TCONF_baseline` (name set subset per environment)

## 5. Performance freeze and acceptance

Baseline kernel `9fe0d1407` is measured on an otherwise-idle board
(`load1 < 0.5` before each run), repeated 3 times; the final kernel is measured
the same way (3 runs, load `< 0.5` before each run).

1. LMBench 50-item identical suite (`/opt/lmbench/run_identical_suite.py`):
   - Per-item median across the 3 runs (identical `BENCH`/`LMB` field parser for
     baseline and final).
   - Direction: items from `microbench_ns_lower_better` and `latency_us_lower_better`
     are lower-better; items from `bandwidth_mbps_higher_better` are higher-better
     (per `lmbench-current-20261227/comparison.json`).
   - Per-item linear regression: lower-better `(final/base - 1) * 100`,
     higher-better `(1 - final/base) * 100`.
   - Gate: every one of the 50 items has regression `<= 5.0%`.
2. Workstation microbench (`/data/w1-gate/workstation_bench.py --micro ...`):
   - Per-key median across 3 runs for `getpid_ns`, `stat_ns`, `fork_exec_wait_ns`,
     `pipe_pingpong_ns`, `mmap_fault_ns` (all lower-better), and `make_j4_wall_ms`
     (lower-better).
   - Gate: per-key regression `(final/base - 1) * 100 <= 5.0%` for all six keys,
     plus aggregate `micro_geomean_speedup >= 1.53` and
     `make_j4_reduction_pct >= baseline_median_reduction_pct - 0.5` (and in any
     case `>= 20.5%`, preserving the ~21% make -21% reduction).
