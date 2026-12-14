# SPDX-License-Identifier: MPL-2.0
"""Bounded RAM benchmark qualification: QEMU, serial audits, comparisons and Git.

Physical staging and watchdog recovery use the reviewed release transaction.
This module never changes a board boot selector. It is also self-contained for
copying into a Debian guest and running the git-status subcommand there.
"""

import argparse
import base64
import csv
import ctypes
import hashlib
import json
import math
import multiprocessing
import os
from pathlib import Path
import re
import select
import shutil
import signal
import statistics
import subprocess
import tempfile
import time
import uuid
import zlib


CASES = {
    "System Call Overhead": (10, True),
    "Pipe Throughput": (10, True),
    "Pipe-based Context Switching": (10, True),
    "Process Creation": (30, False),
    "Execl Throughput": (30, False),
    "File Copy 1024 bufsize 2000 maxblocks": (30, False),
    "File Copy 256 bufsize 500 maxblocks": (30, False),
    "File Copy 4096 bufsize 8000 maxblocks": (30, False),
    "Shell Scripts (1 concurrent)": (60, False),
    "Shell Scripts (8 concurrent)": (60, False),
}


def audit_regression_output(text, expected):
    """Check exact named C regression summaries after a successful process exit.

    Callers must separately require exit status zero. Explicit names and counts
    prevent a truncated run, a duplicate summary, or a different test binary
    from satisfying an aggregate check count.
    """
    if not expected or any(type(count) is not int or count <= 0 for count in expected.values()):
        raise ValueError("Expected positive regression check counts")
    observed = {}
    for line in text.replace("\r", "").splitlines():
        if " summary:" not in line:
            continue
        match = re.fullmatch(r"(test_[A-Za-z0-9_]+) summary: ([0-9]+) tests passed, ([0-9]+) tests failed", line)
        if match is None:
            raise ValueError("Malformed regression summary")
        name, passed, failed = match.groups()
        if name in observed or name not in expected:
            raise ValueError(f"Unexpected or duplicate regression summary: {name}")
        if int(failed) != 0 or int(passed) != expected[name]:
            raise ValueError(f"Regression check count or failure: {name}")
        observed[name] = int(passed)
    if observed != expected:
        raise ValueError("Missing regression summaries")
    return {"cases": len(observed), "checks": sum(observed.values()), "failed": 0}


def load_unixbench(directory, smoke):
    expected = set(list(CASES)[:5]) if smoke else set(CASES)
    iterations = 1 if smoke else 3
    results = {}
    raw = []
    for path in sorted(directory.glob('*.csv')):
        with path.open() as stream:
            reader = csv.DictReader(stream)
            if reader.fieldnames is None or len(reader.fieldnames) != len(expected) + 1 or set(reader.fieldnames) != expected | {'Concurrency'}:
                raise ValueError(path)
            rows = list(reader)
        if not len(rows) == 1:
            raise ValueError(path)
        row = rows[0]
        copies = int(row.pop('Concurrency'))
        if not (copies in [1, 4] and copies not in results):
            raise ValueError(path)
        scores = {name: float(value) for name, value in row.items()}
        if not all((math.isfinite(value) and value > 0 for value in scores.values())):
            raise ValueError('Invalid benchmark result')
        log = path.with_suffix('.log').read_text()
        sections = re.split('\\n#{20,}\\n', log)[1:]
        if not len(sections) == len(expected):
            raise ValueError(path)
        found = set()
        for section in sections:
            title = section.splitlines()[0]
            match = re.fullmatch('(.+) -- (\\d+) (?:copy|copies)', title)
            if not (match and int(match[2]) == copies):
                raise ValueError(title)
            name = match[1]
            if not (name in expected and name not in found):
                raise ValueError('Invalid benchmark result')
            found.add(name)
            seconds, repeat_short = CASES[name]
            repeats = iterations if repeat_short else max(1, (iterations + 1) // 3)
            passes = re.findall('#### Pass (\\d+)', section)
            if not passes == [str(i) for i in range(1, repeats + 1)]:
                raise ValueError((name, passes))
            counts = re.findall('^# COUNT0: ([0-9.eE+-]+)$', section, re.M)
            elapsed = re.findall('^# elapsed: ([0-9.eE+-]+)$', section, re.M)
            statuses = re.findall('^# status: (\\d+)$', section, re.M)
            if not len(counts) == len(elapsed) == len(statuses) == copies * repeats:
                raise ValueError(name)
            if not all((math.isfinite(float(value)) and float(value) > 0 for value in counts)):
                raise ValueError(name)
            if not all((int(value) == 0 for value in statuses)):
                raise ValueError(name)
            if name.startswith('File Copy '):
                # fstime primes I/O and sleeps around the measured copy. Its
                # process wall time is nominally 15 seconds longer than TIME.
                measured = re.findall('^# TIME: ([0-9.eE+-]+)$', section, re.M)
                if not len(measured) == copies * repeats:
                    raise ValueError((name, measured))
                if not all((seconds * 0.85 <= float(value) <= seconds * 1.5 for value in measured)):
                    raise ValueError((name, measured))
                if not all((seconds + 15 <= float(value) <= (seconds + 15) * 1.5 for value in elapsed)):
                    raise ValueError((name, elapsed))
            elif not all((seconds * 0.85 <= float(value) <= seconds * 1.5 for value in elapsed)):
                raise ValueError((name, elapsed))
            score = re.findall('^>>>> score: ([0-9.eE+-]+)$', section, re.M)
            if not (len(score) == 1 and abs(float(score[0]) - scores[name]) <= 0.051):
                raise ValueError((name, score, scores[name]))
            raw.append({'case': name, 'copies': copies, 'repeats': repeats, 'count': [float(value) for value in counts], 'elapsed_seconds': [float(value) for value in elapsed], 'score': float(score[0])})
        results[copies] = scores
    if not set(results) == ({1} if smoke else {1, 4}):
        raise ValueError(directory)
    return {'scores': results, 'raw': raw}

def audit_serial(serial: Path, output: Path, *, board=False, require_pwd=True):
    if serial.stat().st_size > 128 * 1024 * 1024:
        raise ValueError("Serial log exceeds the 128 MiB audit limit")
    raw = serial.read_bytes()
    text = re.sub(b'\\x1b\\[[0-?]*[ -/]*[@-~]', b'', raw).replace(b'\r', b'').decode(errors='replace')
    for failure in ['Kernel panic', 'Uncaught panic', 'Heap allocation error', 'UNIXBENCH_DONE passed=0', 'EMBENCH_CHILD_AFFINITY_FAIL', 'EMBENCH_TOTAL_TIMEOUT']:
        if failure in text:
            raise ValueError(failure)
    markers = ['UNIXBENCH_RAM_ONLY_CONFIRMED', 'UNIXBENCH_PERL_MODULES_PASS', 'UNIXBENCH_PHASE_END name=modules passed=1', 'UNIXBENCH_TIMEOUT_CLEANUP_PASS', 'EMBENCH_RAM_ONLY_CONFIRMED', 'EMBENCH_READY settle_seconds=15', 'EMBENCH_DONE total=57 failed=0', 'UNIXBENCH_PHASE_END name=embench passed=1', 'UNIXBENCH_READY settle_seconds=15', 'UNIXBENCH_PHASE_END name=copies-1 passed=1', 'UNIXBENCH_PHASE_END name=copies-4 passed=1', 'UNIXBENCH_DONE passed=1', 'UNIXBENCH_RAM_REBOOT']
    if require_pwd:
        markers.insert(markers.index('UNIXBENCH_PHASE_END name=modules passed=1'), 'UNIXBENCH_EXTERNAL_PWD_PASS')
    if board:
        markers = ['BENCH_KERNEL_VERIFIED', 'BENCH_INITRAMFS_VERIFIED', 'BENCH_DTB_VERIFIED', 'MEGREZ_TRIAL_WATCHDOG_ARMED'] + markers + ['Hit any key to stop autoboot']
    pos = 0
    for marker in markers:
        found = text.find(marker, pos)
        if found < 0:
            raise ValueError(marker)
        pos = found + len(marker)
    tokens = list(re.finditer('EMBENCH_RUN ([\\w-]+) sample=(\\d+)|EMBENCH_TIMING_NS=(\\d+)|EMBENCH_END ([\\w-]+) sample=(\\d+) passed=(\\d+) status=(\\d+)', text))
    if not len(tokens) == 171:
        raise ValueError(len(tokens))
    samples = {}
    for offset in range(0, len(tokens), 3):
        start, timing, end = tokens[offset:offset + 3]
        name, repeat = (start[1], start[2])
        if not (name and name == end[4] and (repeat == end[5]) and (end[6] == '1') and (end[7] == '0')):
            raise ValueError('Invalid benchmark result')
        values = samples.setdefault(name, [])
        if not (int(repeat) == len(values) + 1 and timing[3] and (int(timing[3]) > 0)):
            raise ValueError('Invalid benchmark result')
        values.append(int(timing[3]))
    if not (len(samples) == 19 and all((len(values) == 3 for values in samples.values()))):
        raise ValueError('Invalid benchmark result')
    files = list(re.finditer('UNIXBENCH_FILE_BEGIN name=([^ \\n]+) size=(\\d+) crc=([0-9a-f]{8})\\n([A-Za-z0-9+/=\\n]*)UNIXBENCH_FILE_END', text))
    if not len(files) == 8:
        raise ValueError(len(files))

    if text.count('UNIXBENCH_FILE_BEGIN') != len(files) or text.count('UNIXBENCH_FILE_END') != len(files):
        raise ValueError('Malformed or truncated exported file')
    manifest = {}
    decoded = {}
    for item in files:
        name = item[1]
        if not re.fullmatch(r'[A-Za-z0-9_.-]+', name) or name in {'.', '..'} or name in manifest:
            raise ValueError('Invalid benchmark result')
        data = base64.b64decode(item[4].replace('\n', ''), validate=True)
        if not (len(data) == int(item[2]) and zlib.crc32(data) == int(item[3], 16)):
            raise ValueError('Invalid benchmark result')
        decoded[name] = data
        manifest[name] = {'bytes': len(data), 'sha256': hashlib.sha256(data).hexdigest()}
    phases = [dict(zip(['name', 'passed', 'timeout', 'status', 'uptime', 'free_kb'], match)) for match in re.findall('UNIXBENCH_PHASE_END name=(\\S+) passed=(\\d+) timeout=(\\d+) status=(\\d+) uptime=([\\d.]+) free_kb=(-?\\d+)', text)]
    if not [phase['name'] for phase in phases] == ['modules', 'timeout-cleanup', 'embench', 'copies-1', 'copies-4']:
        raise ValueError('Invalid benchmark result')
    if not all((phase['passed'] == '1' for phase in phases)):
        raise ValueError('Invalid benchmark result')
    if not all((phase['timeout'] == '0' and phase['status'] == '0' for phase in phases if phase['name'] != 'timeout-cleanup')):
        raise ValueError('Invalid benchmark result')
    cleanup = phases[1]
    if not (cleanup['timeout'] == '1' and cleanup['status'] == '9'):
        raise ValueError('Invalid benchmark result')
    report = {'passed': True, 'kind': 'engineering-diagnostic', 'serial_sha256': hashlib.sha256(raw).hexdigest(), 'embench_samples_ns': samples, 'embench_median_ns': {k: statistics.median(v) for k, v in samples.items()}, 'unixbench_files': manifest, 'phases': phases}
    output.mkdir(exist_ok=False)
    for name,data in decoded.items():
        (output/name).write_bytes(data)
    (output/'audit.json').write_text(json.dumps(report,indent=2)+'\n')
    return report

def git(arguments, root):
    return subprocess.check_output(["git", "-c", "core.fsmonitor=false", "-c",
                                    "core.hooksPath=/dev/null", *arguments], cwd=root,
                                   stderr=subprocess.STDOUT, timeout=20)

def worker(cpu, root, pipe):
    try:
        # Keep Git grandchildren in a group owned by this worker so a failed
        # barrier or sample timeout also cleans an in-flight Git command.
        os.setsid()
        os.sched_setaffinity(0, {cpu})
        libc = ctypes.CDLL(None)
        libc.sched_getcpu.restype = ctypes.c_int
        entered_cpu = libc.sched_getcpu()
        expected = git(["status", "--porcelain=v1", "--untracked-files=all"], root)
        required = (b" M src00/file0000.txt\n M src08/file0513.txt\n"
                    b" M src16/file1027.txt\n?? new.txt\n")
        if expected != required or os.sched_getaffinity(0) != {cpu} or entered_cpu != cpu:
            raise RuntimeError("Fixture output or child affinity differs")
        pipe.send("ready")
        if not pipe.poll(25) or pipe.recv() != "start":
            raise TimeoutError("Parent barrier did not start")
        start = time.monotonic_ns()
        for _ in range(10):
            if git(["status", "--porcelain=v1", "--untracked-files=all"], root) != expected:
                raise RuntimeError("Git status output changed")
        elapsed = time.monotonic_ns() - start
        exited_cpu = libc.sched_getcpu()
        if exited_cpu != cpu:
            raise RuntimeError("Git worker escaped its assigned CPU")
        pipe.send(dict(cpu=cpu, ns=elapsed, statuses=10,
                       entered_cpu=entered_cpu, exited_cpu=exited_cpu,
                       output_sha256=hashlib.sha256(expected).hexdigest()))
    except BaseException as error:
        pipe.send(dict(error=repr(error)))
        raise
    finally:
        pipe.close()

def receive(pipe):
    if not pipe.poll(30):
        raise TimeoutError("Git worker exceeded deadline")
    return pipe.recv()

def sample(cpus, roots, repeat):
    children, pipes = [], []
    try:
        for cpu, root in zip(cpus, roots):
            parent, child = multiprocessing.Pipe()
            process = multiprocessing.Process(target=worker, args=(cpu, root, child))
            children.append(process)
            pipes.append(parent)
            process.start()
            child.close()
        if any(receive(pipe) != "ready" for pipe in pipes):
            raise RuntimeError("Git worker failed before barrier")
        start = time.monotonic_ns()
        for pipe in pipes:
            pipe.send("start")
        rows = [receive(pipe) for pipe in pipes]
        elapsed = time.monotonic_ns() - start
        for process in children:
            process.join(5)
            if process.exitcode != 0:
                raise RuntimeError("Git worker failed to exit successfully")
        if any("error" in row for row in rows):
            raise RuntimeError(str(rows))
        return dict(copies=len(cpus), repeat=repeat, elapsed_ns=elapsed,
                    statuses_per_sec=10 * len(cpus) * 1e9 / elapsed, workers=rows)
    finally:
        for process in children:
            # A reaped PID may already identify somebody else's process group.
            # Signal only an owned, unreaped child, before joining it.
            if process.pid is not None and process.exitcode is None:
                try:
                    os.killpg(process.pid, signal.SIGTERM)
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    if process.exitcode is None:
                        process.kill()
                process.join(3)
        for pipe in pipes:
            pipe.close()

def require_ram(path):
    path = path.resolve(strict=True)
    mounts = []
    for line in Path("/proc/mounts").read_text().splitlines():
        fields = line.split()
        mount = Path(fields[1].replace("\\040", " ").replace("\\134", "\\"))
        if path.is_relative_to(mount):
            mounts.append((len(mount.parts), fields[2]))
    if not mounts or max(mounts)[1] not in {"tmpfs", "ramfs"}:
        raise ValueError("Workload directory must reside on tmpfs or ramfs")

def git_main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--parent", type=Path, default=Path("/run"))
    args = parser.parse_args(argv)
    require_ram(args.parent)
    cpus = sorted(os.sched_getaffinity(0))[:4]
    if len(cpus) != 4:
        raise ValueError("Four available CPUs are required")
    with tempfile.TemporaryDirectory(prefix="git-status-", dir=args.parent) as directory:
        base = Path(directory)
        root = base / "0"
        root.mkdir()
        for i in range(2048):
            file = root / f"src{i // 64:02d}/file{i:04d}.txt"
            file.parent.mkdir(exist_ok=True)
            file.write_text("tracked source fixture\n" * 4)
        git(["init", "-q"], root)
        git(["add", "."], root)
        git(["-c", "user.name=Benchmark", "-c", "user.email=benchmark@localhost",
             "commit", "-qm", "fixture"], root)
        for i in [0, 513, 1027]:
            (root / f"src{i // 64:02d}/file{i:04d}.txt").write_text("modified source fixture\n")
        (root / "new.txt").write_text("untracked fixture\n")
        roots = [root]
        for i in range(1, 4):
            roots.append(base / str(i))
            shutil.copytree(root, roots[-1])
        print(json.dumps(dict(kind="engineering-diagnostic", files=2048, statuses_per_worker=10,
                              repetitions=3, git_version=git(["--version"], root).decode().strip(),
                              cpus=cpus)), flush=True)
        for copies in [1, 4]:
            for repeat in range(1, 4):
                print(json.dumps(sample(cpus[:copies], roots[:copies], repeat)), flush=True)
    print("GIT_WORKLOAD_PASS", flush=True)

def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()

def write_json(path, data):
    path.write_text(json.dumps(data, indent=2) + "\n")

def compare(linux, asterinas):
    systems = {name: load_unixbench(path, False)
               for name, path in [("linux", linux), ("asterinas", asterinas)]}
    embench = {}
    for name, path in [("linux", linux), ("asterinas", asterinas)]:
        audit = json.loads((path / "audit.json").read_text())
        if not audit.get("passed"):
            raise ValueError(f"Failed audit: {path}")
        for filename, info in audit["unixbench_files"].items():
            if Path(filename).name != filename or digest(path / filename) != info["sha256"]:
                raise ValueError(f"Changed raw file: {filename}")
        samples = audit["embench_samples_ns"]
        if len(samples) != 19 or any(len(values) != 3 or any(
                not isinstance(value, int) or value <= 0 for value in values)
                for values in samples.values()):
            raise ValueError("Incomplete Embench samples")
        medians = {case: statistics.median(values) for case, values in samples.items()}
        if medians != audit["embench_median_ns"]:
            raise ValueError("Embench summary differs from samples")
        embench[name] = medians
    if embench["linux"].keys() != embench["asterinas"].keys():
        raise ValueError("Embench workloads differ")
    cpu_rows = []
    for case, linux_ns in embench["linux"].items():
        asterinas_ns = embench["asterinas"][case]
        if not all(math.isfinite(v) and v > 0 for v in [linux_ns, asterinas_ns]):
            raise ValueError("Invalid Embench timing")
        cpu_rows.append(dict(case=case, linux_ns=linux_ns, asterinas_ns=asterinas_ns,
                             speed_ratio_asterinas_over_linux=linux_ns / asterinas_ns))
    rows = []
    for copies, scores in systems["linux"]["scores"].items():
        for case, linux_score in scores.items():
            asterinas_score = systems["asterinas"]["scores"][copies][case]
            rows.append(dict(case=case, copies=copies, linux=linux_score,
                             asterinas=asterinas_score,
                             throughput_ratio_asterinas_over_linux=asterinas_score / linux_score))
    return dict(passed=True, kind="engineering-diagnostic", unixbench_version="6.0.1",
                upstream_full_index=None, cases=rows, systems=systems, embench=cpu_rows,
                embench_geomean_speed_ratio=math.exp(sum(math.log(r["speed_ratio_asterinas_over_linux"])
                                                       for r in cpu_rows) / len(cpu_rows)),
                limitations=["Selected 10 UnixBench cases, not the upstream full index.",
                             "-i 3 uses three short iterations and one long iteration.",
                             "QEMU TCG and physical board results must remain separate."])

def bounded_guest(command, serial, seconds):
    """Retain serial output and reap the guest on every exit, including timeout."""
    with serial.open("xb") as log:
        with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as guest:
            try:
                deadline = time.monotonic() + seconds
                tail = b""
                while True:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        raise subprocess.TimeoutExpired(command, seconds)
                    if select.select([guest.stdout], [], [], min(1, remaining))[0]:
                        block = guest.stdout.read1(65536)
                        if not block:
                            break
                        log.write(block)
                        log.flush()
                        tail = tail[-128:] + block
                        if any(marker in tail for marker in [b"Kernel panic", b"Uncaught panic",
                                                             b"Heap allocation error",
                                                             b"UNIXBENCH_DONE passed=0"]):
                            raise RuntimeError(f"Guest failure; see {serial}")
                    elif guest.poll() is not None:
                        break
                guest.wait(timeout=max(0.01, deadline - time.monotonic()))
                if guest.returncode:
                    raise RuntimeError(f"Guest exited {guest.returncode}; see {serial}")
            finally:
                if guest.poll() is None:
                    guest.terminate()
                    try:
                        guest.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        guest.kill()
                        guest.wait(timeout=5)

def guest_matrix(args):
    cpus = {int(x) for x in args.host_cpus.split(",")}
    if len(cpus) < 4 or not cpus <= os.sched_getaffinity(0):
        raise ValueError("Require at least four available homogeneous host CPUs")
    os.sched_setaffinity(0, cpus)
    write_json(Path("/out/host.json"), dict(cpus=sorted(cpus), topology=subprocess.check_output(
        ["lscpu", "-e=CPU,CORE,SOCKET,MAXMHZ"], text=True)))
    for system in ["linux", "asterinas"]:
        command = ["qemu-system-riscv64", "-machine", "virt", "-accel", "tcg,thread=multi",
                   "-cpu", "rv64,svpbmt=true,zkr=true,sstc=false", "-smp", "4", "-m", "1100M",
                   "-device", "qemu-xhci,id=xhci", "-device", "usb-kbd,bus=xhci.0",
                   "-nographic", "-monitor", "none", "-no-reboot", "-kernel", f"/inputs/{system}.Image",
                   "-initrd", "/inputs/initramfs.cpio", "-append",
                   f"console=ttyS0 init=/init rdinit=/init loglevel=4 unixbench.mode={args.mode} benchmark.embench=1"]
        write_json(Path(f"/out/{system}-command.json"), command)
        serial = Path(f"/out/{system}-serial.log")
        bounded_guest(command, serial, 1500 if args.mode == "full" else 90)
        if args.mode == "full":
            audit_serial(serial, Path(f"/out/{system}-results"))
        else:
            text = serial.read_text().replace("\r", "")
            position = 0
            for marker in ["UNIXBENCH_RAM_ONLY_CONFIRMED", "UNIXBENCH_PERL_MODULES_PASS",
                           "UNIXBENCH_EXTERNAL_PWD_PASS", "UNIXBENCH_PHASE_END name=modules passed=1 timeout=0 status=0",
                           "UNIXBENCH_DONE passed=1", "UNIXBENCH_RAM_REBOOT"]:
                found = text.find(marker, position)
                if found < 0:
                    raise ValueError(f"Missing preflight marker: {marker}")
                position = found + len(marker)
            write_json(Path(f"/out/{system}-preflight.json"), dict(passed=True, mode="preflight",
                                                                 serial_sha256=digest(serial)))
        print(f"QEMU_{system.upper()}_AUDITED", flush=True)
    if args.mode == "full":
        write_json(Path("/out/comparison.json"), compare(Path("/out/linux-results"), Path("/out/asterinas-results")))

def qemu(args):
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", args.image):
        raise ValueError("Use an explicit local Docker image SHA256")
    paths = {"linux.Image": args.linux.resolve(strict=True),
             "asterinas.Image": args.asterinas.resolve(strict=True),
             "initramfs.cpio": args.initramfs.resolve(strict=True)}
    if not all(p.is_file() for p in paths.values()):
        raise ValueError("Inputs must be regular files")
    source = args.source_manifest.resolve(strict=True)
    source_data = json.loads(source.read_text())
    if source_data.get("kernel_sha256") != digest(paths["asterinas.Image"]):
        raise ValueError("Source manifest does not identify this Asterinas image")
    if source_data.get("release") is not True and not str(source_data.get("profile", "")).lower().startswith("release"):
        raise ValueError("Source manifest must identify a release build")
    # Docker would silently create an empty volume on a misspelled name.
    subprocess.run(["docker", "volume", "inspect", args.nix_volume],
                   check=True, stdout=subprocess.DEVNULL, timeout=15)
    root = Path(__file__).resolve().parents[3]
    out = args.output.resolve()
    if out.is_relative_to(root) or out.is_relative_to("/tmp") or "target" in out.parts:
        raise ValueError("Retain evidence outside the repository, /tmp and target")
    # Avoid accidentally benchmarking alongside another RISC-V guest.
    probe = subprocess.run(["pgrep", "-f", "(^|/)qemu-system-riscv64( |$)"], capture_output=True)
    if probe.returncode != 1:
        raise RuntimeError("Another RISC-V QEMU is running, or process inspection failed")
    out.mkdir(parents=True, exist_ok=False)
    provenance = dict(kind="engineering-diagnostic", image=args.image, host_cpus=args.host_cpus, mode=args.mode,
                      source_manifest=dict(path=str(source), sha256=digest(source), data=source_data),
                      started_unix=time.time(), inputs={name: dict(path=str(path), bytes=path.stat().st_size,
                      sha256=digest(path)) for name, path in paths.items()})
    write_json(out / "inputs.json", provenance)
    name = "megrez-qualify-" + uuid.uuid4().hex[:12]
    command = ["docker", "run", "--rm", "--name", name, "--network=none", "--read-only",
               "--tmpfs", "/tmp", "--user", f"{os.getuid()}:{os.getgid()}",
               "--workdir", "/out",
               "-v", f"{root}:/repo:ro", "-v", f"{out}:/out", "-v", f"{args.nix_volume}:/nix:ro"]
    for filename, path in paths.items():
        command += ["-v", f"{path}:/inputs/{filename}:ro"]
    command += [args.image, "python3", "/repo/tools/riscv/rt", "perf-qualify", "_guest",
                "--host-cpus", args.host_cpus, "--mode", args.mode]
    write_json(out / "docker-command.json", command)
    passed = False
    try:
        with (out / "controller.log").open("xb") as log:
            subprocess.run(command, stdout=log, stderr=subprocess.STDOUT,
                           timeout=3100 if args.mode == "full" else 230, check=True)
        passed = True
    finally:
        cleanup = subprocess.run(["docker", "rm", "-f", name], capture_output=True, timeout=20)
        write_json(out / "result.json", dict(passed=passed, kind="engineering-diagnostic",
                   cleanup_returncode=cleanup.returncode, finished_unix=time.time()))

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    audit = sub.add_parser("audit", help="Validate a full serial log and export CRC-checked raw files")
    audit.add_argument("serial", type=Path)
    audit.add_argument("output", type=Path)
    audit.add_argument("--board", action="store_true")
    comp = sub.add_parser("compare", help="Compare two audited result directories")
    comp.add_argument("--linux", type=Path, required=True)
    comp.add_argument("--asterinas", type=Path, required=True)
    comp.add_argument("--output", type=Path, required=True)
    run = sub.add_parser("qemu", help="Run both systems in pinned Docker, one guest at a time")
    for name in ["linux", "asterinas", "initramfs", "output"]:
        run.add_argument("--" + name, type=Path, required=True)
    run.add_argument("--image", required=True)
    run.add_argument("--nix-volume", required=True)
    run.add_argument("--host-cpus", required=True)
    run.add_argument("--source-manifest", type=Path, required=True)
    run.add_argument("--mode", choices=["preflight", "full"], default="full")
    guest = sub.add_parser("_guest", help="Internal Docker worker")
    guest.add_argument("--host-cpus", required=True)
    guest.add_argument("--mode", choices=["preflight", "full"], required=True)
    git = sub.add_parser("git-status", help="Run the bounded real Git workload inside a Debian guest")
    git.add_argument("--parent", type=Path, default=Path("/run"))
    args = parser.parse_args()
    if args.command == "audit":
        audit_serial(args.serial, args.output, board=args.board)
    elif args.command == "compare":
        write_json(args.output, compare(args.linux, args.asterinas))
    elif args.command == "qemu":
        qemu(args)
    elif args.command == "git-status":
        git_main(["--parent", str(args.parent)])
    else:
        guest_matrix(args)

if __name__ == "__main__":
    main()
