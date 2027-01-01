#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Asterinas Bilibili Browser Smoothness Benchmark (Milk-V Megrez).

Repeatable end-to-end real-world browser smoothness benchmark targeting
https://www.bilibili.com/ in Wayland Firefox-ESR on Milk-V Megrez.

Measures:
  1. Active WebRender backend (PowerVR AXM-8-256 GLES 3.2 vs SW-WR),
     shader compilation health, fallback status, and `/dev/dri/renderD129` FDs.
  2. Cold-load & warm-cached-load CPU breakdown over a fixed browsing window:
     - Weston compositor CPU% (primary wl_shm vs DMA-BUF bottleneck)
     - Firefox Renderer / WR* thread CPU% (GPU vs SW-WR CPU rasterization)
     - Firefox main process & Web Content / Isolated Web Content / RDD CPU%
     - Total 4-core CPU utilization%, load average, and browser RSS
  3. Concurrent 250 Hz (4 ms, USB HID mouse rate) scheduler wakeup jitter
     while Firefox is actively loading and compositing Bilibili.
  4. Kernel graphics stability: PowerVR kick timeout count, DC8200 underflows,
     and Firefox crash-free survival across the full measurement window.
  5. Direct network TTFB to Bilibili web & CDN endpoints.
"""

from __future__ import annotations

import argparse
import http.server
import json
import os
import re
import signal
import socketserver
import statistics
import subprocess
import threading
import time
from pathlib import Path
from typing import Any

CLK_TCK = os.sysconf("SC_CLK_TCK")
WAYLAND_ENV = {
    "HOME": "/home/asterinas",
    "XDG_RUNTIME_DIR": "/run/user/1000",
    "WAYLAND_DISPLAY": "wayland-1",
    "MOZ_ENABLE_WAYLAND": "1",
    "MOZ_DISABLE_WAYLAND_PROXY": "1",
    "LD_LIBRARY_PATH": "/opt/powervr-userspace",
    "LIBGL_DRIVERS_PATH": "/opt/powervr-userspace/dri",
    "__EGL_VENDOR_LIBRARY_FILENAMES": "/opt/powervr-userspace/pvr_egl.json",
    "RUST_LOG": "webrender::device::gl=info",
}


def read_proc_ticks(pid: int) -> int | None:
    try:
        data = Path(f"/proc/{pid}/stat").read_text()
        rparen = data.rfind(")")
        if rparen < 0:
            return None
        fields = data[rparen + 2 :].split()
        return int(fields[11]) + int(fields[12])
    except OSError:
        return None


def read_proc_comm(pid: int) -> str:
    try:
        return Path(f"/proc/{pid}/comm").read_text().strip()
    except OSError:
        return ""


def read_proc_rss_kb(pid: int) -> int:
    try:
        for line in Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1])
    except OSError:
        pass
    return 0


def find_pids_by_comm(exact_name: str) -> list[int]:
    out = []
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        if read_proc_comm(pid) == exact_name:
            out.append(pid)
    return sorted(out)


def find_firefox_tree(root_pid: int) -> list[int]:
    """Return root_pid and all descendant PIDs."""
    ppid_map: dict[int, list[int]] = {}
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        try:
            data = Path(f"/proc/{pid}/stat").read_text()
            rparen = data.rfind(")")
            ppid = int(data[rparen + 2 :].split()[1])
            ppid_map.setdefault(ppid, []).append(pid)
        except (OSError, IndexError, ValueError):
            continue
    seen = []
    stack = [root_pid]
    while stack:
        cur = stack.pop()
        if cur in seen:
            continue
        seen.append(cur)
        stack.extend(ppid_map.get(cur, []))
    return seen


def read_thread_ticks(pid: int) -> dict[str, int]:
    """Aggregate utime+stime ticks per thread comm for a given PID."""
    totals: dict[str, int] = {}
    task_dir = Path(f"/proc/{pid}/task")
    if not task_dir.is_dir():
        return totals
    for tid_dir in task_dir.iterdir():
        if not tid_dir.name.isdigit():
            continue
        try:
            data = (tid_dir / "stat").read_text()
            lp = data.find("(")
            rp = data.rfind(")")
            if lp < 0 or rp < 0:
                continue
            comm = data[lp + 1 : rp]
            fields = data[rp + 2 :].split()
            ticks = int(fields[11]) + int(fields[12])
            totals[comm] = totals.get(comm, 0) + ticks
        except (OSError, IndexError, ValueError):
            continue
    return totals


def count_dri_fds(pid: int) -> int:
    cnt = 0
    fd_dir = Path(f"/proc/{pid}/fd")
    if not fd_dir.is_dir():
        return 0
    for f in fd_dir.iterdir():
        try:
            target = os.readlink(f)
            if "renderD129" in target:
                cnt += 1
        except OSError:
            continue
    return cnt


def count_dmesg_pattern(pattern: str) -> int:
    r = subprocess.run(["dmesg"], capture_output=True, text=True, check=False)
    return len(re.findall(pattern, r.stdout))


def kill_firefox() -> None:
    subprocess.run(["pkill", "-TERM", "-x", "firefox-esr"], check=False)
    time.sleep(1.0)
    subprocess.run(["pkill", "-9", "-x", "firefox-esr"], check=False)
    time.sleep(0.5)


def measure_wakeup_jitter(samples: int = 100, period_ms: float = 4.0) -> dict[str, float]:
    """Measure 250 Hz (4 ms) scheduling overshoot latency in milliseconds."""
    period_s = period_ms / 1000.0
    overshoots_ms: list[float] = []
    nxt = time.monotonic() + period_s
    for _ in range(samples):
        now = time.monotonic()
        rem = nxt - now
        if rem > 0:
            time.sleep(rem)
        actual = time.monotonic()
        overshoots_ms.append(max(0.0, (actual - nxt) * 1000.0))
        nxt = actual + period_s
    overshoots_ms.sort()
    p50 = statistics.median(overshoots_ms)
    p95 = overshoots_ms[min(len(overshoots_ms) - 1, int(len(overshoots_ms) * 0.95))]
    p99 = overshoots_ms[min(len(overshoots_ms) - 1, int(len(overshoots_ms) * 0.99))]
    return {
        "samples": samples,
        "p50_ms": round(p50, 3),
        "p95_ms": round(p95, 3),
        "p99_ms": round(p99, 3),
        "max_ms": round(max(overshoots_ms), 3),
    }


def probe_network_ttfb() -> dict[str, Any]:
    targets = {
        "www_bilibili": "https://www.bilibili.com/",
        "cdn_s1_hdslb": "https://s1.hdslb.com/bfs/static/jinkela/long/js/sentry/sentry-5.2.1.min.js",
        "cdn_i0_hdslb": "https://i0.hdslb.com/bfs/static/jinkela/long/images/favicon.ico",
    }
    res: dict[str, Any] = {}
    for key, url in targets.items():
        r = subprocess.run(
            [
                "curl",
                "-sS",
                "-o",
                "/dev/null",
                "--noproxy",
                "*",
                "--max-time",
                "8",
                "-w",
                "%{http_code} %{time_namelookup} %{time_appconnect} %{time_starttransfer} %{time_total}",
                url,
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        parts = r.stdout.strip().split()
        if len(parts) == 5:
            res[key] = {
                "http_code": int(parts[0]),
                "dns_ms": round(float(parts[1]) * 1000.0, 1),
                "tls_ms": round(float(parts[2]) * 1000.0, 1),
                "ttfb_ms": round(float(parts[3]) * 1000.0, 1),
                "total_ms": round(float(parts[4]) * 1000.0, 1),
            }
        else:
            res[key] = {"error": r.stderr.strip() or f"rc={r.returncode}"}
    return res


def run_browsing_window(
    profile_dir: Path,
    url: str,
    duration_s: float,
    user_js_override: str | None = None,
    reset_profile: bool = False,
) -> dict[str, Any]:
    kill_firefox()

    if reset_profile and profile_dir.exists():
        subprocess.run(["rm", "-rf", str(profile_dir)], check=True)
    profile_dir.mkdir(parents=True, exist_ok=True)
    if user_js_override is not None:
        (profile_dir / "user.js").write_text(user_js_override)
    subprocess.run(["chown", "-R", "asterinas:asterinas", str(profile_dir)], check=True)

    weston_pids = find_pids_by_comm("weston")
    if not weston_pids:
        raise RuntimeError("Weston is not running; start Weston desktop first")
    weston_pid = weston_pids[0]

    log_path = profile_dir.parent / f"bench_bilibili_{int(time.time())}.log"
    w_ticks_0 = read_proc_ticks(weston_pid) or 0
    pvr_timeouts_0 = count_dmesg_pattern(r"ASTERINAS_POWERVR_KICK.*timeout=true")
    dc_underflows_0 = count_dmesg_pattern(r"ASTERINAS_DC_NATIVE.*underflow=true")

    env_str = " ".join(f"{k}={v}" for k, v in WAYLAND_ENV.items())
    cmd = f"{env_str} firefox-esr --no-remote --profile {profile_dir} {url}"
    t0 = time.monotonic()
    with log_path.open("wb") as logf:
        proc = subprocess.Popen(
            ["su", "-s", "/bin/bash", "asterinas", "-c", cmd],
            stdout=logf,
            stderr=subprocess.STDOUT,
        )

        # Wait for initial startup & page load activity, then sample wakeup jitter mid-load
        pre_jitter_s = min(4.0, duration_s * 0.3)
        time.sleep(pre_jitter_s)
        jitter = measure_wakeup_jitter(samples=100, period_ms=4.0)
        rem = duration_s - (time.monotonic() - t0)
        if rem > 0:
            time.sleep(rem)

        t1 = time.monotonic()
        wall_s = max(0.1, t1 - t0)
        w_ticks_1 = read_proc_ticks(weston_pid) or w_ticks_0

        ff_pids = find_pids_by_comm("firefox-esr")
        alive = len(ff_pids) > 0
        ff_main_pid = ff_pids[0] if alive else None

        main_ticks = 0
        renderer_ticks = 0
        wr_worker_ticks = 0
        web_content_ticks = 0
        other_child_ticks = 0
        total_rss_kb = 0
        dri_fds = 0
        top_threads: list[tuple[str, float]] = []

        if ff_main_pid is not None:
            dri_fds = count_dri_fds(ff_main_pid)
            tree = find_firefox_tree(ff_main_pid)
            for pid in tree:
                total_rss_kb += read_proc_rss_kb(pid)
                comm = read_proc_comm(pid)
                ticks = read_proc_ticks(pid) or 0
                if pid == ff_main_pid:
                    main_ticks = ticks
                    th = read_thread_ticks(pid)
                    for tname, tticks in th.items():
                        if tname in ("Renderer", "SwComposite", "Compositor"):
                            renderer_ticks += tticks
                        elif tname.startswith(("WR", "CanvasRenderer")):
                            wr_worker_ticks += tticks
                    top_threads = sorted(
                        [(k, round(v / CLK_TCK / wall_s * 100.0, 1)) for k, v in th.items()],
                        key=lambda kv: kv[1],
                        reverse=True,
                    )[:8]
                elif "Web" in comm or "Isolated" in comm:
                    web_content_ticks += ticks
                else:
                    other_child_ticks += ticks

        kill_firefox()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()

    pvr_timeouts_1 = count_dmesg_pattern(r"ASTERINAS_POWERVR_KICK.*timeout=true")
    dc_underflows_1 = count_dmesg_pattern(r"ASTERINAS_DC_NATIVE.*underflow=true")
    log_text = log_path.read_text(errors="replace")
    log_path.unlink(missing_ok=True)

    renderers = re.findall(r"\[INFO\s+webrender::device::gl\] Renderer:\s*(.+)", log_text)
    gl_contexts = re.findall(r"\[INFO\s+webrender::device::gl\] GL context\s*(.+)", log_text)
    fallback_sw = "Fallback WR to SW-WR" in log_text or (
        len(renderers) > 0 and renderers[-1].strip() == "Software WebRender"
    )
    shader_errors = len(re.findall(r"Failed to compile .*shader", log_text))
    segv_seen = "Segmentation fault" in log_text

    weston_cpu_s = max(0, w_ticks_1 - w_ticks_0) / CLK_TCK
    main_cpu_s = main_ticks / CLK_TCK
    renderer_cpu_s = renderer_ticks / CLK_TCK
    wr_cpu_s = wr_worker_ticks / CLK_TCK
    web_cpu_s = web_content_ticks / CLK_TCK
    other_cpu_s = other_child_ticks / CLK_TCK
    total_cpu_s = weston_cpu_s + main_cpu_s + web_cpu_s + other_cpu_s

    load1 = float(Path("/proc/loadavg").read_text().split()[0])

    return {
        "wall_s": round(wall_s, 2),
        "survived": alive and not segv_seen,
        "segv_seen": segv_seen,
        "active_renderer": renderers[-1].strip() if renderers else "unknown",
        "gl_context": gl_contexts[-1].strip() if gl_contexts else "unknown",
        "fallback_to_sw_wr": fallback_sw,
        "shader_compile_errors": shader_errors,
        "dri_render_fds": dri_fds,
        "weston_cpu_pct": round(weston_cpu_s / wall_s * 100.0, 1),
        "firefox_main_cpu_pct": round(main_cpu_s / wall_s * 100.0, 1),
        "firefox_renderer_cpu_pct": round(renderer_cpu_s / wall_s * 100.0, 1),
        "firefox_wr_workers_cpu_pct": round(wr_cpu_s / wall_s * 100.0, 1),
        "web_content_cpu_pct": round(web_cpu_s / wall_s * 100.0, 1),
        "total_stack_cpu_pct": round(total_cpu_s / wall_s * 100.0, 1),
        "four_core_util_pct": round(total_cpu_s / (wall_s * 4.0) * 100.0, 1),
        "total_rss_mb": round(total_rss_kb / 1024.0, 1),
        "loadavg_1m": round(load1, 2),
        "powervr_kick_timeouts": max(0, pvr_timeouts_1 - pvr_timeouts_0),
        "dc_underflows": max(0, dc_underflows_1 - dc_underflows_0),
        "wakeup_jitter_under_load": jitter,
        "top_main_threads_pct": top_threads,
    }


SCROLL_BENCH_HTML = """<!doctype html>
<html>
<head>
<meta charset="utf-8">
<title>Asterinas Bilibili-Style Smooth Scroll & Compositing Benchmark</title>
<style>
  * { box-sizing: border-box; margin: 0; padding: 0; }
  body { background: #f6f7f8; font-family: sans-serif; overflow-y: scroll; }
  header {
    position: sticky; top: 0; z-index: 10; height: 64px;
    background: linear-gradient(90deg, #fb7299, #ff8fb1);
    color: #fff; display: flex; align-items: center; padding: 0 24px;
    font-size: 20px; font-weight: 700; box-shadow: 0 2px 10px rgba(0,0,0,0.12);
  }
  .grid {
    display: grid; grid-template-columns: repeat(4, 1fr); gap: 16px;
    padding: 20px 24px; max-width: 1600px; margin: 0 auto;
  }
  .card {
    background: #fff; border-radius: 10px; overflow: hidden;
    box-shadow: 0 2px 8px rgba(0,0,0,0.08);
    border: 1px solid #e3e5e7;
  }
  .thumb {
    height: 150px; position: relative; overflow: hidden;
    background: linear-gradient(135deg, #23ade5, #fb7299);
  }
  .badge {
    position: absolute; right: 8px; bottom: 8px;
    background: rgba(0,0,0,0.65); color: #fff; font-size: 12px;
    padding: 2px 6px; border-radius: 4px;
  }
  .meta { padding: 10px 12px; }
  .title { font-size: 14px; font-weight: 600; color: #18191c; line-height: 1.4; height: 40px; overflow: hidden; }
  .sub { font-size: 12px; color: #9499a0; margin-top: 6px; }
  @keyframes pulse { 0%,100% { transform: scale(1); } 50% { transform: scale(1.04); } }
  .anim { animation: pulse 1.6s infinite ease-in-out; }
</style>
</head>
<body>
<header>Asterinas Bilibili-Style 60 FPS Feed Scroll Benchmark</header>
<div class="grid" id="grid"></div>
<script>
const grid = document.getElementById('grid');
const colors = [
  ['#23ade5','#fb7299'], ['#6a11cb','#2575fc'], ['#ff5858','#f09819'],
  ['#11998e','#38ef7d'], ['#ee0979','#ff6a00'], ['#4776e6','#8e54e9']
];
for (let i = 0; i < 80; i++) {
  const [c1, c2] = colors[i % colors.length];
  const card = document.createElement('div');
  card.className = 'card';
  card.innerHTML = `<div class="thumb ${i % 5 === 0 ? 'anim' : ''}" style="background:linear-gradient(135deg,${c1},${c2})">
      <div class="badge">${10 + (i % 50)}:${String((i * 7) % 60).padStart(2,'0')}</div>
    </div>
    <div class="meta">
      <div class="title">[Asterinas RISC-V64] PowerVR AXM-8-256 Hardware WebRender Feed Card #${i+1}</div>
      <div class="sub">UP主 Megrez · ${(i+1)*1.3}万播放</div>
    </div>`;
  grid.appendChild(card);
}

const WARMUP_MS = 1500;
const MEASURE_MS = 8000;
let startTs = null;
let measureStart = null;
let lastTs = null;
let deltas = [];
let y = 0;
let dir = 1;

function step(ts) {
  if (startTs === null) startTs = ts;
  const maxY = Math.max(800, document.body.scrollHeight - window.innerHeight);
  y += dir * 18;
  if (y >= maxY) { y = maxY; dir = -1; }
  if (y <= 0) { y = 0; dir = 1; }
  window.scrollTo(0, y);

  if (ts - startTs >= WARMUP_MS) {
    if (measureStart === null) { measureStart = ts; lastTs = ts; }
    else {
      deltas.push(ts - lastTs);
      lastTs = ts;
    }
    if (ts - measureStart >= MEASURE_MS) {
      const elapsed = ts - measureStart;
      const fps = deltas.length / (elapsed / 1000.0);
      const sorted = deltas.slice().sort((a,b) => a - b);
      const p50 = sorted[Math.floor(sorted.length * 0.50)] || 0;
      const p95 = sorted[Math.floor(sorted.length * 0.95)] || 0;
      const p99 = sorted[Math.floor(sorted.length * 0.99)] || 0;
      const jank33 = deltas.filter(d => d > 33.4).length;
      fetch('/report', {
        method: 'POST',
        headers: {'Content-Type': 'application/json'},
        body: JSON.stringify({
          frames: deltas.length,
          elapsed_ms: Math.round(elapsed),
          fps: Number(fps.toFixed(2)),
          frame_p50_ms: Number(p50.toFixed(2)),
          frame_p95_ms: Number(p95.toFixed(2)),
          frame_p99_ms: Number(p99.toFixed(2)),
          jank_gt_33ms: jank33,
          jank_pct: Number((jank33 / Math.max(1, deltas.length) * 100.0).toFixed(1))
        })
      });
      return;
    }
  }
  requestAnimationFrame(step);
}
requestAnimationFrame(step);
</script>
</body>
</html>
"""


def run_scroll_fps_benchmark(
    profile_dir: Path,
    user_js_override: str,
) -> dict[str, Any]:
    """Run local 60 FPS Bilibili-style continuous scroll benchmark & capture real rAF FPS + CPU."""
    kill_firefox()
    profile_dir.mkdir(parents=True, exist_ok=True)
    (profile_dir / "user.js").write_text(user_js_override)
    subprocess.run(["chown", "-R", "asterinas:asterinas", str(profile_dir)], check=True)

    weston_pids = find_pids_by_comm("weston")
    if not weston_pids:
        raise RuntimeError("Weston is not running")
    weston_pid = weston_pids[0]

    report_holder: dict[str, Any] = {}
    done_evt = threading.Event()

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:
            return

        def do_GET(self) -> None:
            body = SCROLL_BENCH_HTML.encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length)
            try:
                report_holder["raf"] = json.loads(raw.decode("utf-8"))
            except Exception as exc:
                report_holder["raf"] = {"error": str(exc)}
            self.send_response(200)
            self.end_headers()
            done_evt.set()

    socketserver.TCPServer.allow_reuse_address = True
    httpd = socketserver.TCPServer(("127.0.0.1", 0), Handler)
    port = httpd.server_address[1]
    srv_thread = threading.Thread(target=httpd.serve_forever, daemon=True)
    srv_thread.start()

    log_path = profile_dir.parent / f"bench_scroll_{int(time.time())}.log"
    w_ticks_0 = read_proc_ticks(weston_pid) or 0
    pvr_timeouts_0 = count_dmesg_pattern(r"ASTERINAS_POWERVR_KICK.*timeout=true")
    dc_underflows_0 = count_dmesg_pattern(r"ASTERINAS_DC_NATIVE.*underflow=true")

    env_str = " ".join(f"{k}={v}" for k, v in WAYLAND_ENV.items())
    cmd = f"{env_str} firefox-esr --no-remote --profile {profile_dir} http://127.0.0.1:{port}/"
    t0 = time.monotonic()
    with log_path.open("wb") as logf:
        proc = subprocess.Popen(
            ["su", "-s", "/bin/bash", "asterinas", "-c", cmd],
            stdout=logf,
            stderr=subprocess.STDOUT,
        )
        done_evt.wait(timeout=28.0)
        t1 = time.monotonic()
        wall_s = max(0.1, t1 - t0)
        w_ticks_1 = read_proc_ticks(weston_pid) or w_ticks_0

        ff_pids = find_pids_by_comm("firefox-esr")
        alive = len(ff_pids) > 0
        renderer_ticks = 0
        main_ticks = 0
        if alive:
            main_ticks = read_proc_ticks(ff_pids[0]) or 0
            th = read_thread_ticks(ff_pids[0])
            for tname, tticks in th.items():
                if tname in ("Renderer", "SwComposite", "Compositor"):
                    renderer_ticks += tticks

        kill_firefox()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()

    httpd.shutdown()
    httpd.server_close()
    pvr_timeouts_1 = count_dmesg_pattern(r"ASTERINAS_POWERVR_KICK.*timeout=true")
    dc_underflows_1 = count_dmesg_pattern(r"ASTERINAS_DC_NATIVE.*underflow=true")
    log_text = log_path.read_text(errors="replace")
    log_path.unlink(missing_ok=True)
    renderers = re.findall(r"\[INFO\s+webrender::device::gl\] Renderer:\s*(.+)", log_text)

    return {
        "wall_s": round(wall_s, 2),
        "survived": alive and ("Segmentation fault" not in log_text),
        "active_renderer": renderers[-1].strip() if renderers else "unknown",
        "weston_cpu_pct": round(max(0, w_ticks_1 - w_ticks_0) / CLK_TCK / wall_s * 100.0, 1),
        "firefox_main_cpu_pct": round(main_ticks / CLK_TCK / wall_s * 100.0, 1),
        "firefox_renderer_cpu_pct": round(renderer_ticks / CLK_TCK / wall_s * 100.0, 1),
        "powervr_kick_timeouts": max(0, pvr_timeouts_1 - pvr_timeouts_0),
        "dc_underflows": max(0, dc_underflows_1 - dc_underflows_0),
        "raf_metrics": report_holder.get("raf", {"error": "timeout waiting for rAF report"}),
    }


def main() -> None:
    ap = argparse.ArgumentParser(description="Asterinas Megrez Bilibili Browser Smoothness Benchmark")
    ap.add_argument("--tag", default="current", help="Label for this benchmark run")
    ap.add_argument("--url", default="https://www.bilibili.com/", help="Target URL")
    ap.add_argument("--duration", type=float, default=15.0, help="Measurement window in seconds")
    ap.add_argument(
        "--force-sw-wr",
        action="store_true",
        help="Force Software WebRender + old baseline prefs (no disk cache, AV1/AVIF enabled) for A/B comparison",
    )
    ap.add_argument("--profile", default="/var/tmp/bench_bilibili_profile", help="Firefox profile directory")
    ap.add_argument("--json", default="", help="Optional output JSON path")
    args = ap.parse_args()

    profile = Path(args.profile)
    override = None
    if args.force_sw_wr:
        override = (
            'user_pref("gfx.webrender.software", true);\n'
            'user_pref("gfx.webrender.force-enabled", false);\n'
            'user_pref("gfx.egl.prefer-gles.enabled", false);\n'
            'user_pref("browser.cache.disk.enable", false);\n'
            'user_pref("media.av1.enabled", true);\n'
            'user_pref("image.avif.enabled", true);\n'
            'user_pref("browser.shell.checkDefaultBrowser", false);\n'
            'user_pref("browser.startup.homepage_override.mstone", "ignore");\n'
        )
    else:
        override = (
            'user_pref("browser.shell.checkDefaultBrowser", false);\n'
            'user_pref("browser.startup.homepage_override.mstone", "ignore");\n'
        )

    net = probe_network_ttfb()
    cold = run_browsing_window(profile, args.url, args.duration, override, reset_profile=True)
    warm = run_browsing_window(profile, args.url, args.duration, override, reset_profile=False)
    scroll = run_scroll_fps_benchmark(profile, override)

    result = {
        "tag": args.tag,
        "url": args.url,
        "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "network_ttfb": net,
        "cold_load": cold,
        "warm_load": warm,
        "scroll_60fps": scroll,
    }
    text = json.dumps(result, indent=2)
    if args.json:
        Path(args.json).write_text(text + "\n")
    print(text)


if __name__ == "__main__":
    main()
