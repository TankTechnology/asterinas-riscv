#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""M3 Foreground Interactive QoS Benchmark on Milk-V Megrez.

Compares QoS OFF vs QoS ON under 4-core 100% CPU saturation + concurrent
`batch` DSP/GPU XPU flood, measuring:
  1. 250 Hz (4 ms) interactive compositor/input wakeup latency (p50/p95/p99)
  2. DC8000 scanout underflow count (`/proc/asterinas_drm_scanout`)
  3. Continuous ALSA audio playback underruns/errors under 100% CPU load
  4. Concurrent `es-mpv` 1080p60 VPU playback FPS & dropped frames
  5. `aster-xpud` `realtime` job queue wait latency (< 5 ms target) under batch flood
"""

from __future__ import annotations

import json
import math
import multiprocessing
import os
import re
import signal
import socket
import struct
import subprocess
import sys
import threading
import time
import urllib.request
import wave

XPUD_URL = "http://127.0.0.1:18770"


def read_dc_underflow() -> int:
    try:
        txt = open("/proc/asterinas_drm_scanout", encoding="utf-8").read()
        m = re.search(r"underflow=(\d+)", txt)
        return int(m.group(1)) if m else 0
    except OSError:
        return 0


def cpu_burner(stop_ev, use_batch_slice: bool) -> None:
    if use_batch_slice:
        try:
            with open("/sys/fs/cgroup/batch.slice/cgroup.procs", "w", encoding="utf-8") as f:
                f.write(f"{os.getpid()}\n")
        except OSError:
            pass
        try:
            os.nice(15)
        except OSError:
            pass
    x = 1.0001
    while not stop_ev.is_set():
        for _ in range(50000):
            x = (x * 1.0000003) % 1000.0 + 1.0


def xpud_post(path: str, payload: dict, timeout: float = 15.0) -> dict:
    req = urllib.request.Request(
        f"{XPUD_URL}{path}",
        data=json.dumps(payload).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.loads(r.read().decode())


def measure_wakeup_latency(samples: int, period_ms: float, interactive_qos: bool) -> dict:
    """Measure 250 Hz compositor/input wakeup overshoot in a dedicated child process."""
    q: multiprocessing.Queue = multiprocessing.Queue()

    def worker():
        if interactive_qos:
            try:
                with open("/sys/fs/cgroup/interactive.slice/cgroup.procs", "w", encoding="utf-8") as f:
                    f.write(f"{os.getpid()}\n")
            except OSError:
                pass
            subprocess.run(["chrt", "-r", "-p", "20", str(os.getpid())], check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        period_ns = int(period_ms * 1_000_000)
        overshoots_ms = []
        next_t = time.monotonic_ns() + period_ns
        for _ in range(samples):
            now = time.monotonic_ns()
            rem = next_t - now
            if rem > 0:
                time.sleep(rem / 1_000_000_000.0)
            woke = time.monotonic_ns()
            overshoot = max(0.0, (woke - next_t) / 1_000_000.0)
            overshoots_ms.append(overshoot)
            next_t = woke + period_ns
        overshoots_ms.sort()
        n = len(overshoots_ms)
        q.put({
            "samples": n,
            "p50_ms": round(overshoots_ms[int(n * 0.50)], 3),
            "p95_ms": round(overshoots_ms[int(n * 0.95)], 3),
            "p99_ms": round(overshoots_ms[min(n - 1, int(n * 0.99))], 3),
            "max_ms": round(overshoots_ms[-1], 3),
        })

    p = multiprocessing.Process(target=worker)
    p.start()
    p.join(timeout=15)
    return q.get(timeout=2)


def make_audio_wav(path: str, seconds: float = 4.0) -> None:
    sr = 48000
    n = int(sr * seconds)
    with wave.open(path, "wb") as w:
        w.setnchannels(2)
        w.setsampwidth(2)
        w.setframerate(sr)
        chunk = bytearray()
        for i in range(n):
            env = min(1.0, i / 1000.0, (n - i) / 1000.0)
            s = int(4000 * env * math.sin(2.0 * math.pi * 440.0 * i / sr))
            chunk += struct.pack("<hh", s, s)
        w.writeframes(chunk)


def run_audio_test(wav_path: str, interactive_qos: bool) -> dict:
    cmd = ["aplay", wav_path]
    if interactive_qos:
        cmd = ["chrt", "-r", "15", "aplay", wav_path]
    t0 = time.monotonic()
    r = subprocess.run(cmd, capture_output=True, text=True, timeout=15)
    dt = round(time.monotonic() - t0, 2)
    stderr = r.stderr or ""
    underruns = stderr.lower().count("underrun")
    return {"ok": r.returncode == 0 and underruns == 0, "rc": r.returncode, "underruns": underruns, "wall_s": dt}


def run_xpu_realtime_vs_batch() -> dict:
    stop_batch = threading.Event()
    batch_done = [0]
    batch_spilled = [0]

    def flood_batch():
        i = 0
        while not stop_batch.is_set():
            op = "gpu_fill" if (i % 2 == 0) else "rms_norm_f16s8"
            payload = (
                {"op": "gpu_fill", "priority": "batch", "buf_bytes": 4 * 1024 * 1024, "batch": 4, "client": "m3-batch"}
                if op == "gpu_fill"
                else {"op": "rms_norm_f16s8", "priority": "batch", "batch": 64, "client": "m3-batch"}
            )
            try:
                res = xpud_post("/v1/submit", payload, timeout=15.0)
                j = res.get("job", res)
                batch_done[0] += 1
                if j.get("spilled"):
                    batch_spilled[0] += 1
            except Exception:
                pass
            i += 1

    flooders = [threading.Thread(target=flood_batch, daemon=True) for _ in range(2)]
    for t in flooders:
        t.start()
    time.sleep(0.3)

    rt_waits = []
    rt_elapsed = []
    for _ in range(8):
        res = xpud_post("/v1/submit", {"op": "rms_norm_f16s8", "priority": "realtime", "batch": 32, "client": "m3-rt"})
        j = res.get("job", res)
        if j.get("status") == "completed":
            rt_waits.append(float(j.get("queue_wait_ms", 0.0)))
            rt_elapsed.append(float(j.get("elapsed_ms", 0.0)))
        time.sleep(0.08)

    stop_batch.set()
    for t in flooders:
        t.join(timeout=5)

    rt_waits.sort()
    return {
        "rt_jobs": len(rt_waits),
        "rt_queue_wait_median_ms": round(rt_waits[len(rt_waits) // 2], 3) if rt_waits else -1,
        "rt_queue_wait_max_ms": round(rt_waits[-1], 3) if rt_waits else -1,
        "rt_elapsed_avg_ms": round(sum(rt_elapsed) / len(rt_elapsed), 3) if rt_elapsed else -1,
        "batch_completed": batch_done[0],
        "batch_spilled_by_guard": batch_spilled[0],
    }


def run_mpv_under_load(duration_s: float = 5.0) -> dict:
    out = subprocess.check_output(
        [
            "python3",
            "/usr/local/bin/bench_m1_media.py",
            "--players",
            "mpv",
            "--modes",
            "hw",
            "--clips",
            "1080p60_h264",
            "--duration",
            str(duration_s),
        ],
        text=True,
        timeout=30,
    )
    for line in out.splitlines():
        if line.startswith("{") and '"es-mpv"' in line:
            return json.loads(line)
    return {"error": "no mpv output"}


def run_phase(label: str, qos_on: bool, wav_path: str) -> dict:
    subprocess.run(["/usr/local/bin/megrez-qos", "apply" if qos_on else "reset"], check=False, stdout=subprocess.DEVNULL)
    time.sleep(0.3)

    dc_before = read_dc_underflow()
    stop_ev = multiprocessing.Event()
    burners = [multiprocessing.Process(target=cpu_burner, args=(stop_ev, qos_on)) for _ in range(4)]
    for b in burners:
        b.start()
    time.sleep(0.4)

    try:
        wakeup = measure_wakeup_latency(samples=250, period_ms=4.0, interactive_qos=qos_on)
        audio = run_audio_test(wav_path, interactive_qos=qos_on)
        mpv_res = run_mpv_under_load(duration_s=5.0)
        xpu_res = run_xpu_realtime_vs_batch()
    finally:
        stop_ev.set()
        for b in burners:
            b.join(timeout=3)
            if b.is_alive():
                b.terminate()

    dc_after = read_dc_underflow()
    return {
        "phase": label,
        "qos_on": qos_on,
        "wakeup_250hz": wakeup,
        "dc_underflow_delta": dc_after - dc_before,
        "audio_4s_under_100pct_cpu": audio,
        "es_mpv_1080p60_under_100pct_cpu": {
            "fps": mpv_res.get("fps"),
            "dropped": mpv_res.get("dropped"),
            "pixfmt": mpv_res.get("pixfmt"),
        },
        "xpud_realtime_vs_batch": xpu_res,
    }


def main() -> int:
    wav_path = "/tmp/m3_qos_audio_4s.wav"
    make_audio_wav(wav_path, seconds=4.0)

    # First measure idle baseline (no CPU burn) for reference
    subprocess.run(["/usr/local/bin/megrez-qos", "apply"], check=False, stdout=subprocess.DEVNULL)
    idle_wakeup = measure_wakeup_latency(samples=250, period_ms=4.0, interactive_qos=True)
    print("IDLE_BASELINE", json.dumps(idle_wakeup), flush=True)

    res_off = run_phase("load_4c_qos_off", qos_on=False, wav_path=wav_path)
    print("QOS_OFF", json.dumps(res_off), flush=True)

    res_on = run_phase("load_4c_qos_on", qos_on=True, wav_path=wav_path)
    print("QOS_ON", json.dumps(res_on), flush=True)

    # Leave system in QoS ON state
    subprocess.run(["/usr/local/bin/megrez-qos", "apply"], check=False, stdout=subprocess.DEVNULL)
    return 0


if __name__ == "__main__":
    sys.exit(main())
