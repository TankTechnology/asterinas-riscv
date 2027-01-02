#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""M4 >=30-Minute Mixed Heterogeneous Soak & Leak-Detection Suite for Megrez.

Continuously cycles across all major Megrez subsystems for `--minutes` (default 30):
  - Hantro VC8000D VPU 4K60/1080p60 zero-copy playback (`es-mpv` -> `drm_prime[nv12]`)
  - 4-core Vision DSP parallel `rms_norm_f16s8` via `aster-xpud`
  - PowerVR Vulkan 1.3 `gpu_fill` via `aster-xpud`
  - EIC7700 NPU `npu_infer` via `aster-xpud` (every 3rd cycle)
  - ALSA audio playback & Weston 2K scanout with M3 `megrez-qos` active

Monitors monotonic stability of `MemAvailable`, open FDs, `aster-xpud` & `weston`
RSS, `/proc/asterinas_dma`, `/proc/asterinas_xpu`, `/proc/asterinas_drm_scanout`,
and PVT SoC temperatures.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time
import urllib.request

XPUD_URL = "http://127.0.0.1:18770"
CLIPS = ["1080p60_h264", "4k60_h264", "4k60_hevc"]


def read_text(path: str) -> str:
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            return f.read().strip()
    except OSError:
        return ""


def read_mem_avail_kib() -> int:
    for line in read_text("/proc/meminfo").splitlines():
        if line.startswith("MemAvailable:"):
            return int(line.split()[1])
    return 0


def read_proc_rss_and_fds(name_pat: str, exact: bool = True) -> tuple[int, int, int]:
    args = ["pgrep", "-x" if exact else "-f", name_pat]
    try:
        pid = int(subprocess.check_output(args, text=True).strip().splitlines()[0])
    except Exception:
        return 0, 0, 0
    rss = 0
    for line in read_text(f"/proc/{pid}/status").splitlines():
        if line.startswith("VmRSS:"):
            rss = int(line.split()[1])
            break
    try:
        fds = len(os.listdir(f"/proc/{pid}/fd"))
    except OSError:
        fds = 0
    return pid, rss, fds


def read_dma() -> dict[str, int]:
    out: dict[str, int] = {}
    for tok in read_text("/proc/asterinas_dma").split():
        if "=" in tok:
            k, v = tok.split("=", 1)
            if v.isdigit():
                out[k] = int(v)
    return out


def read_xpu_metrics() -> dict:
    raw = read_text("/proc/asterinas_xpu")
    m_cpu = re.search(r"temp:cpu-thermal=(\d+)mC", raw)
    m_ddr = re.search(r"temp:ddr-thermal=(\d+)mC", raw)
    engines = {}
    for line in raw.splitlines():
        if not line.startswith("engine="):
            continue
        row = {}
        name = ""
        for tok in line.split():
            if "=" in tok:
                k, v = tok.split("=", 1)
                if k == "engine":
                    name = v
                elif v.isdigit():
                    row[k] = int(v)
        if name:
            engines[name] = row
    return {
        "cpu_c": round(int(m_cpu.group(1)) / 1000.0, 1) if m_cpu else 0.0,
        "ddr_c": round(int(m_ddr.group(1)) / 1000.0, 1) if m_ddr else 0.0,
        "engines": engines,
    }


def read_dc_underflow() -> int:
    m = re.search(r"underflow=(\d+)", read_text("/proc/asterinas_drm_scanout"))
    return int(m.group(1)) if m else 0


def read_uptime_s() -> float:
    return float((read_text("/proc/uptime").split() or ["0"])[0])


def xpud_submit(payload: dict, timeout: float = 30.0) -> dict:
    req = urllib.request.Request(
        f"{XPUD_URL}/v1/submit",
        data=json.dumps(payload).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=timeout) as r:
        d = json.loads(r.read().decode())
    return d.get("job", d)


def run_mpv_burst(clip_key: str, duration_s: float = 6.0) -> dict:
    try:
        out = subprocess.check_output(
            [
                "python3",
                "/usr/local/bin/bench_m1_media.py",
                "--players",
                "mpv",
                "--modes",
                "hw",
                "--clips",
                clip_key,
                "--duration",
                str(duration_s),
            ],
            text=True,
            timeout=45,
        )
    except subprocess.TimeoutExpired:
        subprocess.run(["pkill", "-9", "-x", "mpv"], check=False)
        raise
    for line in out.splitlines():
        if line.startswith("{") and '"es-mpv"' in line:
            return json.loads(line)
    return {"fps": 0.0, "dropped": -1, "timeout": True}


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--minutes", type=float, default=30.0)
    ap.add_argument("--log", default="/tmp/m4_soak_30m.jsonl")
    args = ap.parse_args()

    target_s = args.minutes * 60.0
    t_start = time.monotonic()
    uptime_start = read_uptime_s()
    dc_uf_start = read_dc_underflow()
    samples = []
    errors = []

    subprocess.run(["/usr/local/bin/megrez-qos", "apply"], check=False, stdout=subprocess.DEVNULL)

    cycle = 0
    with open(args.log, "w", encoding="utf-8") as logf:
        while time.monotonic() - t_start < target_s:
            cycle += 1
            clip = CLIPS[(cycle - 1) % len(CLIPS)]
            cyc_err = []

            # 1. VPU 4K60/1080p60 zero-copy playback burst
            mpv_res = {}
            try:
                mpv_res = run_mpv_burst(clip, duration_s=6.0)
                if mpv_res.get("timeout") or float(mpv_res.get("fps", 0)) < 50.0:
                    cyc_err.append(f"mpv:{clip}:fps={mpv_res.get('fps')}:to={mpv_res.get('timeout')}")
            except Exception as exc:
                cyc_err.append(f"mpv:{exc}")

            # 2. 4-core Vision DSP rms_norm_f16s8
            dsp_ms = 0.0
            try:
                j = xpud_submit({"op": "rms_norm_f16s8", "priority": "interactive", "batch": 128, "client": "m4-soak"})
                dsp_ms = float(j.get("elapsed_ms", 0.0))
                if j.get("status") != "completed":
                    cyc_err.append(f"dsp:{j.get('error')}")
            except Exception as exc:
                cyc_err.append(f"dsp:{exc}")

            # 3. PowerVR Vulkan 1.3 gpu_fill
            gpu_ms = 0.0
            try:
                j = xpud_submit({"op": "gpu_fill", "priority": "interactive", "buf_bytes": 16 * 1024 * 1024, "batch": 8, "client": "m4-soak"})
                gpu_ms = float(j.get("elapsed_ms", 0.0))
                if j.get("status") != "completed":
                    cyc_err.append(f"gpu:{j.get('error')}")
            except Exception as exc:
                cyc_err.append(f"gpu:{exc}")

            # 4. EIC7700 NPU inference every 3rd cycle
            npu_ms = None
            if cycle % 3 == 0:
                try:
                    j = xpud_submit({"op": "npu_infer", "priority": "interactive", "batch": 3, "client": "m4-soak"}, timeout=45.0)
                    npu_ms = float(j.get("elapsed_ms", 0.0))
                    if j.get("status") != "completed":
                        cyc_err.append(f"npu:{j.get('error')}")
                except Exception as exc:
                    cyc_err.append(f"npu:{exc}")

            # 5. Telemetry snapshot
            mem_avail_kib = read_mem_avail_kib()
            xpud_pid, xpud_rss, xpud_fds = read_proc_rss_and_fds("aster_xpud.py", exact=False)
            weston_pid, weston_rss, weston_fds = read_proc_rss_and_fds("weston", exact=True)
            dma = read_dma()
            xpu = read_xpu_metrics()
            dc_uf = read_dc_underflow()
            elapsed_s = round(time.monotonic() - t_start, 1)

            if dma.get("raw_paddr_escape_hatches", 0) != 0:
                cyc_err.append(f"dma_raw_paddr={dma.get('raw_paddr_escape_hatches')}")
            if dma.get("alias_rejections", 0) != 0:
                cyc_err.append(f"dma_alias_rej={dma.get('alias_rejections')}")
            if xpud_pid == 0 or weston_pid == 0:
                cyc_err.append(f"missing_proc:xpud={xpud_pid},weston={weston_pid}")

            ex = dma.get("coherency_flushes_executed", 0)
            el = dma.get("coherency_flushes_elided", 0)
            elision_pct = round(100.0 * el / max(1, ex + el), 2)

            rec = {
                "cycle": cycle,
                "elapsed_s": elapsed_s,
                "clip": clip,
                "mpv_fps": mpv_res.get("fps"),
                "mpv_dropped": mpv_res.get("dropped"),
                "dsp_ms": round(dsp_ms, 2),
                "gpu_ms": round(gpu_ms, 2),
                "npu_ms": round(npu_ms, 2) if npu_ms is not None else None,
                "mem_avail_mib": round(mem_avail_kib / 1024.0, 1),
                "xpud_rss_mib": round(xpud_rss / 1024.0, 2),
                "xpud_fds": xpud_fds,
                "weston_rss_mib": round(weston_rss / 1024.0, 2),
                "weston_fds": weston_fds,
                "dma_elision_pct": elision_pct,
                "dma_raw_paddr": dma.get("raw_paddr_escape_hatches", 0),
                "dc_underflow_delta": dc_uf - dc_uf_start,
                "cpu_c": xpu["cpu_c"],
                "ddr_c": xpu["ddr_c"],
                "vpu0_ok": xpu["engines"].get("vpu0", {}).get("completed", 0),
                "gpu0_ok": xpu["engines"].get("gpu0", {}).get("completed", 0),
                "errors": cyc_err,
            }
            samples.append(rec)
            errors.extend(cyc_err)
            logf.write(json.dumps(rec) + "\n")
            logf.flush()
            if cycle == 1 or cycle % 5 == 0 or cyc_err:
                print(json.dumps(rec), flush=True)

            # Brief pacing sleep so cycle cadence is ~18-22s
            rem = target_s - (time.monotonic() - t_start)
            if rem > 0:
                time.sleep(min(4.0, rem))

    uptime_end = read_uptime_s()
    # Steady-state leak evaluation: compare 2nd quarter vs final sample (skip initial warmup caches)
    base_idx = min(len(samples) - 1, max(2, len(samples) // 4))
    s_base = samples[base_idx]
    s_end = samples[-1]
    mem_drift_mib = round(s_end["mem_avail_mib"] - s_base["mem_avail_mib"], 1)
    xpud_rss_drift_mib = round(s_end["xpud_rss_mib"] - s_base["xpud_rss_mib"], 2)
    weston_rss_drift_mib = round(s_end["weston_rss_mib"] - s_base["weston_rss_mib"], 2)
    xpud_fd_drift = s_end["xpud_fds"] - s_base["xpud_fds"]
    weston_fd_drift = s_end["weston_fds"] - s_base["weston_fds"]

    summary = {
        "duration_s": round(time.monotonic() - t_start, 1),
        "uptime_delta_s": round(uptime_end - uptime_start, 1),
        "cycles": len(samples),
        "error_count": len(errors),
        "errors_sample": errors[:10],
        "steady_state_base_cycle": s_base["cycle"],
        "mem_avail_start_mib": s_base["mem_avail_mib"],
        "mem_avail_end_mib": s_end["mem_avail_mib"],
        "mem_drift_mib": mem_drift_mib,
        "xpud_rss_drift_mib": xpud_rss_drift_mib,
        "weston_rss_drift_mib": weston_rss_drift_mib,
        "xpud_fd_drift": xpud_fd_drift,
        "weston_fd_drift": weston_fd_drift,
        "max_cpu_c": max(s["cpu_c"] for s in samples),
        "max_ddr_c": max(s["ddr_c"] for s in samples),
        "dc_underflow_delta": s_end["dc_underflow_delta"],
        "dma_elision_pct": s_end["dma_elision_pct"],
        "dma_raw_paddr": s_end["dma_raw_paddr"],
        "pass": (
            len(errors) == 0
            and (uptime_end - uptime_start) >= target_s - 5.0
            and s_end["dc_underflow_delta"] == 0
            and s_end["dma_raw_paddr"] == 0
            and mem_drift_mib > -256.0
            and xpud_rss_drift_mib < 32.0
            and weston_rss_drift_mib < 64.0
            and xpud_fd_drift <= 4
            and weston_fd_drift <= 8
        ),
    }
    print("SOAK_SUMMARY " + json.dumps(summary), flush=True)
    return 0 if summary["pass"] else 1


if __name__ == "__main__":
    sys.exit(main())
