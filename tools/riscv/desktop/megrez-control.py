#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Megrez Unified Control Center & Live XPU/Hardware Monitor (port 7701).

Zero-dependency Python 3 live hardware & heterogeneous compute control center
for Asterinas on Milk-V Megrez (ESWIN EIC7700X):
  - Live PVT CPU/DDR temperatures, core voltages & PWM Fan RPM/mode controls
  - Live SiFive P550 CPU frequency (1.5..1.8 GHz) & power profile switcher
  - Live I2C power rail telemetry (`/sys/class/hwmon/`: ES5340 / INA226)
  - Unified `aster-xpud` (http://127.0.0.1:18770) + `/proc/asterinas_xpu`
    8-engine status (gpu0, vpu0, dsp0..3, npu0, dc0), DMA coherency L3 flush
    elision (`/proc/asterinas_dma`), recent jobs, and 1-click XPU test submit
  - ALSA audio output one-click presets (HDMI / 3.5mm Headphone / Both), volume,
    mute, and test tone
  - Unified 2K HiDPI scale & Foreground Interactive QoS control
  - Hardware RTC status + 1-click RTC sync, disk/memory/watchdog telemetry
"""

from __future__ import annotations

import argparse
import fcntl
import glob
import http.server
import json
import math
import os
import re
import shutil
import socket
import struct
import subprocess
import time
import urllib.error
import urllib.parse
import urllib.request
import wave
from pathlib import Path
from typing import Any

RTC_RD_TIME = 0x80247009
RTC_SET_TIME = 0x4024700A
MIN_PLAUSIBLE_EPOCH = 1_577_836_800  # 2020-01-01 00:00:00 UTC
XPUD_BASE_URL = os.environ.get("ASTER_XPUD_HTTP", "http://127.0.0.1:18770")


def read_text(path: str | Path, default: str = "") -> str:
    try:
        return Path(path).read_text(encoding="utf-8", errors="replace").strip()
    except OSError:
        return default


def write_text(path: str | Path, value: str) -> None:
    Path(path).write_text(value + "\n", encoding="utf-8")


def xpud_request(path: str, payload: dict[str, Any] | None = None, timeout: float = 15.0) -> dict[str, Any]:
    url = f"{XPUD_BASE_URL}{path}"
    data = json.dumps(payload).encode("utf-8") if payload is not None else None
    headers = {"Content-Type": "application/json"} if data is not None else {}
    req = urllib.request.Request(url, data=data, headers=headers, method="POST" if data is not None else "GET")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return json.loads(resp.read().decode("utf-8", errors="replace"))
    except Exception as exc:
        return {"ok": False, "available": False, "error": str(exc)}


def read_proc_xpu() -> dict[str, Any]:
    engines = []
    summary = ""
    raw = read_text("/proc/asterinas_xpu", "")
    for line in raw.splitlines():
        if line.startswith("summary "):
            summary = line
            continue
        if not line.startswith("engine="):
            continue
        row: dict[str, Any] = {}
        for tok in line.split():
            if "=" not in tok:
                continue
            k, v = tok.split("=", 1)
            row[k] = int(v) if v.isdigit() else v
        engines.append(row)
    return {"summary": summary, "engines": engines}


def read_proc_dma() -> dict[str, Any]:
    out: dict[str, Any] = {}
    for tok in read_text("/proc/asterinas_dma", "").split():
        if "=" in tok:
            k, v = tok.split("=", 1)
            out[k] = int(v) if v.isdigit() else v
    ex = int(out.get("coherency_flushes_executed", 0))
    el = int(out.get("coherency_flushes_elided", 0))
    total = ex + el
    out["elision_pct"] = round(100.0 * el / total, 2) if total > 0 else 100.0
    return out


def read_hidpi_scale() -> str:
    for line in read_text("/etc/megrez-desktop.env", "").splitlines():
        if line.startswith("MEGREZ_HIDPI_SCALE="):
            return line.split("=", 1)[1].strip() or "1.25"
    return "1.25"


def read_qos_state() -> dict[str, Any]:
    inter_dir = Path("/sys/fs/cgroup/interactive.slice")
    batch_dir = Path("/sys/fs/cgroup/batch.slice")
    weston_policy = "unknown"
    weston_pid = ""
    try:
        pids = subprocess.check_output(["pgrep", "-x", "weston"], text=True, timeout=2).split()
        if pids:
            weston_pid = pids[0]
            out = subprocess.check_output(["chrt", "-p", weston_pid], text=True, timeout=2)
            m_pol = re.search(r"policy:\s*(\S+)", out)
            m_pri = re.search(r"priority:\s*(\d+)", out)
            if m_pol:
                weston_policy = f"{m_pol.group(1)}({m_pri.group(1) if m_pri else '0'})"
    except Exception:
        pass
    inter_procs = len(read_text(inter_dir / "cgroup.procs", "").splitlines()) if inter_dir.is_dir() else 0
    batch_procs = len(read_text(batch_dir / "cgroup.procs", "").splitlines()) if batch_dir.is_dir() else 0
    return {
        "enabled": inter_dir.is_dir() and batch_dir.is_dir(),
        "interactive_weight": read_text(inter_dir / "cpu.weight", "N/A") if inter_dir.is_dir() else "N/A",
        "batch_weight": read_text(batch_dir / "cpu.weight", "N/A") if batch_dir.is_dir() else "N/A",
        "interactive_procs": inter_procs,
        "batch_procs": batch_procs,
        "weston_pid": weston_pid,
        "weston_sched": weston_policy,
    }


def read_rtc_dev(dev_path: str) -> dict[str, Any]:
    info: dict[str, Any] = {"dev": dev_path, "ok": False}
    name_idx = Path(dev_path).name
    sys_dir = Path("/sys/class/rtc") / name_idx
    if sys_dir.is_dir():
        info["name"] = read_text(sys_dir / "name", name_idx)
        info["hctosys"] = read_text(sys_dir / "hctosys", "0") == "1"
    else:
        info["name"] = name_idx
        info["hctosys"] = False
    try:
        fd = os.open(dev_path, os.O_RDONLY)
        try:
            raw = fcntl.ioctl(fd, RTC_RD_TIME, bytes(36))
            sec, mn, hr, mday, mon, yr, _wday, _yday, _dst = struct.unpack("9i", raw)
            info["utc"] = f"{yr + 1900:04d}-{mon + 1:02d}-{mday:02d} {hr:02d}:{mn:02d}:{sec:02d}"
            info["ok"] = True
        finally:
            os.close(fd)
    except OSError as exc:
        info["error"] = str(exc)
    return info


def sync_all_rtcs_from_system() -> dict[str, Any]:
    now_epoch = time.time()
    if now_epoch < MIN_PLAUSIBLE_EPOCH:
        return {
            "ok": False,
            "error": f"system clock not yet synced ({int(now_epoch)} < {MIN_PLAUSIBLE_EPOCH})",
        }
    now = time.gmtime(now_epoch)
    tm_pack = struct.pack(
        "9i",
        now.tm_sec,
        now.tm_min,
        now.tm_hour,
        now.tm_mday,
        now.tm_mon - 1,
        now.tm_year - 1900,
        (now.tm_wday + 1) % 7,
        now.tm_yday - 1,
        0,
    )
    results = []
    for dev in sorted(glob.glob("/dev/rtc*")):
        entry: dict[str, Any] = {"dev": dev, "ok": False}
        try:
            fd = os.open(dev, os.O_RDWR)
            try:
                fcntl.ioctl(fd, RTC_SET_TIME, tm_pack)
                entry["ok"] = True
                entry["written_utc"] = time.strftime("%Y-%m-%d %H:%M:%S", now)
            finally:
                os.close(fd)
        except OSError as exc:
            entry["error"] = str(exc)
        results.append(entry)
    return {"ok": any(r["ok"] for r in results), "results": results}


def read_thermal() -> dict[str, Any]:
    zones = []
    for zp in sorted(glob.glob("/sys/class/thermal/thermal_zone*")):
        p = Path(zp)
        temp_mc = read_text(p / "temp", "0")
        volt_mv = read_text(p / "voltage_mv", "N/A")
        try:
            temp_c = round(int(temp_mc) / 1000.0, 2)
        except ValueError:
            temp_c = None
        zones.append(
            {
                "id": p.name,
                "type": read_text(p / "type", p.name),
                "temp_c": temp_c,
                "voltage_mv": int(volt_mv) if volt_mv.isdigit() else None,
                "mode": read_text(p / "mode", "unknown"),
                "policy": read_text(p / "policy", "step_wise"),
            }
        )

    coolers = []
    for cp in sorted(glob.glob("/sys/class/thermal/cooling_device*")):
        p = Path(cp)
        rpm_raw = read_text(p / "rpm", "N/A")
        coolers.append(
            {
                "id": p.name,
                "type": read_text(p / "type", p.name),
                "cur_state": int(read_text(p / "cur_state", "0") or 0),
                "max_state": int(read_text(p / "max_state", "0") or 0),
                "rpm": int(rpm_raw) if rpm_raw.isdigit() else None,
            }
        )
    return {"zones": zones, "coolers": coolers}


def read_cpufreq() -> dict[str, Any]:
    base = Path("/sys/devices/system/cpu/cpufreq/policy0")
    if not base.is_dir():
        return {"available": False}
    cur = read_text(base / "scaling_cur_freq", "0")
    avail_raw = read_text(base / "scaling_available_frequencies", "")
    avail = [int(x) for x in avail_raw.split() if x.isdigit()]
    return {
        "available": True,
        "cur_khz": int(cur) if cur.isdigit() else 0,
        "cur_ghz": round(int(cur) / 1_000_000.0, 2) if cur.isdigit() else 0.0,
        "governor": read_text(base / "scaling_governor", "unknown"),
        "available_khz": avail,
    }


def read_hwmon() -> list[dict[str, Any]]:
    sensors = []
    for hp in sorted(glob.glob("/sys/class/hwmon/hwmon*")):
        p = Path(hp)
        mv = read_text(p / "in1_input", "")
        ma = read_text(p / "curr1_input", "")
        uw = read_text(p / "power1_input", "")
        sensors.append(
            {
                "id": p.name,
                "name": read_text(p / "name", p.name),
                "label": read_text(p / "in1_label", p.name),
                "voltage_mv": int(mv) if mv.lstrip("-").isdigit() else None,
                "current_ma": int(ma) if ma.lstrip("-").isdigit() else None,
                "power_w": round(int(uw) / 1_000_000.0, 3) if uw.isdigit() else None,
            }
        )
    return sensors


def read_audio() -> dict[str, Any]:
    info: dict[str, Any] = {
        "card": "none",
        "volume": 100,
        "master_on": True,
        "hdmi_on": True,
        "headphone_on": True,
    }
    try:
        out = subprocess.check_output(
            ["amixer", "contents"], stderr=subprocess.DEVNULL, text=True, timeout=3
        )
        blocks = re.split(r"(?=numid=)", out)
        for blk in blocks:
            if "Master Playback Volume" in blk:
                m = re.search(r":\s*values=(\d+)", blk)
                if m:
                    info["volume"] = int(m.group(1))
            elif "Master Playback Switch" in blk:
                m = re.search(r":\s*values=(on|off)", blk)
                if m:
                    info["master_on"] = m.group(1) == "on"
            elif "HDMI Playback Switch" in blk:
                m = re.search(r":\s*values=(on|off)", blk)
                if m:
                    info["hdmi_on"] = m.group(1) == "on"
            elif "Headphone Playback Switch" in blk:
                m = re.search(r":\s*values=(on|off)", blk)
                if m:
                    info["headphone_on"] = m.group(1) == "on"
        cards = read_text("/proc/asound/cards", "")
        info["card"] = cards.splitlines()[0].strip() if cards else "card 0"
    except Exception as exc:
        info["error"] = str(exc)
    return info


def read_system_health() -> dict[str, Any]:
    mem_total = mem_avail = 0
    for line in read_text("/proc/meminfo").splitlines():
        parts = line.split()
        if len(parts) >= 2 and parts[1].isdigit():
            if parts[0] == "MemTotal:":
                mem_total = int(parts[1])
            elif parts[0] == "MemAvailable:":
                mem_avail = int(parts[1])

    load = read_text("/proc/loadavg", "0 0 0").split()[:3]
    uptime_s = float((read_text("/proc/uptime", "0").split() or ["0"])[0])
    cmdline = read_text("/proc/cmdline", "")
    reboot_match = re.search(r"asterinas\.reboot_after=(\d+)", cmdline)
    reboot_after = int(reboot_match.group(1)) if reboot_match else None
    wdt_active = "asterinas.hardware_watchdog_handoff=1" in cmdline

    disks = []
    for mp in ("/", "/data"):
        if os.path.ismount(mp) or mp == "/":
            try:
                du = shutil.disk_usage(mp)
                disks.append(
                    {
                        "mount": mp,
                        "used_gb": round(du.used / (1024**3), 2),
                        "total_gb": round(du.total / (1024**3), 2),
                        "pct": round(du.used * 100.0 / max(du.total, 1), 1),
                    }
                )
            except OSError:
                pass

    ip_addr = ""
    try:
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.connect(("8.8.8.8", 80))
        ip_addr = s.getsockname()[0]
        s.close()
    except OSError:
        ip_addr = "local"

    return {
        "hostname": socket.gethostname(),
        "utc_now": time.strftime("%Y-%m-%d %H:%M:%S UTC", time.gmtime()),
        "uptime_sec": int(uptime_s),
        "loadavg": load,
        "mem_total_mib": mem_total // 1024,
        "mem_used_mib": max(0, mem_total - mem_avail) // 1024,
        "disks": disks,
        "ip": ip_addr,
        "reboot_after_sec": reboot_after,
        "reboot_remaining_sec": max(0, reboot_after - int(uptime_s)) if reboot_after else None,
        "watchdog_active": wdt_active,
    }


def collect_snapshot() -> dict[str, Any]:
    xpud_status = xpud_request("/v1/status", timeout=2.0)
    return {
        "system": read_system_health(),
        "thermal": read_thermal(),
        "cpufreq": read_cpufreq(),
        "hwmon": read_hwmon(),
        "rtcs": [read_rtc_dev(d) for d in sorted(glob.glob("/dev/rtc*"))],
        "audio": read_audio(),
        "xpu": read_proc_xpu(),
        "dma": read_proc_dma(),
        "xpud": xpud_status,
        "desktop": {
            "hidpi_scale": read_hidpi_scale(),
            "qos": read_qos_state(),
        },
    }


def set_fan_mode(mode: str, state: int | None = None) -> dict[str, Any]:
    zones = sorted(glob.glob("/sys/class/thermal/thermal_zone*"))
    cooler = Path("/sys/class/thermal/cooling_device0/cur_state")
    if mode == "auto":
        for zp in zones:
            write_text(Path(zp) / "mode", "enabled")
        return {"ok": True, "mode": "auto"}
    if state is None:
        return {"ok": False, "error": "state required for manual mode"}
    for zp in zones:
        write_text(Path(zp) / "mode", "disabled")
    write_text(cooler, str(max(0, min(4, int(state)))))
    return {"ok": True, "mode": "manual", "state": int(state)}


def set_cpu_freq(freq_khz: int) -> dict[str, Any]:
    p = Path("/sys/devices/system/cpu/cpufreq/policy0/scaling_setspeed")
    write_text(p, str(int(freq_khz)))
    return {"ok": True, "cur_khz": int(read_text("/sys/devices/system/cpu/cpufreq/policy0/scaling_cur_freq", "0"))}


def set_audio(payload: dict[str, Any]) -> dict[str, Any]:
    preset = payload.get("preset")
    if preset in ("hdmi", "headphone", "both"):
        payload = dict(payload)
        payload["master_on"] = True
        payload["hdmi_on"] = preset in ("hdmi", "both")
        payload["headphone_on"] = preset in ("headphone", "both")
    if "volume" in payload:
        vol = max(0, min(100, int(payload["volume"])))
        subprocess.run(["amixer", "sset", "Master", f"{vol}%"], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if "master_on" in payload:
        subprocess.run(["amixer", "sset", "Master", "unmute" if payload["master_on"] else "mute"], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if "hdmi_on" in payload:
        subprocess.run(["amixer", "sset", "HDMI", "on" if payload["hdmi_on"] else "off"], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if "headphone_on" in payload:
        subprocess.run(["amixer", "sset", "Headphone", "on" if payload["headphone_on"] else "off"], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if payload.get("test_tone"):
        wav = "/tmp/megrez-test-tone.wav"
        with wave.open(wav, "wb") as w:
            w.setnchannels(2)
            w.setsampwidth(2)
            w.setframerate(48000)
            frames = bytearray()
            for i in range(48000 // 3):
                env = min(1.0, i / 480.0, (48000 // 3 - i) / 480.0)
                s = int(10000 * env * math.sin(2.0 * math.pi * 523.25 * i / 48000.0))
                frames += struct.pack("<hh", s, s)
            w.writeframes(frames)
        subprocess.Popen(["aplay", "-q", wav], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return {"ok": True, "audio": read_audio()}


def set_hidpi(scale: str) -> dict[str, Any]:
    if scale not in ("1.0", "1.25", "1.5", "2.0"):
        return {"ok": False, "error": f"unsupported scale: {scale}"}
    if os.path.exists("/usr/local/bin/megrez-hidpi"):
        out = subprocess.check_output(["/usr/local/bin/megrez-hidpi", scale], text=True, timeout=5)
        return {"ok": True, "scale": scale, "detail": out.strip()}
    return {"ok": False, "error": "/usr/local/bin/megrez-hidpi not installed"}


def set_qos(action: str) -> dict[str, Any]:
    if not os.path.exists("/usr/local/bin/megrez-qos"):
        return {"ok": False, "error": "/usr/local/bin/megrez-qos not installed"}
    if action not in ("apply", "reset", "status"):
        return {"ok": False, "error": f"invalid action: {action}"}
    out = subprocess.check_output(["/usr/local/bin/megrez-qos", action], text=True, timeout=5)
    return {"ok": True, "qos": read_qos_state(), "detail": out.strip()}


HTML_PAGE = r"""<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>Megrez Unified Control Center — Asterinas</title>
<style>
  :root {
    --bg: #0b0f17; --card: rgba(22, 28, 42, 0.88); --border: rgba(255,255,255,0.09);
    --text: #eef2f8; --muted: #8b96ab; --blue: #4f8cff; --green: #34d399;
    --amber: #fbbf24; --rose: #fb7185; --purple: #a78bfa;
    --mono: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    --sans: "WenQuanYi Micro Hei", -apple-system, BlinkMacSystemFont, system-ui, sans-serif;
  }
  * { box-sizing: border-box; }
  body { margin:0; font-family:var(--sans); color:var(--text); background: radial-gradient(circle at 12% 0%, #16223a 0%, var(--bg) 56%); min-height:100vh; font-size:14px; }
  header { position:sticky; top:0; z-index:10; backdrop-filter:blur(14px); background:rgba(11,15,23,0.88); border-bottom:1px solid var(--border); padding:14px 24px; display:flex; align-items:center; justify-content:space-between; flex-wrap:wrap; gap:12px; }
  .brand { display:flex; align-items:center; gap:12px; }
  .logo { width:36px; height:36px; border-radius:10px; background:linear-gradient(135deg,#4f8cff,#34d399); display:grid; place-items:center; font-weight:800; color:#fff; font-size:17px; }
  h1 { margin:0; font-size:16px; }
  .sub { font-size:12px; color:var(--muted); }
  .pills { display:flex; gap:8px; flex-wrap:wrap; }
  .pill { padding:4px 11px; border-radius:999px; font-size:12px; background:rgba(255,255,255,0.06); border:1px solid var(--border); display:inline-flex; align-items:center; gap:6px; font-family:var(--mono); }
  .dot { width:8px; height:8px; border-radius:50%; background:var(--green); }
  .dot.amber { background:var(--amber); }
  main { max-width:1440px; margin:0 auto; padding:20px 24px 48px; display:grid; grid-template-columns:repeat(auto-fit, minmax(380px, 1fr)); gap:18px; }
  .card { background:var(--card); border:1px solid var(--border); border-radius:14px; padding:16px 18px; box-shadow:0 12px 30px rgba(0,0,0,0.28); }
  .card.wide { grid-column: 1 / -1; }
  .card-title { font-size:14px; font-weight:650; margin:0 0 12px; display:flex; justify-content:space-between; align-items:center; gap:8px; }
  .metric-grid { display:grid; grid-template-columns:repeat(auto-fit, minmax(155px, 1fr)); gap:10px; margin-bottom:12px; }
  .metric { background:rgba(255,255,255,0.04); border:1px solid var(--border); border-radius:10px; padding:10px 12px; }
  .metric .lbl { font-size:11.5px; color:var(--muted); }
  .metric .val { font-size:19px; font-weight:700; font-family:var(--mono); margin-top:2px; }
  .metric .ext { font-size:11px; color:var(--muted); font-family:var(--mono); margin-top:2px; }
  .btn-row { display:flex; flex-wrap:wrap; gap:8px; margin-top:8px; }
  .btn { border:1px solid var(--border); background:rgba(255,255,255,0.07); color:var(--text); padding:7px 12px; border-radius:8px; cursor:pointer; font-size:12.5px; font-weight:550; }
  .btn:hover { background:rgba(255,255,255,0.15); }
  .btn.active { background:var(--blue); border-color:transparent; color:#fff; }
  .btn.green { background:rgba(52,211,153,0.18); border-color:rgba(52,211,153,0.4); color:var(--green); }
  .btn.purple { background:rgba(167,139,250,0.18); border-color:rgba(167,139,250,0.4); color:var(--purple); }
  .row { display:flex; align-items:center; justify-content:space-between; padding:6px 0; border-bottom:1px solid rgba(255,255,255,0.05); gap:10px; }
  .row:last-child { border-bottom:none; }
  table { width:100%; border-collapse:collapse; font-size:12px; font-family:var(--mono); }
  th, td { text-align:left; padding:6px 8px; border-bottom:1px solid rgba(255,255,255,0.06); }
  th { color:var(--muted); font-weight:600; }
  input[type=range] { width:100%; accent-color:var(--blue); cursor:pointer; }
  .mono { font-family:var(--mono); }
  .ok { color:var(--green); }
  .warn { color:var(--amber); }
  .err { color:var(--rose); }
</style>
</head>
<body>
<header>
  <div class="brand">
    <div class="logo">M</div>
    <div>
      <h1>Milk-V Megrez 统一控制台 · Cockpit + aster-xpud</h1>
      <div class="sub">Asterinas Safe-Rust Framekernel · EIC7700X (P550 4C + PowerVR + Hantro VPU + 4×DSP + NPU + DC8000)</div>
    </div>
  </div>
  <div class="pills">
    <span class="pill"><span class="dot"></span><span id="p-clock">--</span></span>
    <span class="pill"><span class="dot"></span><span id="p-dma">DMA Elision --</span></span>
    <span class="pill"><span class="dot amber"></span><span id="p-guard">Uptime --</span></span>
  </div>
</header>
<main>
  <section class="card wide">
    <div class="card-title">
      <span>异构 8 引擎调度与零拷贝 DMA 控制台 (aster-xpud + /proc/asterinas_xpu)</span>
      <span class="sub mono" id="xpud-status">--</span>
    </div>
    <div class="metric-grid" id="xpu-engines-grid"></div>
    <div class="btn-row">
      <button class="btn purple" onclick="submitXpu({op:'rms_norm_f16s8', priority:'interactive', batch:128, client:'cockpit'})">一键压测 4 核 Vision DSP</button>
      <button class="btn purple" onclick="submitXpu({op:'gpu_fill', priority:'interactive', buf_bytes:16777216, client:'cockpit'})">一键压测 PowerVR Vulkan GPU</button>
      <button class="btn purple" onclick="submitXpu({op:'npu_infer', priority:'interactive', client:'cockpit'})">一键测试 EIC7700 NPU</button>
      <span class="sub mono" id="xpu-submit-msg" style="align-self:center;"></span>
    </div>
    <div style="margin-top:12px; overflow-x:auto;">
      <table>
        <thead><tr><th>Job</th><th>Op</th><th>Priority</th><th>Target</th><th>Status</th><th>Queue</th><th>Elapsed</th><th>Detail</th></tr></thead>
        <tbody id="xpu-jobs-body"><tr><td colspan="8" class="sub">暂无历史作业</td></tr></tbody>
      </table>
    </div>
  </section>

  <section class="card">
    <div class="card-title"><span>音频输出一键切换 (HDMI + ES8388 3.5mm)</span><span class="sub mono" id="audio-card">--</span></div>
    <div class="btn-row" style="margin-bottom:10px;">
      <button class="btn" id="btn-preset-hdmi" onclick="postAudio({preset:'hdmi'})">仅 HDMI</button>
      <button class="btn" id="btn-preset-hp" onclick="postAudio({preset:'headphone'})">仅 3.5mm 耳机</button>
      <button class="btn" id="btn-preset-both" onclick="postAudio({preset:'both'})">双路同时输出</button>
      <button class="btn green" onclick="postAudio({test_tone:true})">测试音</button>
    </div>
    <div class="row"><span>主音量 (<span class="mono" id="vol-val">100%</span>)</span><button class="btn" id="btn-mute" onclick="toggleAudio('master_on')">静音</button></div>
    <input type="range" id="vol-slider" min="0" max="100" value="100" onchange="postAudio({volume: parseInt(this.value)})" oninput="document.getElementById('vol-val').textContent=this.value+'%'" />
  </section>

  <section class="card">
    <div class="card-title"><span>2K HiDPI 缩放与前台交互 QoS 保障</span><span class="sub mono" id="qos-tag">--</span></div>
    <div class="metric-grid">
      <div class="metric"><div class="lbl">2K HiDPI 缩放</div><div class="val" id="hidpi-val">--</div><div class="ext">Firefox / GTK / 终端统一</div></div>
      <div class="metric"><div class="lbl">Weston 合成器调度</div><div class="val" style="font-size:15px;" id="weston-sched">--</div><div class="ext" id="cgroup-info">--</div></div>
    </div>
    <div class="btn-row">
      <button class="btn" id="btn-scale-1.0" onclick="setHidpi('1.0')">1.0×</button>
      <button class="btn" id="btn-scale-1.25" onclick="setHidpi('1.25')">1.25× (2K推荐)</button>
      <button class="btn" id="btn-scale-1.5" onclick="setHidpi('1.5')">1.5×</button>
      <button class="btn" id="btn-scale-2.0" onclick="setHidpi('2.0')">2.0×</button>
      <button class="btn green" onclick="setQos('apply')">启用前台 QoS</button>
    </div>
  </section>

  <section class="card">
    <div class="card-title"><span>温度与风扇控制 (PVT + PWM)</span><span class="sub mono" id="fan-mode-tag">--</span></div>
    <div class="metric-grid" id="thermal-grid"></div>
    <div class="metric">
      <div class="lbl">风扇转速与挡位 (PWM0 + Tach)</div>
      <div class="val" id="fan-rpm">-- RPM</div>
      <div class="ext" id="fan-state">State --</div>
    </div>
    <div class="btn-row">
      <button class="btn" id="btn-fan-auto" onclick="setFan('auto',null)">自动温控</button>
      <button class="btn" id="btn-fan-0" onclick="setFan('manual',0)">静音 (0挡)</button>
      <button class="btn" id="btn-fan-2" onclick="setFan('manual',2)">均衡 (2挡)</button>
      <button class="btn" id="btn-fan-4" onclick="setFan('manual',4)">强冷 (4挡)</button>
    </div>
  </section>

  <section class="card">
    <div class="card-title"><span>CPU 调频与板级电源 (DVFS + hwmon)</span><span class="sub mono" id="cpu-gov">--</span></div>
    <div class="metric-grid">
      <div class="metric"><div class="lbl">当前主频</div><div class="val" id="cpu-freq">-- GHz</div><div class="ext" id="cpu-khz">-- kHz</div></div>
      <div class="metric"><div class="lbl">内存 / 负载</div><div class="val" style="font-size:16px;" id="sys-mem">--</div><div class="ext" id="sys-load">--</div></div>
    </div>
    <div class="btn-row" id="freq-btns"></div>
    <div id="hwmon-list" style="margin-top:10px;"></div>
  </section>

  <section class="card">
    <div class="card-title"><span>实时时钟 (RTC) 与存储状态</span><button class="btn green" onclick="syncRtc()">写入系统时间到 RTC</button></div>
    <div id="rtc-list"></div>
    <div id="disk-list" style="margin-top:10px;"></div>
  </section>
</main>
<script>
let lastState = null;
async function refresh() {
  try {
    const [rState, rJobs] = await Promise.all([fetch('/api/state'), fetch('/api/xpu/jobs?limit=8')]);
    const s = await rState.json();
    const jobsData = await rJobs.json();
    lastState = s;

    document.getElementById('p-clock').textContent = s.system.utc_now;
    const dma = s.dma || {};
    document.getElementById('p-dma').textContent = `DMA Elision ${dma.elision_pct ?? '--'}% · raw=${dma.raw_paddr_escape_hatches ?? 0}`;
    const rem = s.system.reboot_remaining_sec;
    document.getElementById('p-guard').textContent = rem !== null
      ? `安全重启 ${Math.floor(rem/60)}m${rem%60}s · WDT=${s.system.watchdog_active?'ON':'OFF'}`
      : `Uptime ${s.system.uptime_sec}s · WDT=${s.system.watchdog_active?'ON':'OFF'}`;

    // XPU 8 engines
    const xd = s.xpud && s.xpud.daemon ? s.xpud.daemon : null;
    document.getElementById('xpud-status').textContent = xd
      ? `aster-xpud pid=${xd.pid} · jobs=${xd.totals.completed}/${xd.totals.submitted} · spilled=${xd.totals.spilled}`
      : 'aster-xpud offline';
    const engs = (s.xpu && s.xpu.engines) || [];
    document.getElementById('xpu-engines-grid').innerHTML = engs.map(e => `
      <div class="metric">
        <div class="lbl">${e.engine} (${e.kind})</div>
        <div class="val">${e.completed ?? 0} <span class="sub">ok</span></div>
        <div class="ext">in_flight=${e.in_flight ?? 0} · fail=${e.failed ?? 0} · last=${e.last_us ?? 0}us</div>
      </div>`).join('');

    const jobs = (jobsData && jobsData.jobs) || [];
    document.getElementById('xpu-jobs-body').innerHTML = jobs.length
      ? jobs.slice().reverse().map(j => `<tr>
          <td>#${j.job_id}</td><td>${j.op}</td><td>${j.priority}</td>
          <td>${(j.target_engines||[]).join(',')}</td>
          <td class="${j.status==='completed'?'ok':(j.status==='failed'?'err':'warn')}">${j.status}</td>
          <td>${j.queue_wait_ms}ms</td><td>${j.elapsed_ms}ms</td><td>${j.detail || j.reason || ''}</td>
        </tr>`).join('')
      : '<tr><td colspan="8" class="sub">暂无历史作业（可点击上方一键压测按钮触发）</td></tr>';

    // Audio
    const a = s.audio;
    document.getElementById('audio-card').textContent = a.card;
    document.getElementById('vol-slider').value = a.volume;
    document.getElementById('vol-val').textContent = a.volume + '%';
    const bm = document.getElementById('btn-mute');
    bm.textContent = a.master_on ? '静音: 关 (发声)' : '已静音';
    bm.className = a.master_on ? 'btn active' : 'btn';
    const mode = (a.hdmi_on && a.headphone_on) ? 'both' : (a.hdmi_on ? 'hdmi' : (a.headphone_on ? 'hp' : 'none'));
    ['hdmi','hp','both'].forEach(k => document.getElementById('btn-preset-'+k).classList.toggle('active', mode === k));

    // HiDPI & QoS
    const sc = s.desktop.hidpi_scale;
    document.getElementById('hidpi-val').textContent = sc + '×';
    ['1.0','1.25','1.5','2.0'].forEach(k => {
      const el = document.getElementById('btn-scale-'+k);
      if (el) el.classList.toggle('active', sc === k);
    });
    const q = s.desktop.qos;
    document.getElementById('qos-tag').textContent = q.enabled ? 'ACTIVE' : 'DEFAULT';
    document.getElementById('weston-sched').textContent = q.weston_sched || '--';
    document.getElementById('cgroup-info').textContent = `interactive(w=${q.interactive_weight}, n=${q.interactive_procs}) vs batch(w=${q.batch_weight}, n=${q.batch_procs})`;

    // Thermal & Fan
    const tg = document.getElementById('thermal-grid');
    tg.innerHTML = s.thermal.zones.map(z => `
      <div class="metric">
        <div class="lbl">${z.type} (${z.id})</div>
        <div class="val">${z.temp_c !== null ? z.temp_c.toFixed(1)+' °C' : 'N/A'}</div>
        <div class="ext">${z.voltage_mv !== null ? z.voltage_mv+' mV' : ''} · ${z.mode}</div>
      </div>`).join('');
    const autoOn = s.thermal.zones.length > 0 && s.thermal.zones[0].mode === 'enabled';
    document.getElementById('fan-mode-tag').textContent = autoOn ? 'AUTO' : 'MANUAL';
    const c0 = s.thermal.coolers[0];
    if (c0) {
      document.getElementById('fan-rpm').textContent = (c0.rpm !== null ? c0.rpm : '--') + ' RPM';
      document.getElementById('fan-state').textContent = `State ${c0.cur_state} / ${c0.max_state} (${c0.type})`;
      ['btn-fan-auto','btn-fan-0','btn-fan-2','btn-fan-4'].forEach(id => document.getElementById(id).classList.remove('active'));
      if (autoOn) document.getElementById('btn-fan-auto').classList.add('active');
      else if (document.getElementById('btn-fan-'+c0.cur_state)) document.getElementById('btn-fan-'+c0.cur_state).classList.add('active');
    }

    // CPUFreq & hwmon
    if (s.cpufreq.available) {
      document.getElementById('cpu-freq').textContent = s.cpufreq.cur_ghz.toFixed(2) + ' GHz';
      document.getElementById('cpu-khz').textContent = s.cpufreq.cur_khz + ' kHz';
      document.getElementById('cpu-gov').textContent = s.cpufreq.governor;
      document.getElementById('freq-btns').innerHTML = s.cpufreq.available_khz.map(f => {
        const cls = f === s.cpufreq.cur_khz ? 'btn active' : 'btn';
        return `<button class="${cls}" onclick="setFreq(${f})">${(f/1e6).toFixed(1)} GHz</button>`;
      }).join('');
    }
    document.getElementById('sys-mem').textContent = `${s.system.mem_used_mib} / ${s.system.mem_total_mib} MiB`;
    document.getElementById('sys-load').textContent = `load ${s.system.loadavg.join(' ')} · ${s.system.ip}`;
    document.getElementById('hwmon-list').innerHTML = s.hwmon.length
      ? s.hwmon.map(h => `<div class="row"><span><b>${h.label}</b> <span class="sub">(${h.name})</span></span><span class="mono">${h.voltage_mv ?? '--'} mV · ${h.current_ma ?? '--'} mA · <b>${h.power_w !== null ? h.power_w.toFixed(3)+' W' : '--'}</b></span></div>`).join('')
      : '<div class="sub">无 I2C hwmon 传感器</div>';

    // RTC & Disks
    document.getElementById('rtc-list').innerHTML = s.rtcs.length
      ? s.rtcs.map(r => `<div class="row"><span><b>${r.dev}</b> <span class="sub">(${r.name}${r.hctosys?' · hctosys':''})</span></span><span class="mono ${r.ok?'ok':'warn'}">${r.ok ? r.utc+' UTC' : (r.error || '未初始化')}</span></div>`).join('')
      : '<div class="sub">无硬件 RTC</div>';
    document.getElementById('disk-list').innerHTML = s.system.disks.map(d =>
      `<div class="row"><span>挂载点 <b>${d.mount}</b></span><span class="mono">${d.used_gb} / ${d.total_gb} GiB (${d.pct}%)</span></div>`
    ).join('');
  } catch (e) {}
}
async function submitXpu(payload) {
  const el = document.getElementById('xpu-submit-msg');
  el.textContent = 'Submitting ' + payload.op + '...';
  const r = await fetch('/api/xpu/submit', {method:'POST', headers:{'Content-Type':'application/json'}, body:JSON.stringify(payload)});
  const d = await r.json();
  el.textContent = d.job ? `#${d.job.job_id} ${d.job.status} (${d.job.elapsed_ms}ms, ${d.job.detail || ''})` : JSON.stringify(d);
  refresh();
}
async function setHidpi(scale) {
  await fetch('/api/hidpi', {method:'POST', headers:{'Content-Type':'application/json'}, body:JSON.stringify({scale})});
  refresh();
}
async function setQos(action) {
  await fetch('/api/qos', {method:'POST', headers:{'Content-Type':'application/json'}, body:JSON.stringify({action})});
  refresh();
}
async function setFan(mode, state) {
  await fetch('/api/fan', {method:'POST', headers:{'Content-Type':'application/json'}, body:JSON.stringify({mode, state})});
  refresh();
}
async function setFreq(khz) {
  await fetch('/api/cpufreq', {method:'POST', headers:{'Content-Type':'application/json'}, body:JSON.stringify({freq_khz: khz})});
  refresh();
}
async function postAudio(obj) {
  await fetch('/api/audio', {method:'POST', headers:{'Content-Type':'application/json'}, body:JSON.stringify(obj)});
  refresh();
}
function toggleAudio(key) {
  if (!lastState) return;
  const obj = {};
  obj[key] = !lastState.audio[key];
  postAudio(obj);
}
async function syncRtc() {
  const r = await fetch('/api/rtc/sync', {method:'POST'});
  const d = await r.json();
  alert(d.ok ? '已将当前系统 UTC 时间写入硬件 RTC！' : ('同步失败: ' + JSON.stringify(d)));
  refresh();
}
refresh();
setInterval(refresh, 1500);
</script>
</body>
</html>
"""


class ControlHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt: str, *args: Any) -> None:
        pass

    def _read_json(self) -> dict[str, Any]:
        cl = int(self.headers.get("Content-Length", "0") or "0")
        return json.loads(self.rfile.read(cl).decode("utf-8", "replace")) if cl > 0 else {}

    def _send(self, code: int, body: bytes, ctype: str = "application/json") -> None:
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def _json(self, code: int, obj: Any) -> None:
        self._send(code, json.dumps(obj, ensure_ascii=False).encode("utf-8"))

    def do_GET(self) -> None:
        parsed = urllib.parse.urlparse(self.path)
        path = parsed.path
        if path in ("/", "/index.html"):
            self._send(200, HTML_PAGE.encode("utf-8"), "text/html; charset=utf-8")
        elif path == "/api/state":
            self._json(200, collect_snapshot())
        elif path == "/api/xpu/status":
            self._json(200, xpud_request("/v1/status", timeout=3.0))
        elif path == "/api/xpu/jobs":
            q = f"?{parsed.query}" if parsed.query else ""
            self._json(200, xpud_request(f"/v1/jobs{q}", timeout=3.0))
        elif path == "/api/qos":
            self._json(200, read_qos_state())
        else:
            self._json(404, {"error": "not found"})

    def do_POST(self) -> None:
        path = urllib.parse.urlparse(self.path).path
        try:
            data = self._read_json()
            if path == "/api/fan":
                self._json(200, set_fan_mode(data.get("mode", "auto"), data.get("state")))
            elif path == "/api/cpufreq":
                self._json(200, set_cpu_freq(int(data["freq_khz"])))
            elif path == "/api/audio":
                self._json(200, set_audio(data))
            elif path == "/api/rtc/sync":
                self._json(200, sync_all_rtcs_from_system())
            elif path == "/api/xpu/submit":
                self._json(200, xpud_request("/v1/submit", payload=data, timeout=30.0))
            elif path == "/api/hidpi":
                self._json(200, set_hidpi(str(data.get("scale", "1.25"))))
            elif path == "/api/qos":
                self._json(200, set_qos(str(data.get("action", "apply"))))
            else:
                self._json(404, {"error": "not found"})
        except Exception as exc:
            self._json(400, {"ok": False, "error": str(exc)})


def print_cli_summary() -> None:
    s = collect_snapshot()
    sys_i = s["system"]
    print(f"=== Milk-V Megrez Status ({sys_i['utc_now']}) ===")
    print(f"  Memory : {sys_i['mem_used_mib']} / {sys_i['mem_total_mib']} MiB | Load: {' '.join(sys_i['loadavg'])} | IP: {sys_i['ip']}")
    for z in s["thermal"]["zones"]:
        print(f"  Thermal: {z['type']} = {z['temp_c']} C ({z['voltage_mv']} mV, mode={z['mode']})")
    if s["cpufreq"]["available"]:
        print(f"  CPUFreq: {s['cpufreq']['cur_ghz']} GHz ({s['cpufreq']['cur_khz']} kHz, gov={s['cpufreq']['governor']})")
    for h in s["hwmon"]:
        print(f"  Power  : {h['label']} ({h['name']}) = {h['voltage_mv']} mV | {h['current_ma']} mA | {h['power_w']} W")
    a = s["audio"]
    print(f"  Audio  : vol={a['volume']}% mute={'off' if a['master_on'] else 'on'} hdmi={'on' if a['hdmi_on'] else 'off'} hp={'on' if a['headphone_on'] else 'off'}")
    print(f"  HiDPI  : {s['desktop']['hidpi_scale']}x | QoS: {s['desktop']['qos']}")
    print(f"  DMA    : elision={s['dma'].get('elision_pct')}% raw_paddr={s['dma'].get('raw_paddr_escape_hatches')}")
    print(f"  XPU    : {len(s['xpu'].get('engines', []))} engines online")


def main() -> int:
    ap = argparse.ArgumentParser(description="Milk-V Megrez Unified Control Center")
    ap.add_argument("--host", default="0.0.0.0")
    ap.add_argument("--port", type=int, default=7701)
    ap.add_argument("--cli", action="store_true", help="Print live hardware summary and exit")
    ap.add_argument("--sync-rtc", action="store_true", help="Write system UTC clock to hardware RTCs and exit")
    args = ap.parse_args()

    if args.sync_rtc:
        res = sync_all_rtcs_from_system()
        print(json.dumps(res, ensure_ascii=False))
        return 0 if res.get("ok") else 1
    if args.cli:
        print_cli_summary()
        return 0

    srv = http.server.ThreadingHTTPServer((args.host, args.port), ControlHandler)
    print(f"megrez-control listening on http://{args.host}:{args.port}", flush=True)
    srv.serve_forever()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
