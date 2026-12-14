#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0

"""Check standard perf symbols and calibrate bounded software sampling.

Run in a guest, with the matching PIE, ET_EXEC and DSO fixtures built from
observe_workload.c. All output stays in a newly created result directory.
"""

from __future__ import annotations

import argparse
from collections import Counter
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import shutil
import statistics
import struct
import subprocess
import sys
from typing import Iterable


TRACE_RE = re.compile(
    r"\[\s*\d+\]\s+(?P<pid>\d+)/(?P<tid>\d+)\s+profile:sample:\s+"
    r"pc=(?P<pc>0x[0-9a-fA-F]+)\s+user"
)
MAPS_RE = re.compile(
    r"^(?P<start>[0-9a-fA-F]+)-(?P<end>[0-9a-fA-F]+)\s+"
    r"(?P<perms>[rwxps-]+)\s+(?P<offset>[0-9a-fA-F]+)\s+"
    r"\S+\s+\d+\s*(?P<path>.*)$"
)
MAX_CALIBRATION_SPREAD = 0.05


@dataclass(frozen=True)
class Sample:
    pid: int
    tid: int
    pc: int


@dataclass(frozen=True)
class Mapping:
    start: int
    end: int
    perms: str
    offset: int
    path: str

    def contains(self, pc: int) -> bool:
        return self.start <= pc < self.end

    def file_offset(self, pc: int) -> int:
        # Translate to the file offset first. PT_LOAD supplies the remaining
        # offset-to-ELF-address translation (essential for ET_EXEC binaries).
        return pc - (self.start - self.offset)


def parse_trace(text: str) -> list[Sample]:
    samples: list[Sample] = []
    for match in TRACE_RE.finditer(text):
        samples.append(
            Sample(
                pid=int(match.group("pid")),
                tid=int(match.group("tid")),
                pc=int(match.group("pc"), 16),
            )
        )
    return samples


def parse_maps(text: str) -> list[Mapping]:
    mappings: list[Mapping] = []
    for line in text.splitlines():
        match = MAPS_RE.match(line.strip())
        if not match:
            continue
        path = match.group("path").strip()
        if not path.startswith("/"):
            continue
        mappings.append(
            Mapping(
                start=int(match.group("start"), 16),
                end=int(match.group("end"), 16),
                perms=match.group("perms"),
                offset=int(match.group("offset"), 16),
                path=path,
            )
        )
    return mappings


def locate(mappings: Iterable[Mapping], pc: int) -> Mapping | None:
    for mapping in mappings:
        if mapping.contains(pc) and "x" in mapping.perms:
            return mapping
    return None


class Symbolizer:
    def __init__(self) -> None:
        self.tool = shutil.which("addr2line")
        self.style = "addr2line"
        if not self.tool:
            self.tool = shutil.which("llvm-symbolizer")
            self.style = "llvm-symbolizer"
        self.cache: dict[tuple[str, int], str | None] = {}
        self.segments: dict[str, list[tuple[int, int, int]]] = {}

    @property
    def available(self) -> bool:
        return self.tool is not None

    def lookup(self, path: str, file_offset: int) -> str | None:
        key = (path, file_offset)
        if key in self.cache:
            return self.cache[key]
        if not self.tool:
            self.cache[key] = None
            return None

        address = self.elf_address(path, file_offset)
        if address is None:
            self.cache[key] = None
            return None

        if self.style == "addr2line":
            command = [self.tool, "-f", "-C", "-e", path, hex(address)]
        else:
            command = [self.tool, "--functions", "--demangle", "-e", path, hex(address)]
        try:
            result = subprocess.run(
                command, capture_output=True, text=True, timeout=20, check=False
            )
        except (OSError, subprocess.TimeoutExpired):
            self.cache[key] = None
            return None

        lines = [line.strip() for line in result.stdout.splitlines() if line.strip()]
        if result.returncode != 0 or not lines:
            self.cache[key] = None
            return None
        symbol = lines[0]
        if symbol.startswith("??"):
            symbol = None
        self.cache[key] = symbol
        return symbol

    def elf_address(self, path: str, offset: int) -> int | None:
        if path not in self.segments:
            segments = []
            try:
                with Path(path).open("rb") as stream:
                    header = stream.read(64)
                    if header[:6] == b"\x7fELF\x02\x01" and len(header) == 64:
                        phoff = struct.unpack_from("<Q", header, 32)[0]
                        entsize, count = struct.unpack_from("<HH", header, 54)
                        if entsize == 56 and count <= 1024:
                            stream.seek(phoff)
                            for _ in range(count):
                                entry = stream.read(56)
                                if len(entry) != 56:
                                    break
                                kind, flags, start, addr, _, size, _, _ = struct.unpack("<II6Q", entry)
                                if kind == 1 and flags & 1:
                                    segments.append((start, addr, size))
            except (OSError, OverflowError, ValueError):
                pass
            self.segments[path] = segments
        for start, addr, size in self.segments[path]:
            if start <= offset < start + size:
                return addr + offset - start
        return None


def load_maps(
    pid: int, *, maps_dir: Path | None, proc_root: Path
) -> list[Mapping] | None:
    if maps_dir is not None:
        path = maps_dir / f"{pid}.maps"
        if not path.is_file():
            return None
        return parse_maps(path.read_text(errors="replace"))

    path = proc_root / str(pid) / "maps"
    if not path.is_file():
        return None
    return parse_maps(path.read_text(errors="replace"))


def symbolize(
    samples: Iterable[Sample],
    *,
    maps_dir: Path | None,
    proc_root: Path,
) -> Counter[tuple[int, str]]:
    symbolizer = Symbolizer()
    counts: Counter[tuple[int, str]] = Counter()
    maps_cache: dict[int, list[Mapping] | None] = {}

    for sample in samples:
        if sample.pid not in maps_cache:
            maps_cache[sample.pid] = load_maps(
                sample.pid, maps_dir=maps_dir, proc_root=proc_root
            )
        mappings = maps_cache[sample.pid]
        if not mappings:
            counts[(sample.pid, "<no maps>")] += 1
            continue

        mapping = locate(mappings, sample.pc)
        if mapping is None:
            counts[(sample.pid, "<no mapping>")] += 1
            continue

        symbol = symbolizer.lookup(mapping.path, mapping.file_offset(sample.pc))
        label = symbol if symbol else f"<unknown {mapping.path}>"
        counts[(sample.pid, label)] += 1

    return counts


def row(counts: Counter[tuple[int, str]], limit: int) -> list[tuple[int, str, int]]:
    rows = [(pid, name, count) for (pid, name), count in counts.items()]
    rows.sort(key=lambda item: (-item[2], item[0], item[1]))
    return rows[:limit]


def trace_main(argv: Iterable[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--trace",
        type=Path,
        help="captured /proc/trace/trace (default: stdin)",
    )
    parser.add_argument(
        "--maps-dir",
        type=Path,
        help="directory of <pid>.maps files captured with the trace",
    )
    parser.add_argument(
        "--proc-root",
        type=Path,
        default=Path("/proc"),
        help="read live maps from this procfs (default: /proc)",
    )
    parser.add_argument("--limit", type=int, default=30)
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args(list(argv) if argv is not None else None)

    if args.trace:
        text = args.trace.read_text(errors="replace")
    else:
        text = sys.stdin.read()

    samples = parse_trace(text)
    if not samples:
        print("no user samples found; enable events/profile/sample first", file=sys.stderr)
        return 1

    counts = symbolize(
        samples, maps_dir=args.maps_dir, proc_root=args.proc_root
    )
    rows = row(counts, args.limit)
    total = sum(counts.values())

    if args.json:
        print(
            json.dumps(
                {
                    "samples": total,
                    "rows": [
                        {"pid": pid, "symbol": symbol, "count": count}
                        for pid, symbol, count in rows
                    ],
                },
                indent=2,
            )
        )
    else:
        print(f"# user samples: {total}")
        for pid, symbol, count in rows:
            print(f"{count:>8} {count * 100.0 / total:>6.1f}% pid={pid} {symbol}")
    return 0



def run(command, *, timeout=30):
    return subprocess.run(command, text=True, capture_output=True,
                          check=True, timeout=timeout)


def capture_symbols(output, binaries):
    """Retains matching ELF files and kallsyms before recording starts."""
    paths = set(binaries)
    paths.update(Path(mapping.path) for mapping in parse_maps(Path("/proc/self/maps").read_text())
                 if "x" in mapping.perms)
    root = output / "elf-root"
    root.mkdir()
    files = {}
    total = 0
    for path in sorted(paths):
        if not path.is_absolute() or not path.is_file():
            continue
        # This is a bounded executable-symbol snapshot, not a filesystem backup.
        if path.stat().st_size > 64 * 1024 * 1024:
            raise RuntimeError(f"ELF exceeds symbol snapshot limit: {path}")
        with path.open("rb") as stream:
            content = stream.read(64 * 1024 * 1024 + 1)
        if not content.startswith(b"\x7fELF"):
            continue
        total += len(content)
        if total > 128 * 1024 * 1024:
            raise RuntimeError("symbol snapshot exceeds 128 MiB")
        target = root / path.relative_to("/")
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(content)
        files[str(target.relative_to(output))] = hashlib.sha256(content).hexdigest()
    kernel = output / "kernel.kallsyms"
    kernel.write_bytes(Path("/proc/kallsyms").read_bytes())
    files[kernel.name] = hashlib.sha256(kernel.read_bytes()).hexdigest()
    (output / "symbol-files.json").write_text(json.dumps(files, indent=2) + "\n")


def offline_run(perf, action, arguments, symbols):
    """Analyzes saved files without entering namespaces of live processes.

    The Stage1 chroot can differ from the mount namespace's root. perf's live
    namespace lookup otherwise loses that chroot when returning from setns.
    A private mount namespace with an empty proc view makes analysis offline;
    it affects only this child and retains the caller's root and mount view.
    """
    executable = Path(shutil.which(perf) or perf).resolve(strict=True)
    command = [str(executable), action, "--symfs", str(symbols / "elf-root"),
               "--kallsyms", str(symbols / "kernel.kallsyms"), *arguments]
    wrapped = ["unshare", "--mount", "--propagation", "private", "sh", "-c",
               'set -e; "$1" -t tmpfs -o size=1m,nosuid,nodev,noexec perf-offline /proc; shift; exec "$@"',
               "perf-offline", shutil.which("mount") or "mount", *command]
    env = os.environ.copy()
    libraries = executable.parent / "perf-libs"
    if libraries.is_dir():
        # /proc/self/exe is hidden in the child, so make this private RPATH
        # explicit for its loader. The parent's environment is unchanged.
        env["LD_LIBRARY_PATH"] = str(libraries) + (
            ":" + env["LD_LIBRARY_PATH"] if env.get("LD_LIBRARY_PATH") else "")
    namespace = os.stat("/proc/self/ns/mnt").st_ino
    result = subprocess.run(wrapped, text=True, capture_output=True, env=env,
                            check=False, timeout=30)
    if os.stat("/proc/self/ns/mnt").st_ino != namespace:
        raise RuntimeError("analysis changed the parent's mount namespace")
    if result.returncode:
        raise RuntimeError(f"perf {action} failed ({result.returncode}):\n"
                           + result.stdout[-2000:] + result.stderr[-4000:])
    return result


def elf_build_id(content):
    """Reads GNU build IDs from bounded ELF64 little-endian note sections."""
    if len(content) < 64 or content[:6] != b"\x7fELF\x02\x01":
        return None
    start = struct.unpack_from("<Q", content, 40)[0]
    size, count = struct.unpack_from("<HH", content, 58)
    if size != 64 or count > 4096 or start + size * count > len(content):
        return None
    for index in range(count):
        section = struct.unpack_from("<II4QII2Q", content, start + index * size)
        if section[1] != 7:  # SHT_NOTE
            continue
        offset, length = section[4:6]
        end = offset + length
        if end > len(content):
            continue
        while offset + 12 <= end:
            names, desc, kind = struct.unpack_from("<III", content, offset)
            name = offset + 12
            value = name + ((names + 3) & ~3)
            following = value + ((desc + 3) & ~3)
            if following > end:
                break
            if kind == 3 and names == 4 and content[name:name + 4] == b"GNU\0" and 0 < desc <= 64:
                return content[value:value + desc].hex()
            offset = following
    return None


def verify_archive(archive):
    files = json.loads((archive / "symbol-files.json").read_text())
    for name, expected in files.items():
        if Path(name).is_absolute() or ".." in Path(name).parts:
            raise RuntimeError(f"invalid symbol archive path: {name}")
        path = (archive / name).resolve(strict=True)
        if archive not in path.parents or hashlib.sha256(path.read_bytes()).hexdigest() != expected:
            raise RuntimeError(f"symbol identity mismatch: {name}")
    return files


def enrich_archive(archive, output, debug_files):
    files = verify_archive(archive)
    known = {elf_build_id((archive / name).read_bytes())
             for name in files if name.startswith("elf-root/")}
    debug = {}
    for path in debug_files:
        if path.stat().st_size > 64 * 1024 * 1024:
            raise RuntimeError("debug file exceeds 64 MiB")
        content = path.read_bytes()
        build_id = elf_build_id(content)
        if not build_id or build_id not in known:
            raise RuntimeError(f"debug build ID does not match a captured ELF: {path}")
        debug[build_id] = content
    if sum((archive / name).stat().st_size for name in files) + sum(map(len, debug.values())) > 128 * 1024 * 1024:
        raise RuntimeError("enriched symbol archive exceeds 128 MiB")
    output.mkdir(parents=True, mode=0o700, exist_ok=False)
    for name in files:
        target = output / name
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(archive / name, target)
    for build_id, content in debug.items():
        name = f"elf-root/usr/lib/debug/.build-id/{build_id[:2]}/{build_id[2:]}.debug"
        target = output / name
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(content)
        files[name] = hashlib.sha256(content).hexdigest()
    (output / "symbol-files.json").write_text(json.dumps(files, indent=2) + "\n")
    for name in ("recordings.json", "identity.json", "result.json"):
        if (archive / name).is_file():
            shutil.copyfile(archive / name, output / name)
    result = dict(passed=True, added_build_ids=sorted(debug),
                  tool_sha256=hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
                  original_symbol_manifest_sha256=hashlib.sha256((archive / "symbol-files.json").read_bytes()).hexdigest())
    (output / "enrichment.json").write_text(json.dumps(result, indent=2) + "\n")
    verify_archive(output)
    return result


def workload_args(binary, mode, count, cpu):
    return ["taskset", "-c", str(cpu), str(binary), mode, str(count)]


def workers(binary, mode, count, cpus):
    children = []
    try:
        for cpu in cpus:
            children.append(subprocess.Popen(
                workload_args(binary, mode, count, cpu) + ["wait"], text=True,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE))
        for child in children:
            if child.stdout.readline().strip() != f"READY {child.pid}":
                raise RuntimeError("workload failed to become ready")
        for child in children:
            os.kill(child.pid, signal.SIGUSR1)
        rows = []
        for cpu, child in zip(cpus, children):
            stdout, stderr = child.communicate(timeout=20)
            if child.returncode:
                raise RuntimeError(f"workload failed: {stderr}")
            row = json.loads(stdout)
            if row["cpu"] != cpu or row["iterations"] != count:
                raise RuntimeError(f"workload identity mismatch: {row}")
            rows.append(row)
        if len({row["checksum"] for row in rows}) != 1:
            raise RuntimeError("worker checksums disagree")
        return rows
    finally:
        for child in children:
            if child.poll() is None:
                child.kill()
            child.wait()


def tune(binary, mode, cpu, target_ns):
    count = 100000
    row = workers(binary, mode, count, [cpu])[0]
    return max(1000, min(10000000000,
                        int(count * target_ns / max(1, row["elapsed_ns"]))))


def record_command(perf, cpus, hz, data):
    return [perf, "record", "-a", "-C", ",".join(map(str, cpus)),
            "--timestamp", "--sample-cpu", "--no-inherit", "--no-buildid",
            "--no-bpf-event", "-e", "cpu-clock", "-F", str(hz), "-m", "32",
            "-o", str(data), "--"]


def retain_recording(data, symbols):
    index = symbols / "recordings.json"
    recordings = json.loads(index.read_text()) if index.exists() else {}
    digest = hashlib.sha256(data.read_bytes()).hexdigest()
    if data.name in recordings and recordings[data.name] != digest:
        raise RuntimeError("recording identity changed")
    recordings[data.name] = digest
    index.write_text(json.dumps(recordings, indent=2) + "\n")


def sample_counts(perf, data, output, symbols):
    report = offline_run(perf, "report", ["--stdio", "--percent-limit", "0", "-i", str(data)], symbols)
    output.write_text(report.stdout + report.stderr)
    lost = re.search(r"(?m)^# Total Lost Samples:\s+(\d+)", report.stdout)
    if not lost:
        raise RuntimeError("perf report did not provide sample/loss counts")
    script = offline_run(perf, "script", ["-i", str(data), "-F", "cpu,time"], symbols)
    output.with_suffix(".times").write_text(script.stdout)
    times = {}
    for line in script.stdout.splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        match = re.fullmatch(r"\s*\[(\d+)\]\s+([\d.]+):?\s*", line)
        if match is None:
            raise RuntimeError(f"unrecognized sample time: {line}")
        times.setdefault(int(match[1]), []).append(float(match[2]))
    rates = {str(cpu): (len(values) - 1) / (max(values) - min(values))
             for cpu, values in times.items() if len(values) > 1 and max(values) > min(values)}
    return sum(map(len, times.values())), int(lost[1]), rates


def summarize(rows):
    summaries = []
    groups = sorted({(row["mode"], row["workers"]) for row in rows})
    for mode, count in groups:
        group = [row for row in rows if (row["mode"], row["workers"]) == (mode, count)]
        base_values = [row["elapsed_ns"] for row in group if row["hz"] == 0]
        baseline = statistics.median(base_values)
        for hz in sorted({row["hz"] for row in group}):
            selected = [row for row in group if row["hz"] == hz]
            elapsed = statistics.median(row["elapsed_ns"] for row in selected)
            values = [row["elapsed_ns"] for row in selected]
            unstable = (max(base_values) / min(base_values) > 1 + MAX_CALIBRATION_SPREAD
                        or max(values) / min(values) > 1 + MAX_CALIBRATION_SPREAD)
            overlap = max(min(base_values), min(values)) <= min(max(base_values), max(values))
            quality = ("baseline" if hz == 0 else "unstable" if unstable
                       else "ranges_overlap" if overlap else "negative_difference" if elapsed < baseline
                       else "separated")
            difference = 100 * (elapsed / baseline - 1)
            summaries.append(dict(mode=mode, workers=count, requested_hz=hz,
                                  median_elapsed_ns=elapsed,
                                  overhead_percent=difference, quality=quality,
                                  resolved_overhead_percent=difference if quality == "separated" else None,
                                  min_elapsed_ns=min(row["elapsed_ns"] for row in selected),
                                  max_elapsed_ns=max(row["elapsed_ns"] for row in selected),
                                  samples=sum(row["samples"] for row in selected),
                                  lost=sum(row["lost"] for row in selected)))
    return summaries


def symbol_coverage(script, pids=None):
    """Counts user samples without hiding missing mappings or symbols."""
    counts = dict(user=0, resolved=0, unknown_mapping=0, unknown_symbol=0)
    for line in script.splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        match = re.fullmatch(r"\s*(\d+)\s+([a-fA-F0-9]+)\s+(.*?)\s+\((.*)\)\s*", line)
        if match is None:
            raise RuntimeError(f"unrecognized symbol sample: {line}")
        pid, ip = int(match[1]), int(match[2], 16)
        if ip >= 0xffff800000000000 or pids is not None and pid not in pids:
            continue
        counts["user"] += 1
        if match[4] == "[unknown]":
            counts["unknown_mapping"] += 1
        elif match[3].startswith(("[unknown]", "0x", "??")):
            counts["unknown_symbol"] += 1
        else:
            counts["resolved"] += 1
    return counts


def calibrate(args, output):
    rows = []
    for mode in ([args.mode] if args.mode else ("compute", "getpid")):
        count = tune(args.binary, mode, args.cpus[0], args.target_ms * 1000000)
        for nworkers in ([args.workers] if args.workers else sorted({1, len(args.cpus)})):
            cpus = args.cpus[:nworkers]
            for repetition in range(args.rounds):
                # Rotate the order so a steadily warming machine does not
                # always give one frequency the first or last measurement.
                frequencies = args.frequencies
                offset = repetition % len(frequencies)
                frequencies = frequencies[offset:] + frequencies[:offset]
                for hz in frequencies:
                    name = f"{mode}-{nworkers}-{repetition}-{hz}"
                    command = [sys.executable, str(Path(__file__).resolve()), "_workers",
                               "--binary", str(args.binary), "--mode", mode,
                               "--count", str(count), "--cpus", ",".join(map(str, cpus))]
                    data = output / (name + ".data")
                    if hz:
                        command = record_command(args.perf, args.cpus, hz, data) + command
                    result = run(command)
                    (output / (name + ".log")).write_text(result.stdout + result.stderr)
                    work = json.loads(result.stdout)
                    if hz:
                        retain_recording(data, output)
                    samples, lost, rates = sample_counts(args.perf, data, output / (name + ".report"), output) if hz else (0, 0, {})
                    if hz and (samples == 0 or lost):
                        raise RuntimeError(f"invalid recording: {name}, samples={samples}, lost={lost}")
                    prior = next((row for row in rows if row["mode"] == mode), None)
                    if prior and work[0]["checksum"] != prior["work"][0]["checksum"]:
                        raise RuntimeError("workload checksum changed between recordings")
                    rows.append(dict(mode=mode, workers=nworkers, repetition=repetition,
                                     hz=hz, iterations=count, samples=samples, lost=lost,
                                     observed_hz_per_cpu=rates,
                                     elapsed_ns=max(row["elapsed_ns"] for row in work),
                                     work=work))
                    (output / "raw.json").write_text(json.dumps(rows, indent=2) + "\n")
    return dict(passed=True, rows=summarize(rows), measurements=len(rows),
                timing="maximum worker loop duration; excludes launcher and perf startup",
                scope_cpus=args.cpus, software_timer=True,
                parameters=dict(mode=args.mode, workers=args.workers, rounds=args.rounds,
                                target_ms=args.target_ms, frequencies=args.frequencies),
                quality_gate="5% relative range sanity check; not a confidence interval")


def symbols(args, output):
    count = tune(args.binary, "compute", args.cpus[0], 3000000000)
    cases = [(args.binary, "compute"),
             (args.binary.with_name("perf-observe-exec"), "compute"),
             (args.binary, "dso")]
    children = []
    try:
        for index, (binary, mode) in enumerate(cases):
            child = subprocess.Popen(workload_args(binary, mode, count, args.cpus[index % len(args.cpus)]) + ["wait"],
                                     text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            children.append(child)
            if child.stdout.readline().strip() != f"READY {child.pid}":
                raise RuntimeError("symbol fixture failed to become ready")
        for child in children:
            os.kill(child.pid, signal.SIGUSR1)
        data = output / "symbols.data"
        result = run(record_command(args.perf, args.cpus, 99, data) + ["sleep", "1"])
        (output / "record.log").write_text(result.stdout + result.stderr)
        retain_recording(data, output)
        samples, lost, rates = sample_counts(args.perf, data, output / "symbols.report", output)
        script = offline_run(args.perf, "script", ["-i", str(data), "-F", "pid,ip,sym,dso"], output)
        (output / "symbols.script").write_text(script.stdout)
        (output / "symbols.script.stderr").write_text(script.stderr)
        dump = offline_run(args.perf, "script", ["-D", "-i", str(data)], output)
        (output / "symbols.dump").write_text(dump.stdout + dump.stderr)
        report = (output / "symbols.report").read_text()
        controlled = symbol_coverage(script.stdout, {child.pid for child in children})
        if not controlled["user"] or controlled["unknown_mapping"] or controlled["unknown_symbol"]:
            raise RuntimeError(f"controlled symbols unresolved: {controlled}")
        required = ["perf-observe-pie", "perf-observe-exec", "libperf-observe.so"]
        for name in required:
            if not any(name in line and "observe_compute_hot" in line for line in report.splitlines()):
                raise RuntimeError(f"missing controlled user symbol: {name}")
        if lost or not samples:
            raise RuntimeError("invalid symbol recording")
        return dict(passed=True, samples=samples, lost=lost, required=required,
                    pids=[child.pid for child in children], observed_hz_per_cpu=rates,
                    controlled=controlled, all_user=symbol_coverage(script.stdout))
    finally:
        for child in children:
            if child.poll() is None:
                child.terminate()
            try:
                child.communicate(timeout=5)
            except subprocess.TimeoutExpired:
                child.kill()
                child.communicate()


def main():
    # Keep the established trace CLI while standard perf uses explicit actions.
    if any(arg in sys.argv for arg in ("--trace", "--maps-dir", "--proc-root", "--json", "--limit")) or len(sys.argv) == 1:
        return trace_main()
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("symbols", "calibrate", "analyze", "enrich", "_workers"))
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--input", type=Path, help="saved perf.data for analyze")
    parser.add_argument("--symbols", type=Path, help="matching retained symbol archive")
    parser.add_argument("--debuginfo", action="append", default=[], type=Path,
                        help="matching GNU debug ELF for a new enriched archive")
    parser.add_argument("--cpus", default="0,1,2,3")
    parser.add_argument("--perf", default="perf")
    parser.add_argument("--output", type=Path)
    parser.add_argument("--mode", choices=("compute", "getpid", "getppid", "syscall"))
    parser.add_argument("--count", type=int)
    parser.add_argument("--target-ms", type=int, default=500)
    parser.add_argument("--workers", type=int)
    parser.add_argument("--frequencies", default="0,19,99,199")
    parser.add_argument("--rounds", type=int, default=3)
    args = parser.parse_args()
    if args.action == "enrich":
        if args.symbols is None or args.output is None or not args.debuginfo:
            parser.error("enrich requires --symbols, --debuginfo and --output")
        print(json.dumps(enrich_archive(args.symbols.resolve(strict=True), args.output.resolve(), args.debuginfo)))
        return 0
    if args.action == "analyze":
        if args.input is None or args.symbols is None or args.output is None:
            parser.error("analyze requires --input, --symbols and --output")
        archive = args.symbols.resolve(strict=True)
        recorded = (json.loads((archive / "recordings.json").read_text())
                    if (archive / "recordings.json").exists()
                    else json.loads((archive / "result.json").read_text())["data_sha256"])
        if hashlib.sha256(args.input.read_bytes()).hexdigest() not in recorded.values():
            parser.error("recording is not bound to this symbol archive")
        try:
            verify_archive(archive)
        except RuntimeError as error:
            parser.error(str(error))
        args.output.mkdir(parents=True, mode=0o700, exist_ok=False)
        args.output = args.output.resolve()
        # Replay never reads kallsyms from the current boot.
        count, lost, rates = sample_counts(args.perf, args.input.resolve(), args.output / "perf.report", archive)
        script = offline_run(args.perf, "script", ["-i", str(args.input.resolve()), "-F", "pid,ip,sym,dso"], archive)
        (args.output / "perf.script").write_text(script.stdout)
        (args.output / "perf.script.stderr").write_text(script.stderr)
        result = dict(passed=count > 0 and lost == 0, samples=count, lost=lost,
                      observed_hz_per_cpu=rates, all_user=symbol_coverage(script.stdout),
                      input_sha256=hashlib.sha256(args.input.read_bytes()).hexdigest(),
                      symbol_manifest_sha256=hashlib.sha256((archive / "symbol-files.json").read_bytes()).hexdigest())
        (args.output / "result.json").write_text(json.dumps(result, indent=2) + "\n")
        print(json.dumps(result))
        return 0 if result["passed"] else 1
    if args.binary is None:
        parser.error("a workload binary is required")
    args.binary = args.binary.resolve(strict=True)
    args.cpus = [int(cpu) for cpu in args.cpus.split(",")]
    if not args.cpus or len(set(args.cpus)) != len(args.cpus) or not set(args.cpus) <= os.sched_getaffinity(0):
        parser.error("CPUs must be unique and allowed")
    args.frequencies = [int(hz) for hz in args.frequencies.split(",")]
    if (not 250 <= args.target_ms <= 2000 or not 1 <= args.rounds <= 5
            or args.workers is not None and not 1 <= args.workers <= len(args.cpus)
            or 0 not in args.frequencies or len(set(args.frequencies)) != len(args.frequencies)
            or not set(args.frequencies) <= {0, 19, 99, 199}):
        parser.error("invalid bounded calibration parameters")
    if args.action == "_workers":
        if args.mode is None or args.count is None or not 0 < args.count <= 10000000000:
            parser.error("workers require a mode and bounded count")
        print(json.dumps(workers(args.binary, args.mode, args.count, args.cpus)))
        return
    if args.output is None:
        parser.error("an output directory is required")
    args.output.mkdir(parents=True, mode=0o700, exist_ok=False)
    args.output = args.output.resolve()
    fixture_files = [args.binary, args.binary.with_name("perf-observe-exec"),
                     args.binary.with_name("libperf-observe.so"), Path(__file__).resolve(),
                     Path(shutil.which(args.perf) or args.perf).resolve(strict=True)]
    identity = dict(boot_id=Path("/proc/sys/kernel/random/boot_id").read_text().strip(),
                    cmdline=Path("/proc/cmdline").read_text().strip(),
                    perf_version=run([args.perf, "version"]).stdout.strip(),
                    fixture_sha256={str(path): hashlib.sha256(path.read_bytes()).hexdigest()
                                    for path in fixture_files})
    (args.output / "identity.json").write_text(json.dumps(identity, indent=2) + "\n")
    capture_symbols(args.output, fixture_files[:3])
    result = symbols(args, args.output) if args.action == "symbols" else calibrate(args, args.output)
    result["data_sha256"] = {path.name: hashlib.sha256(path.read_bytes()).hexdigest()
                             for path in sorted(args.output.glob("*.data"))}
    (args.output / "result.json").write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result))


if __name__ == "__main__":
    sys.exit(main())
