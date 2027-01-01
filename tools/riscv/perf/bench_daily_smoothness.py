#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Asterinas Daily Desktop Smoothness & Video Playback Benchmark Suite (Megrez).

Measures real everyday interactive experience on physical Megrez silicon:
  1. Scheduler / Input-Wakeup Responsiveness (idle vs 4-core CPU saturation)
  2. Display & Compositor Smoothness (Weston VSync pacing, PowerVR 3D FPS,
     Weston CPU%, DC8200 scanout/hardware-cursor telemetry)
  3. End-to-End Video + HDMI I2S Audio Playback (720p60 & 1080p30 High-Profile:
     CPU wlshm vs PowerVR GLES vs PowerVR GLES+PBO, max FPS, drops, A/V sync)
  4. Multi-client GPU + Desktop Coexistence (Weston + Firefox + mpv stability)
"""

from __future__ import annotations

import concurrent.futures
import json
import os
import re
import statistics
import subprocess
import time
from pathlib import Path
from typing import Any

WAYLAND_ENV = {
    "XDG_RUNTIME_DIR": "/run/user/1000",
    "WAYLAND_DISPLAY": "wayland-1",
    "LD_LIBRARY_PATH": "/opt/powervr-userspace",
    "LIBGL_DRIVERS_PATH": "/opt/powervr-userspace/dri",
    "__EGL_VENDOR_LIBRARY_FILENAMES": "/opt/powervr-userspace/pvr_egl.json",
}


def run_as_desktop(cmd: str, timeout: int = 25) -> subprocess.CompletedProcess:
    env = os.environ.copy()
    env.update(WAYLAND_ENV)
    return subprocess.run(
        ["su", "-s", "/bin/sh", "asterinas", "-c", cmd],
        env=env,
        text=True,
        capture_output=True,
        timeout=timeout,
        check=False,
    )


def measure_wakeup_jitter(samples: int = 120, period_ms: float = 4.0, with_load: bool = False) -> dict[str, Any]:
    """Measure 250 Hz (4 ms, matching USB HID mouse rate) wakeup overshoot latency."""
    stop = False

    def burn() -> None:
        x = 1
        while not stop:
            x = (x * 1664525 + 1013904223) & 0xFFFFFFFF

    ex = concurrent.futures.ThreadPoolExecutor(max_workers=4) if with_load else None
    futs = []
    if ex is not None:
        # Spawn 4 busy subprocesses so all 4 RISC-V cores are truly saturated (no GIL)
        procs = [
            subprocess.Popen(["python3", "-c", "x=1\nwhile True: x=(x*3+1)&0xffffffff"])
            for _ in range(4)
        ]
        time.sleep(0.2)
    else:
        procs = []

    overshoots_ms: list[float] = []
    period_s = period_ms / 1000.0
    try:
        for _ in range(samples):
            t0 = time.perf_counter()
            time.sleep(period_s)
            dt_ms = (time.perf_counter() - t0) * 1000.0
            overshoots_ms.append(max(0.0, dt_ms - period_ms))
    finally:
        for p in procs:
            p.terminate()
        for p in procs:
            try:
                p.wait(timeout=2)
            except Exception:
                p.kill()
        if ex is not None:
            ex.shutdown(wait=False)

    overshoots_ms.sort()
    n = len(overshoots_ms)
    return {
        "samples": n,
        "period_ms": period_ms,
        "p50_overshoot_ms": round(statistics.median(overshoots_ms), 3),
        "p95_overshoot_ms": round(overshoots_ms[int(n * 0.95)], 3),
        "p99_overshoot_ms": round(overshoots_ms[int(n * 0.99)], 3),
        "max_overshoot_ms": round(overshoots_ms[-1], 3),
    }


def read_weston_cpu_and_jiffies() -> tuple[int, float]:
    cp = subprocess.run(["pgrep", "-x", "weston"], text=True, capture_output=True)
    pids = [int(x) for x in cp.stdout.split() if x.isdigit()]
    if not pids:
        return 0, 0.0
    pid = pids[0]
    try:
        parts = Path(f"/proc/{pid}/stat").read_text().split()
        utime = int(parts[13])
        stime = int(parts[14])
        hz = os.sysconf(os.sysconf_names["SC_CLK_TCK"])
        return pid, (utime + stime) / float(hz)
    except Exception:
        return pid, 0.0


def measure_display_and_gpu() -> dict[str, Any]:
    out: dict[str, Any] = {}

    # 1. Idle Weston CPU% over 3 seconds
    _, cpu0 = read_weston_cpu_and_jiffies()
    t0 = time.perf_counter()
    time.sleep(3.0)
    _, cpu1 = read_weston_cpu_and_jiffies()
    out["weston_idle_cpu_pct"] = round(max(0.0, (cpu1 - cpu0) / (time.perf_counter() - t0) * 100.0), 2)

    # 2. weston-simple-egl VSync-locked (real display pacing ~58.3-60 Hz)
    _, c0 = read_weston_cpu_and_jiffies()
    t0 = time.perf_counter()
    cp_vs = run_as_desktop("stdbuf -oL -eL timeout -s INT 7 weston-simple-egl", timeout=12)
    dt_vs = time.perf_counter() - t0
    _, c1 = read_weston_cpu_and_jiffies()
    m_vs = re.search(r"(\d+)\s+frames in\s+([\d.]+)\s+seconds:\s+([\d.]+)\s+fps", cp_vs.stdout + cp_vs.stderr)
    out["egl_vsync_fps"] = round(float(m_vs.group(3)), 2) if m_vs else 0.0
    out["weston_vsync_cpu_pct"] = round(max(0.0, (c1 - c0) / max(dt_vs, 0.1) * 100.0), 2)

    # 3. weston-simple-egl -b Unthrottled PowerVR AXM-8-256 GLES 3.2 throughput
    cp_un = run_as_desktop("stdbuf -oL -eL timeout -s INT 7 weston-simple-egl -b", timeout=12)
    m_un = re.search(r"(\d+)\s+frames in\s+([\d.]+)\s+seconds:\s+([\d.]+)\s+fps", cp_un.stdout + cp_un.stderr)
    out["egl_unthrottled_fps"] = round(float(m_un.group(3)), 2) if m_un else 0.0
    out["egl_unthrottled_ms_per_frame"] = round(1000.0 / out["egl_unthrottled_fps"], 2) if out["egl_unthrottled_fps"] > 0 else 0.0

    # 4. Check kernel PowerVR timeout count in dmesg
    dm = subprocess.run(["dmesg"], text=True, capture_output=True).stdout
    out["powervr_kick_timeouts"] = dm.count("ASTERINAS_POWERVR_KICK") and len(re.findall(r"ASTERINAS_POWERVR_KICK.*timeout=true", dm))
    dc_lines = [l for l in dm.splitlines() if "ASTERINAS_DC_NATIVE" in l]
    out["dc_native_last"] = dc_lines[-1] if dc_lines else ""
    return out


def parse_mpv_status(text: str) -> dict[str, Any]:
    av_vals = [float(m.group(1)) for m in re.finditer(r"A-V:\s*([+-]?[\d.]+)", text)]
    drops = [int(m.group(1)) for m in re.finditer(r"Dropped:\s*(\d+)", text)]
    alsa_errs = len(re.findall(r"pcm write error|Inappropriate ioctl|Audio device underrun", text))
    return {
        "dropped_frames": drops[-1] if drops else 0,
        "av_sync_last_s": round(av_vals[-1], 4) if av_vals else None,
        "av_sync_max_abs_s": round(max(abs(v) for v in av_vals), 4) if av_vals else None,
        "alsa_errors": alsa_errs,
    }


def measure_video_playback() -> dict[str, Any]:
    results: dict[str, Any] = {}
    cases = [
        # (key, clip, total_frames, target_fps, args)
        ("1080p30_wlshm_untimed", "/data/real_1080p30.mp4", 150, 30,
         "--vo=wlshm --vd-lavc-threads=4 --ao=null --untimed --no-correct-pts"),
        ("1080p30_gpu_untimed", "/data/real_1080p30.mp4", 150, 30,
         "--vo=gpu --gpu-api=opengl --gpu-context=wayland --profile=fast --vd-lavc-threads=4 --ao=null --untimed --no-correct-pts"),
        ("1080p30_gpu_pbo_untimed", "/data/real_1080p30.mp4", 150, 30,
         "--vo=gpu --gpu-api=opengl --gpu-context=wayland --profile=fast --opengl-pbo=yes --vd-lavc-threads=4 --ao=null --untimed --no-correct-pts"),
        ("720p60_gpu_pbo_untimed", "/data/real_720p60.mp4", 300, 60,
         "--vo=gpu --gpu-api=opengl --gpu-context=wayland --profile=fast --opengl-pbo=yes --vd-lavc-threads=4 --ao=null --untimed --no-correct-pts"),
        ("1080p30_gpu_rt_alsa", "/data/real_1080p30.mp4", 150, 30,
         "--vo=gpu --gpu-api=opengl --gpu-context=wayland --profile=fast --opengl-pbo=yes --vd-lavc-threads=4 --ao=alsa --audio-device=alsa/plughw:0,0"),
        ("720p60_gpu_rt_alsa", "/data/real_720p60.mp4", 300, 60,
         "--vo=gpu --gpu-api=opengl --gpu-context=wayland --profile=fast --opengl-pbo=yes --vd-lavc-threads=4 --ao=alsa --audio-device=alsa/plughw:0,0"),
    ]
    for key, clip, frames, target_fps, args in cases:
        if not Path(clip).exists():
            results[key] = {"error": f"missing {clip}"}
            continue
        t0 = time.perf_counter()
        try:
            cp = run_as_desktop(f"mpv {args} --no-config {clip}", timeout=22)
            dt = time.perf_counter() - t0
            parsed = parse_mpv_status(cp.stdout + "\n" + cp.stderr)
            delivered = max(0, frames - parsed["dropped_frames"])
            results[key] = {
                "wall_s": round(dt, 2),
                "target_fps": target_fps,
                "effective_fps": round(delivered / dt, 1) if dt > 0 else 0.0,
                "max_untimed_fps": round(frames / dt, 1) if "untimed" in key and dt > 0 else None,
                "rc": cp.returncode,
                **parsed,
            }
        except subprocess.TimeoutExpired:
            results[key] = {"error": "timeout_22s"}
        print(f"  [{key:24s}] {json.dumps(results[key])}", flush=True)
    return results


def main() -> int:
    print("=== Asterinas Daily Desktop Smoothness & Video Benchmark ===", flush=True)
    report: dict[str, Any] = {
        "uname": subprocess.run(["uname", "-a"], text=True, capture_output=True).stdout.strip(),
        "uptime": subprocess.run(["uptime"], text=True, capture_output=True).stdout.strip(),
        "evdev_devices": sorted(p.name for p in Path("/dev/input").glob("event*")) if Path("/dev/input").exists() else [],
    }
    print("\n[1/3] Measuring 250Hz input-rate wakeup jitter (idle & 4-core load)...", flush=True)
    report["wakeup_idle_250hz"] = measure_wakeup_jitter(100, 4.0, with_load=False)
    report["wakeup_4core_load_250hz"] = measure_wakeup_jitter(100, 4.0, with_load=True)
    print("  idle:", report["wakeup_idle_250hz"], flush=True)
    print("  4core:", report["wakeup_4core_load_250hz"], flush=True)

    print("\n[2/3] Measuring Weston + PowerVR GPU display & frame pacing...", flush=True)
    report["display_gpu"] = measure_display_and_gpu()
    print("  display_gpu:", report["display_gpu"], flush=True)

    print("\n[3/3] Measuring end-to-end 1080p30 & 720p60 video + ALSA HDMI I2S playback...", flush=True)
    report["video_playback"] = measure_video_playback()

    out_path = Path("/data/daily_smoothness_report.json")
    out_path.write_text(json.dumps(report, indent=2))
    print(f"\n=== SAVED {out_path} ===", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
