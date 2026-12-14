#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Validate and summarize RAM, desktop and pipe wakeup traces."""
import argparse
import json
import math
from pathlib import Path
import re
from statistics import median
from uuid import UUID


def pairs():
    for i in (1, 2, 3):
        for mode in (("on", "off") if i == 2 else ("off", "on")):
            yield i, mode


def pipe_wakeups(text):
    """Pair the pipe writer with its child in 32 independent sched_trace runs."""
    cases = re.findall(r"SCHED_TRACE parent=(\d+) child=(\d+)(.*?)BPF_SCHED_TRACE_PASS",
                       text, re.S)
    if (len(cases) != 32 or text.count("SCHED_TRACE parent=") != 32
            or len({child for _, child, _ in cases}) != 32):
        raise ValueError("expected 32 complete traces with distinct children")
    stamp = r"(\d+)\.(\d{6})\s+\[\s*(\d+)\]\s+"

    def events(body, pattern):
        return [(int(s) * 1_000_000 + int(us), int(cpu))
                for s, us, cpu in re.findall(stamp + pattern, body)]

    delays = []
    prior = cross_cpu = missing = ambiguous = reversed_only = 0
    for parent, child, body in cases:
        wake = events(body, rf"{parent}/{parent} sched:sched_wakeup: pid={child} tid={child}\b")
        switches = events(body, rf"\d+/\d+ sched:sched_switch: next_pid={child} next_tid={child}\b")
        if not wake or not switches:
            missing += 1
            continue
        # Trace buffers are grouped by CPU. The child may also have run
        # once to block on read before its parent wrote the pipe.
        start, cpu = wake[0]
        after = [(t, core) for t, core in switches if t >= start]
        prior += len(switches) - len(after)
        if len(wake) != 1 or len(after) > 1:
            ambiguous += 1
        elif not after:
            reversed_only += 1
        else:
            end, dest = after[0]
            delays.append(end - start)
            cross_cpu += cpu != dest
    delays.sort()
    return dict(expected=len(cases), valid=len(delays), missing=missing, ambiguous=ambiguous,
                reversed_only=reversed_only, prior_switches=prior, cross_cpu=cross_cpu,
                median_us=median(delays) if delays else None,
                p95_us=delays[math.ceil(.95 * len(delays)) - 1] if delays else None,
                max_us=max(delays, default=None))


def ram(text):
    blocks = re.findall(r"^SAMPLE_BEGIN (\w+) ([123]) (on|off)\n(.*?)^SAMPLE_END \1 \2 \3$",
                        text, re.M | re.S)
    names = ("read", "randread", "write", "syscall", "pipe", "switch", "exec")
    expected = [(name, str(i), mode) for i, mode in pairs() for name in names]
    if [item[:3] for item in blocks] != expected or "RAM_BENCH_PASS" not in text:
        raise ValueError("incomplete RAM samples")
    if len(re.findall(r"^PROC_SAMPLES [1-9]\d*$", text, re.M)) != 3:
        raise ValueError("missing observer counts")
    for name, r, mode, body in blocks:
        if name in names[:3]:
            compact = re.findall(rf"^FIO_KIB_S {name} (\d+)$", body, re.M)
            if compact:
                value, = compact
                yield name, mode, "MiB/s", int(value) / 1024
                continue
            rows = [x.split(";") for x in body.splitlines() if x.startswith("3;fio-")]
            row, = rows
            col = 46 if name == "write" else 5
            if row[2] != name or row[4] != "0" or int(row[col]) <= 0 or int(row[col+3]) <= 0:
                raise ValueError("invalid fio result")
            yield name, mode, "MiB/s", float(row[col+1]) / 1024
        else:
            pattern = r"^4 ([\d.]+)$" if name == "switch" else r": ([\d.]+) microseconds$"
            value, = re.findall(pattern, body, re.M)
            yield name, mode, "us", float(value)


def desktop(text):
    header, *rows = map(json.loads, text.splitlines())
    if header["entries"] != 1024 or [(s["round"], s["mode"]) for s in rows] != list(pairs()):
        raise ValueError("incomplete desktop samples")
    for row in rows:
        if len(row["moves"]) != 40 or bool(row["samples"]) != (row["mode"] == "on"):
            raise ValueError("invalid observation")
        for name in ("xterm", "pcmanfm"):
            yield name, row["mode"], "ms", row[name]
        yield ("drag_ack" if header.get("drag") else "move_ack"), row["mode"], "ms", median(row["moves"])


def summarize(records):
    result = {}
    for name, mode, unit, value in records:
        if not math.isfinite(value) or value <= 0:
            raise ValueError(f"invalid sample for {name}")
        result.setdefault(name, dict(unit=unit, off=[], on=[]))[mode].append(value)
    for data in result.values():
        for mode in ("off", "on"):
            samples = data[mode]
            if len(samples) != 3:
                raise ValueError("expected three replicates")
            data[mode + "_median"] = median(samples)
            data[mode + "_range"] = max(samples) - min(samples)
        reverse = data["unit"] == "MiB/s"
        data["cost_pct"] = (data["on_median"] / data["off_median"] - 1) * (-100 if reverse else 100)
        data["noisy"] = any(data[m+"_range"] > data[m+"_median"] / 10 for m in ("off", "on"))
    return result


def check_desktop_serial(serial):
    """Check the post-ready interval only, excluding normal firmware startup."""
    if not serial.strip():
        raise ValueError("missing post-ready UART evidence")
    failure = re.search(
        r"terminating on signal SIG(?:SEGV|BUS|ILL|ABRT|FPE)|Uncaught panic|Kernel panic|"
        r"Fatal exception|I/O error|failed to sync filesystem|orphan reclaim failed|"
        r"ASTERINAS_(?:PANIC_REBOOT_ARMED|SOFTWARE_REBOOT_SYNC_START|USERSPACE_REBOOT_QUIESCE)|"
        r"ASTERINAS_CONSOLE_WATCHDOG state=(?:reboot|restart-limit)|"
        r"ASTERINAS_NET_WATCHDOG state=rebooting|"
        r"BROWSER_WEB_DESKTOP_STAGE=desktop-(?:exit|restart|wait-failed)|"
        r"OpenSBI v|U-Boot |MEGREZ_DISPATCH_STABLE_START|ASTERINAS_DESKTOP_BOOT_READY",
        serial,
    )
    if failure:
        raise ValueError(f"desktop run invalidated by UART: {failure.group()}")


def workstation(text):
    """Reduce one complete four-round capture, dropping the first warmup only."""
    samples = {}
    boots = set()
    mixed = set()
    products = set()
    configs = set()
    scanout = {}
    order = {}
    fields = {"S02": "mapped_ms", "S03": "open_enter_ms", "S04": "submit_ms",
              "S05": "switch_ms", "S06": "raf_ms", "S07": "input_ms", "S10": "input_ms"}

    def add(name, value):
        if not math.isfinite(value) or value < 0:
            raise ValueError(f"invalid sample for {name}")
        samples.setdefault(name, []).append(value)

    for line in text.splitlines():
        row = json.loads(line)
        if "display" in row:
            if row["entries"] != 1024 or not row["drag"] or row["moves"] != 40:
                raise ValueError("incompatible window fixture")
            continue
        case = row["case"]
        # Older captures have no ID. Keep them readable, but never mix them
        # with identified rounds, even if only the warmup is unlabelled.
        boots.add(str(UUID(str(row["boot_id"]))) if "boot_id" in row else None)
        if len(boots) > 1:
            raise ValueError("mixed or partially labelled boots")
        if case == "S10":
            actions = row.get("desktop", [])
            mixed.add(bool(actions))
            if len(mixed) > 1:
                raise ValueError("mixed S10 workloads")
            if actions:
                if [a["case"] for a in actions] != ["S04", "S03"]:
                    raise ValueError("incomplete S10 desktop sequence")
                times = row.get("actions_ns", [])
                if len(times) != 40 or any(a >= b for a, b in zip(times, times[1:])):
                    raise ValueError("expected 40 ordered input timestamps")
                for index, action in zip((10, 20), actions):
                    start = action["start_ns"]
                    duration = action["delta"]["mono_ns"]
                    if (not row.get("boot_id") or action.get("boot_id") != row["boot_id"]
                            or action.get("scanout") != row.get("scanout")
                            or duration <= 0 or not times[index - 1] < start
                            or start + duration > times[index]):
                        raise ValueError("invalid S10 desktop interval")
                drag = actions[0]["submit_ms"]
                if (len(drag) != 40 or not all(math.isfinite(t) and t > 0 for t in drag)
                        or not actions[1]["open_enter_ms"] > 0 or not actions[1]["back_ms"] > 0):
                    raise ValueError("invalid S10 desktop results")
        if case not in {f"S{i:02d}" for i in range(1, 11)}:
            raise ValueError(case)
        if case != "S02":
            config = row.get("scanout")
            configs.add(json.dumps(config, sort_keys=True))
            delta = row["delta"]
            if config and config["backend"] == "eic7700_dc":
                if any(value < 0 for value in delta.values()):
                    raise ValueError("native counter reset")
                count = delta["full_count"] + delta["dirty_count"]
                if delta["successes"] != count:
                    raise ValueError("inconsistent native submission counters")
                timed = config["phase_profile"] == "1"
                if timed and any(delta.get(k + "_timed") != delta[k + "_count"]
                                 for k in ("full", "dirty")):
                    raise ValueError("incomplete scanout timing")
                key = case if case != "S09" else f"S09.j{row['build']['jobs']}"
                scanout.setdefault(key, []).append(dict(
                    submissions=count,
                    bytes=delta["full_bytes"] + delta["dirty_bytes"],
                    clean_ns=(delta["full_total_ns"] + delta["dirty_total_ns"])
                    if timed and count else None))
            if delta["mono_ns"] <= 0 or delta.get("underflow", 0):
                raise ValueError("clock or scanout failure")
        if case in fields:
            key = fields[case]
            value = row[key]
            if case not in ("S02", "S03"):
                if len(value) != 40 or not all(math.isfinite(v) and v > 0 for v in value):
                    raise ValueError("expected 40 positive action times")
                value = sorted(value)[37]
            add(f"{case}.{key}", value)
        if case == "S01":
            if (delta["mono_ns"] < 60_000_000_000 or delta["ticks"] <= 0
                    or not 0 <= delta["idle"] <= delta["ticks"]):
                raise ValueError("bad idle sample")
            add("S01.busy_pct", 100 * (1 - delta["idle"] / delta["ticks"]))
        if case == "S08":
            rates = re.findall(r"\(\s*([\d.]+)/sec\): (.+)", row["x11perf"])
            if len(rates) != 4 or len(set(name for _, name in rates)) != 4:
                raise ValueError("missing or duplicate x11perf rate")
            for rate, name in rates:
                add("S08." + name, float(rate))
        if case in ("S09", "S10"):
            build = row["build"]
            jobs = build["jobs"]
            if not re.fullmatch("[0-9a-f]{64}", build["sha256"]):
                raise ValueError("bad object digest")
            policy = build.get("policy", "default")
            if policy not in ("default", "idle"):
                raise ValueError("unknown build policy")
            products.add((build["objects"], build["sha256"], policy))
            order.setdefault(case, []).append(jobs)
            add(f"{case}.j{jobs}_ms", build["elapsed_ms"])
    if len(configs) != 1:
        raise ValueError("mixed display configurations")
    if order != {"S09": [1, 4] * 4, "S10": [4] * 4} or len(products) != 1:
        raise ValueError("build order or object mismatch")
    if len(samples) != 15 or any(len(v) != 4 for v in samples.values()):
        raise ValueError("expected warmup and three rounds of all ten scenes")
    report = {"boot_id": boots.pop(), "mixed_desktop": mixed.pop(),
              "build_policy": products.pop()[2]}
    for name, (_, *values) in sorted(samples.items()):
        mid = median(values)
        spread = max(values) - min(values)
        report[name] = dict(rounds=values, median=mid, range=spread, noisy=spread > .1 * mid)
    config = json.loads(configs.pop())
    if config:
        report["scanout"] = dict(config=config,
                                 rounds={k: rows[1:] for k, rows in scanout.items()})
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("kind", choices=["desktop", "ram", "workstation", "pipe-wakeups"])
    parser.add_argument("log", type=Path)
    parser.add_argument("--serial", type=Path, help="UART capture from after desktop readiness")
    args = parser.parse_args()
    text = args.log.read_text(errors="replace")
    if args.kind == "pipe-wakeups":
        report = pipe_wakeups(text)
    elif args.kind == "workstation":
        if args.serial is None:
            parser.error("workstation requires --serial")
        check_desktop_serial(args.serial.read_text(errors="replace"))
        report = workstation(text)
    else:
        decode = desktop if args.kind == "desktop" else ram
        report = summarize(decode(text))
    print(json.dumps(report, indent=2))
