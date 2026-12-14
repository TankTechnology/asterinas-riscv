#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Run bounded workstation measurements on an idle Megrez X11 session."""

import argparse
from functools import cache
import hashlib
import json
import os
from pathlib import Path
import runpy
import subprocess as sp
import sys
import tempfile
import time
import urllib.parse
from uuid import UUID


@cache
def boot_id():
    """A process lives in one boot. Read the ID outside the measured interval."""
    return str(UUID(Path("/proc/sys/kernel/random/boot_id").read_text().strip()))


def snapshot():
    values = {"mono_ns": time.monotonic_ns()}
    with open("/proc/stat") as f:
        cpu = list(map(int, f.readline().split()[1:9]))
    values.update(ticks=sum(cpu), idle=cpu[3])
    drm = Path("/proc/asterinas_drm_scanout")
    if drm.exists():
        fields = dict(item.split("=", 1) for item in drm.read_text().split() if "=" in item)
        # Configuration is a gauge. Subtracting two enabled flags yields zero.
        if "successes" in fields:
            values["scanout"] = {
                "backend": fields.pop("backend", "unspecified"),
                "phase_profile": fields.pop("phase_profile", None),
                "exact_damage": fields.pop("exact_damage", None),
            }
            values.update({k: int(v) for k, v in fields.items() if v.isdecimal()})
    for kind in ("cpu", "memory", "io"):
        path = Path("/proc/pressure") / kind
        if path.exists():
            for line in path.read_text().splitlines():
                values[kind + "_" + line.split()[0]] = int(line.split("total=")[1])
    return values


def measurement(case, start, end, **fields):
    if start.get("scanout") != end.get("scanout") or start.keys() != end.keys():
        raise RuntimeError("counter set or display configuration changed")
    if start.get("underflow") or end.get("underflow"):
        raise RuntimeError("scanout underflow")
    delta = {k: end[k] - v for k, v in start.items() if k not in ("scanout", "underflow")}
    if any(value < 0 for value in delta.values()):
        raise RuntimeError("counter reset")
    return dict(case=case, start_ns=start["mono_ns"], delta=delta,
                scanout=start.get("scanout"), **fields)


def emit(case, start, **fields):
    print(json.dumps(measurement(case, start, snapshot(), boot_id=boot_id(), **fields)),
          flush=True)


def idle_build():
    """Set the policy only on the single-threaded runner's make child."""
    os.sched_setscheduler(0, os.SCHED_IDLE, os.sched_param(0))
    if os.sched_getscheduler(0) != os.SCHED_IDLE:
        raise RuntimeError("background policy not accepted")


def build(folder, jobs, count, idle=False):
    # Compile distinct translation units with identical complexity on both systems.
    source = "".join(f"unsigned f{i}(unsigned x) {{return (x*{i+1}u + UNIT) ^ (x>>3);}}\n"
                     for i in range(128))
    (folder / "unit.c").write_text(source)
    (folder / "Makefile").write_text("all: " + " ".join(f"{i}.o" for i in range(count))
                                     + "\n%.o: unit.c\n\tgcc -O2 -DUNIT=$* -c $< -o $@\n")
    start = time.monotonic_ns()
    proc = sp.Popen(["make", "-rR", "-B", "-s", "-j", str(jobs)], cwd=folder,
                    preexec_fn=idle_build if idle else None)

    def finish():
        if proc.wait(timeout=100):
            raise RuntimeError("build failed")
        elapsed = (time.monotonic_ns() - start) / 1e6
        digest = hashlib.sha256()
        for i in range(count):
            obj = (folder / f"{i}.o").read_bytes()
            if obj[:4] != b"\x7fELF":
                raise ValueError("invalid object")
            digest.update(obj)
        return dict(jobs=jobs, objects=count, elapsed_ms=elapsed, sha256=digest.hexdigest(),
                    policy="idle" if idle else "default")
    return proc, finish


def interleave(action):
    """Use the S03/S04 fixtures and keep their individual timings."""
    script = Path(__file__).with_name("desktop_scenes.py")
    result = sp.run([sys.executable, "-B", str(script), "--interleave", action],
                    stdout=sp.PIPE, check=True, timeout=30)
    rows = [json.loads(line) for line in result.stdout.splitlines()]
    expected = ["S02", "S04"] if action == "drag" else ["S03"]
    if ([row["case"] for row in rows if "case" in row] != expected
            or any(row["boot_id"] != boot_id() for row in rows if "case" in row)):
        raise RuntimeError("interleaved desktop action incomplete")
    return rows[-1]


def browser(case, folder, count, mixed=False, idle=False):
    def service(key):
        return int(sp.check_output(["systemctl", "show", "--value", "-p", key,
                                    "asterinas-browser-web.service"]))

    pid = service("MainPID")
    if pid < 2 or "firefox" not in os.readlink(f"/proc/{pid}/exe") or service("NRestarts"):
        raise RuntimeError("unstable service")
    driver = runpy.run_path("/run/asterinas-tools/browser_m5_marionette_gate.py")
    conn = driver["Marionette"]("127.0.0.1", 2828, 42)

    def cmd(name, **kw):
        reply = conn.command("WebDriver:" + name, kw)
        return reply.get("value", reply) if isinstance(reply, dict) else reply

    def js(src):
        return cmd("ExecuteScript", script=src, args=[], newSandbox=True,
                   sandbox="default", line=1, filename="workstation")

    created = []
    session = cmd("NewSession", pageLoadStrategy="none")
    try:
        if session["capabilities"]["moz:processID"] != pid:
            raise RuntimeError("Firefox identity changed")
        old = cmd("GetWindowHandle")
        original = set(cmd("GetWindowHandles"))
        try:
            for _ in range(1 if case == "S06" else 2):
                handle = cmd("NewWindow", type="tab")["handle"]
                if handle in original or handle in created:
                    raise RuntimeError("unexpected tab")
                created.append(handle)
                cmd("SwitchToWindow", handle=handle)
            html = """<input id="field" oninput="document.title=this.value">
            <div id="box" style="width:850px;height:500px;overflow:auto"></div>
            <script>box.innerHTML=Array.from({length:350},(_,i)=>
            '<div style="height:32px;border-bottom:1px solid #777">Megrez '+i+'</div>').join('');
            field.focus();document.title='ready42'</script>"""
            cmd("Navigate", url="data:text/html," + urllib.parse.quote(html))
            for _ in range(50):
                if js("return document.title") == "ready42":
                    break
                time.sleep(.1)
            else:
                raise TimeoutError("local document")
            time.sleep(.4)
            start = snapshot()
            if case == "S06":
                js("""let a=document.getElementById("box"),last, samples=[];
                    function tick(t) {
                      if(last!==undefined) samples.push(t-last);
                      last=t;
                      if(samples.length===40) a.dataset.times=JSON.stringify(samples);
                      else {a.scrollTop+=80; requestAnimationFrame(tick)}
                    }
                    requestAnimationFrame(tick)""")
                for _ in range(90):
                    data = js("return document.getElementById('box').dataset.times")
                    if data:
                        break
                    time.sleep(.1)
                samples = json.loads(data)
                if len(samples) != 40 or js("return document.getElementById('box').scrollTop") != 3200:
                    raise RuntimeError("scroll verification")
                emit(case, start, raf_ms=samples)
            else:
                element = cmd("FindElement", using="css selector", value="#field")
                uid = element["element-6066-11e4-a52e-4f735466cecf"]
                proc = None
                if case == "S10":
                    proc, finish = build(folder, 4, count, idle)
                    time.sleep(.3)
                samples = []
                starts = []
                desktop = []
                try:
                    for i in range(40):
                        if mixed and i in (10, 20):
                            desktop.append(interleave("drag" if i == 10 else "directory"))
                            if proc.poll() is not None:
                                raise RuntimeError("build finished during desktop action")
                        if i in (10, 20, 30):
                            for h in created:
                                cmd("SwitchToWindow", handle=h)
                        if cmd("GetWindowHandle") != handle:
                            raise RuntimeError("focus changed")
                        starts.append(time.monotonic_ns())
                        cmd("ElementSendKeys", id=uid, text="w", value=["w"])
                        if js("return document.title") != "w" * (i + 1):
                            raise RuntimeError("input verification")
                        samples.append((time.monotonic_ns() - starts[-1]) / 1e6)
                        if proc and proc.poll() is not None:
                            raise RuntimeError("build finished during input")
                finally:
                    result = finish() if proc else None
                emit(case, start, input_ms=samples, actions_ns=starts, build=result,
                     desktop=desktop)
        finally:
            for h in reversed(created):
                if h in cmd("GetWindowHandles"):
                    cmd("SwitchToWindow", handle=h)
                    if cmd("GetWindowHandle") == h:
                        cmd("CloseWindow")
            cmd("SwitchToWindow", handle=old)
            if set(cmd("GetWindowHandles")) != original or cmd("GetWindowHandle") != old:
                raise RuntimeError("restore failed")
    finally:
        conn.command("WebDriver:DeleteSession")
        conn.close()
    if service("MainPID") != pid or service("NRestarts"):
        raise RuntimeError("Firefox restarted")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("scenes", nargs="+", choices=("S01", "S06", "S07", "S08", "S09", "S10"))
    parser.add_argument("--objects", type=int, choices=range(1, 129), default=20)
    parser.add_argument("--rounds", type=int, choices=range(1, 6), default=1)
    parser.add_argument("--mixed-desktop", action="store_true",
                        help="interleave drag and directory navigation during S10")
    parser.add_argument("--idle-build", action="store_true",
                        help="run only the S09/S10 make subprocess with SCHED_IDLE")
    args = parser.parse_args()
    if args.mixed_desktop and "S10" not in args.scenes:
        parser.error("--mixed-desktop requires S10")
    if os.getuid() != 1000 or os.stat("/tmp").st_dev == os.stat("/").st_dev:
        raise SystemExit("requires desktop uid and separate scratch space")
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="mg-work-") as tmp:
        folder = Path(tmp)
        for _ in range(args.rounds):
            for case in args.scenes:
                start = snapshot()
                if case == "S01":
                    time.sleep(60)
                    emit(case, start)
                elif case in ("S06", "S07", "S10"):
                    browser(case, folder, args.objects, args.mixed_desktop and case == "S10",
                            args.idle_build)
                elif case == "S08":
                    result = sp.run(["x11perf", "-repeat", "1", "-time", "1", "-rect100",
                                     "-copywinwin500", "-scroll500", "-ftext"], timeout=45,
                                    check=True, stdout=sp.PIPE, text=True)
                    if result.stdout.count(" reps @") != 4:
                        raise RuntimeError("incomplete x11perf result")
                    emit(case, start, x11perf=result.stdout)
                elif case == "S09":
                    for jobs in (1, 4):
                        start = snapshot()
                        _, finish = build(folder, jobs, args.objects, args.idle_build)
                        emit(case, start, build=finish())
                else:
                    raise ValueError(case)


if __name__ == "__main__":
    main()
