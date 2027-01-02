#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""M1 Megrez VPU zero-copy vs software decode benchmark suite.

Measures both standalone `es-mpv` (via JSON IPC) and `es-firefox` (via local
HTTP 206 Range-capable HTML5 `<video>` harness) across standard H.264 and HEVC
test clips, while recording `/proc/asterinas_xpu` and `/proc/asterinas_dma`.
"""

from __future__ import annotations

import argparse
import http.server
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

MEDIA_DIR = "/data/media_bench"
DEFAULT_CLIPS = [
    ("720p30_h264", "720p30_h264.mp4"),
    ("1080p60_h264", "1080p60_h264.mp4"),
    ("1080p30_hevc", "1080p30_hevc.mp4"),
    ("4k60_h264", "4k60_h264.mp4"),
    ("4k60_hevc", "4k60_hevc.mp4"),
]


def read_cpu_stat() -> tuple[int, int]:
    with open("/proc/stat", "r", encoding="utf-8") as f:
        parts = f.readline().split()
    vals = [int(x) for x in parts[1:9]]
    idle = vals[3] + vals[4]
    total = sum(vals)
    return total - idle, idle


def cpu_pct(before: tuple[int, int], after: tuple[int, int]) -> float:
    db = after[0] - before[0]
    di = after[1] - before[1]
    return round(100.0 * db / (db + di), 1) if (db + di) > 0 else 0.0


def read_xpu() -> dict[str, dict[str, int]]:
    out: dict[str, dict[str, int]] = {}
    if not os.path.exists("/proc/asterinas_xpu"):
        return out
    with open("/proc/asterinas_xpu", "r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line.startswith("engine="):
                continue
            fields = {}
            eng = None
            for tok in line.split():
                if "=" not in tok:
                    continue
                k, v = tok.split("=", 1)
                if k == "engine":
                    eng = v
                elif v.isdigit():
                    fields[k] = int(v)
            if eng:
                out[eng] = fields
    return out


def read_xpu_summary() -> str:
    if not os.path.exists("/proc/asterinas_xpu"):
        return ""
    with open("/proc/asterinas_xpu", "r", encoding="utf-8") as f:
        return f.readline().strip()


def read_dma() -> dict[str, str]:
    out: dict[str, str] = {}
    if not os.path.exists("/proc/asterinas_dma"):
        return out
    with open("/proc/asterinas_dma", "r", encoding="utf-8") as f:
        for tok in f.read().split():
            if "=" in tok:
                k, v = tok.split("=", 1)
                out[k] = v
    return out


def wayland_env() -> dict[str, str]:
    env = os.environ.copy()
    rt = env.get("XDG_RUNTIME_DIR", "")
    wd = env.get("WAYLAND_DISPLAY", "")
    if not (rt and wd and os.path.exists(os.path.join(rt, wd))):
        if os.path.exists("/run/user/1000/wayland-1"):
            env["XDG_RUNTIME_DIR"] = "/run/user/1000"
            env["WAYLAND_DISPLAY"] = "wayland-1"
        elif os.path.exists("/run/user/1000/wayland-0"):
            env["XDG_RUNTIME_DIR"] = "/run/user/1000"
            env["WAYLAND_DISPLAY"] = "wayland-0"
    return env


class MpvIpc:
    def __init__(self, sock_path: str):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(0.6)
        self.sock.connect(sock_path)
        self.buf = b""
        self.req_id = 1

    def command(self, *args):
        rid = self.req_id
        self.req_id += 1
        req = json.dumps({"command": list(args), "request_id": rid}) + "\n"
        self.sock.sendall(req.encode("utf-8"))
        deadline = time.monotonic() + 0.6
        while time.monotonic() < deadline:
            while b"\n" in self.buf:
                line, self.buf = self.buf.split(b"\n", 1)
                try:
                    obj = json.loads(line.decode("utf-8", errors="replace"))
                except Exception:
                    continue
                if obj.get("request_id") == rid:
                    return obj.get("data")
            try:
                chunk = self.sock.recv(4096)
            except socket.timeout:
                break
            if not chunk:
                break
            self.buf += chunk
        return None

    def get(self, prop: str):
        return self.command("get_property", prop)

    def close(self):
        try:
            self.sock.close()
        except Exception:
            pass


def bench_mpv_clip(name: str, filename: str, mode: str, duration_s: float) -> dict:
    clip = os.path.join(MEDIA_DIR, filename)
    sock_path = f"/tmp/mpv_bench_{os.getpid()}.sock"
    if os.path.exists(sock_path):
        os.unlink(sock_path)

    env = wayland_env()
    env["ES_MPV_SW"] = "1" if mode == "sw" else "0"
    cmd = [
        "/usr/local/bin/es-mpv",
        "--no-config",
        "--msg-level=all=warn",
        "--loop-file=inf",
        f"--input-ipc-server={sock_path}",
        clip,
    ]
    t_launch = time.monotonic()
    proc = subprocess.Popen(
        cmd,
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )

    ipc: MpvIpc | None = None
    samples_fps: list[float] = []
    start_vdrop = None
    last_vdrop = 0
    start_ddrop = None
    last_ddrop = 0
    hwdec_cur = None
    pixfmt = None
    hw_pixfmt = None

    measure_t0 = None
    cpu_b = None
    xpu_b = None
    deadline = t_launch + duration_s + 15.0

    try:
        while proc.poll() is None and time.monotonic() < deadline:
            if ipc is None and os.path.exists(sock_path):
                try:
                    ipc = MpvIpc(sock_path)
                except Exception:
                    ipc = None
            if ipc is not None:
                pos = ipc.get("time-pos")
                if isinstance(pos, (int, float)) and pos >= 0.6:
                    if measure_t0 is None:
                        measure_t0 = time.monotonic()
                        cpu_b = read_cpu_stat()
                        xpu_b = read_xpu()
                        vd0 = ipc.get("frame-drop-count")
                        dd0 = ipc.get("decoder-frame-drop-count")
                        start_vdrop = vd0 if isinstance(vd0, int) else 0
                        start_ddrop = dd0 if isinstance(dd0, int) else 0
                        hwdec_cur = ipc.get("hwdec-current")
                        pixfmt = ipc.get("video-params/pixelformat")
                        hw_pixfmt = ipc.get("video-params/hw-pixelformat")
                    else:
                        fps = ipc.get("estimated-vf-fps")
                        if isinstance(fps, (int, float)) and fps > 0:
                            samples_fps.append(float(fps))
                        vd = ipc.get("frame-drop-count")
                        if isinstance(vd, int):
                            last_vdrop = vd
                        dd = ipc.get("decoder-frame-drop-count")
                        if isinstance(dd, int):
                            last_ddrop = dd
                        if time.monotonic() - measure_t0 >= duration_s:
                            break
            time.sleep(0.25)
    finally:
        cpu_a = read_cpu_stat()
        xpu_a = read_xpu()
        measure_dt = round(time.monotonic() - measure_t0, 2) if measure_t0 else 0.0
        if ipc is not None:
            try:
                ipc.command("quit")
            except Exception:
                pass
            ipc.close()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                proc.wait()
        if os.path.exists(sock_path):
            try:
                os.unlink(sock_path)
            except OSError:
                pass

    timed_out = measure_t0 is None
    avg_fps = round(sum(samples_fps) / len(samples_fps), 2) if samples_fps else 0.0
    vpu_d = (xpu_a.get("vpu0", {}).get("completed", 0) - xpu_b.get("vpu0", {}).get("completed", 0)) if xpu_b else 0
    gpu_d = (xpu_a.get("gpu0", {}).get("completed", 0) - xpu_b.get("gpu0", {}).get("completed", 0)) if xpu_b else 0
    sys_cpu = cpu_pct(cpu_b, cpu_a) if cpu_b else 0.0
    return {
        "player": "es-mpv",
        "clip": name,
        "mode": mode,
        "fps": avg_fps,
        "dropped": max(0, last_vdrop - (start_vdrop or 0)),
        "decoder_dropped": max(0, last_ddrop - (start_ddrop or 0)),
        "hwdec": hwdec_cur or ("no" if mode == "sw" else "unknown"),
        "pixfmt": f"{pixfmt}[{hw_pixfmt}]" if hw_pixfmt else str(pixfmt),
        "sys_cpu_pct": sys_cpu,
        "vpu0_frames": vpu_d,
        "gpu0_jobs": gpu_d,
        "measure_s": measure_dt,
        "timeout": timed_out,
    }


def bench_firefox_clip(name: str, filename: str, mode: str, duration_s: float) -> dict:
    result_holder: dict = {}
    start_ev = threading.Event()
    done_ev = threading.Event()
    ms = int(duration_s * 1000)
    media_path = os.path.join(MEDIA_DIR, filename)
    media_size = os.path.getsize(media_path)

    html = f"""<!doctype html>
<html><body style="margin:0;background:#000">
<video id="v" src="/media/{filename}" muted autoplay loop playsinline preload="auto" width="1280" height="720"></video>
<script>
const v = document.getElementById('v');
let rafCount = 0;
let startT = 0;
let startFrames = 0;
let startDropped = 0;
let started = false;
let done = false;
function getQ() {{
  return v.getVideoPlaybackQuality ? v.getVideoPlaybackQuality() : {{totalVideoFrames: 0, droppedVideoFrames: 0}};
}}
function step() {{
  if (started && !done) rafCount++;
  if (!done) requestAnimationFrame(step);
}}
requestAnimationFrame(step);
function beginMeasure() {{
  if (started) return;
  started = true;
  fetch('/start', {{method: 'POST'}}).catch(() => {{}});
  const q = getQ();
  startT = performance.now();
  startFrames = q.totalVideoFrames;
  startDropped = q.droppedVideoFrames;
  setTimeout(() => {{
    done = true;
    const q2 = getQ();
    const dt = (performance.now() - startT) / 1000.0;
    const total = q2.totalVideoFrames - startFrames;
    const dropped = q2.droppedVideoFrames - startDropped;
    const payload = {{
      dt_s: +dt.toFixed(2),
      total_frames: total,
      dropped_frames: dropped,
      fps: dt > 0 ? +(total / dt).toFixed(2) : 0,
      raf_fps: dt > 0 ? +(rafCount / dt).toFixed(2) : 0,
      video_w: v.videoWidth,
      video_h: v.videoHeight
    }};
    fetch('/done', {{method: 'POST', body: JSON.stringify(payload)}});
  }}, {ms});
}}
v.addEventListener('playing', () => {{ setTimeout(beginMeasure, 800); }});
v.addEventListener('error', () => {{
  done = true;
  fetch('/done', {{method: 'POST', body: JSON.stringify({{error: v.error ? v.error.code : -1}})}});
}});
v.play().catch(() => {{}});
</script></body></html>"""

    state: dict = {"cpu_b": None, "xpu_b": None}

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format, *args):
            pass

        def do_GET(self):
            if self.path == "/bench.html":
                data = html.encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "text/html")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
                return
            if self.path == f"/media/{filename}":
                rng = self.headers.get("Range")
                start = 0
                end = media_size - 1
                status = 200
                if rng:
                    m = re.match(r"bytes=(\d*)-(\d*)", rng)
                    if m:
                        if m.group(1):
                            start = int(m.group(1))
                        if m.group(2):
                            end = min(int(m.group(2)), media_size - 1)
                        status = 206
                length = max(0, end - start + 1)
                self.send_response(status)
                self.send_header("Content-Type", "video/mp4")
                self.send_header("Accept-Ranges", "bytes")
                if status == 206:
                    self.send_header("Content-Range", f"bytes {start}-{end}/{media_size}")
                self.send_header("Content-Length", str(length))
                self.end_headers()
                try:
                    with open(media_path, "rb") as f:
                        f.seek(start)
                        rem = length
                        while rem > 0:
                            buf = f.read(min(262144, rem))
                            if not buf:
                                break
                            self.wfile.write(buf)
                            rem -= len(buf)
                except (BrokenPipeError, ConnectionResetError):
                    pass
                return
            self.send_error(404)

        def do_POST(self):
            n = int(self.headers.get("Content-Length", "0"))
            body = self.rfile.read(n).decode("utf-8", errors="replace") if n > 0 else ""
            if self.path == "/start":
                state["cpu_b"] = read_cpu_stat()
                state["xpu_b"] = read_xpu()
                start_ev.set()
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b"ok")
                return
            if self.path == "/done":
                state["cpu_a"] = read_cpu_stat()
                state["xpu_a"] = read_xpu()
                try:
                    result_holder.update(json.loads(body))
                except Exception as e:
                    result_holder["error"] = str(e)
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b"ok")
                done_ev.set()
                return
            self.send_error(404)

    httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = httpd.server_address[1]
    threading.Thread(target=httpd.serve_forever, daemon=True).start()

    prof = tempfile.mkdtemp(prefix="ff_m1_bench_")
    os.chmod(prof, 0o755)
    user_js = os.path.join(prof, "user.js")
    with open(user_js, "w", encoding="utf-8") as f:
        f.write('user_pref("media.hevc.enabled", true);\n')
        f.write('user_pref("media.autoplay.default", 0);\n')
        f.write('user_pref("media.autoplay.blocking_policy", 0);\n')
        f.write('user_pref("browser.shell.checkDefaultBrowser", false);\n')
        f.write('user_pref("browser.startup.homepage_override.mstone", "ignore");\n')
        f.write('user_pref("datareporting.policy.firstRunURL", "");\n')
        f.write('user_pref("trailhead.firstrun.didSeeAboutWelcome", true);\n')
        if mode == "sw":
            f.write('user_pref("media.hardware-video-decoding.enabled", false);\n')
            f.write('user_pref("media.hardware-video-decoding.force-enabled", false);\n')
        else:
            f.write('user_pref("media.hardware-video-decoding.enabled", true);\n')
            f.write('user_pref("media.hardware-video-decoding.force-enabled", true);\n')
            f.write('user_pref("media.ffmpeg.vaapi.force-surface-zero-copy", 1);\n')

    if os.geteuid() == 0:
        subprocess.run(["chown", "-R", "asterinas:asterinas", prof], check=False)

    w_env = wayland_env()
    url = f"http://127.0.0.1:{port}/bench.html"
    if mode == "sw":
        shell_cmd = (
            f"XDG_RUNTIME_DIR={w_env['XDG_RUNTIME_DIR']} "
            f"WAYLAND_DISPLAY={w_env['WAYLAND_DISPLAY']} "
            "MOZ_ENABLE_WAYLAND=1 NO_AT_BRIDGE=1 MOZ_DISABLE_WAYLAND_PROXY=1 "
            "MOZ_DISABLE_RDD_SANDBOX=1 MOZ_DRM_DEVICE=/dev/dri/renderD129 "
            "ES_FIREFOX_V4L2=0 "
            "__EGL_VENDOR_LIBRARY_FILENAMES=/opt/powervr-userspace/pvr_egl.json "
            "LIBGL_DRIVERS_PATH=/opt/powervr-userspace/dri "
            "LD_LIBRARY_PATH=/opt/powervr-userspace:/opt/eswin-vpu/ff-only "
            f"/usr/bin/firefox-esr --no-remote --profile {prof} {url}"
        )
    else:
        shell_cmd = (
            f"XDG_RUNTIME_DIR={w_env['XDG_RUNTIME_DIR']} "
            f"WAYLAND_DISPLAY={w_env['WAYLAND_DISPLAY']} "
            "ES_FIREFOX_V4L2=1 "
            f"/usr/local/bin/es-firefox --no-remote --profile {prof} {url}"
        )

    cmd = ["su", "-s", "/bin/sh", "asterinas", "-c", shell_cmd] if os.geteuid() == 0 else ["/bin/sh", "-c", shell_cmd]

    t0 = time.monotonic()
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )

    timed_out = not done_ev.wait(timeout=duration_s + 22.0)
    wall = round(time.monotonic() - t0, 2)

    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    subprocess.run(["pkill", "-TERM", "-x", "firefox-esr"], check=False)
    try:
        proc.wait(timeout=4)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        subprocess.run(["pkill", "-9", "-x", "firefox-esr"], check=False)
        proc.wait()

    httpd.shutdown()
    httpd.server_close()
    shutil.rmtree(prof, ignore_errors=True)
    time.sleep(1.0)

    xpu_b = state.get("xpu_b") or {}
    xpu_a = state.get("xpu_a") or read_xpu()
    cpu_b = state.get("cpu_b")
    cpu_a = state.get("cpu_a") or read_cpu_stat()
    vpu_d = xpu_a.get("vpu0", {}).get("completed", 0) - xpu_b.get("vpu0", {}).get("completed", 0) if xpu_b else 0
    gpu_d = xpu_a.get("gpu0", {}).get("completed", 0) - xpu_b.get("gpu0", {}).get("completed", 0) if xpu_b else 0
    return {
        "player": "es-firefox",
        "clip": name,
        "mode": mode,
        "fps": result_holder.get("fps", 0.0),
        "dropped": result_holder.get("dropped_frames", 0),
        "total_frames": result_holder.get("total_frames", 0),
        "raf_fps": result_holder.get("raf_fps", 0.0),
        "sys_cpu_pct": cpu_pct(cpu_b, cpu_a) if cpu_b else 0.0,
        "vpu0_frames": vpu_d,
        "gpu0_jobs": gpu_d,
        "wall_s": wall,
        "timeout": timed_out,
        "error": result_holder.get("error"),
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--players", default="mpv,firefox", help="Comma list: mpv,firefox")
    ap.add_argument("--modes", default="hw,sw", help="Comma list: hw,sw")
    ap.add_argument("--clips", default=",".join(c[0] for c in DEFAULT_CLIPS))
    ap.add_argument("--duration", type=float, default=6.0)
    ap.add_argument("--json-out", default="")
    args = ap.parse_args()

    players = [p.strip() for p in args.players.split(",") if p.strip()]
    modes = [m.strip() for m in args.modes.split(",") if m.strip()]
    clip_map = dict(DEFAULT_CLIPS)
    clips = [(c.strip(), clip_map[c.strip()]) for c in args.clips.split(",") if c.strip() in clip_map]

    results = []
    dma_before = read_dma()
    for player in players:
        for mode in modes:
            for name, fname in clips:
                if player == "mpv":
                    r = bench_mpv_clip(name, fname, mode, args.duration)
                else:
                    r = bench_firefox_clip(name, fname, mode, args.duration)
                results.append(r)
                print(json.dumps(r), flush=True)
                time.sleep(0.8)

    summary = {
        "xpu_summary": read_xpu_summary(),
        "xpu_engines": read_xpu(),
        "dma_before": dma_before,
        "dma_after": read_dma(),
        "results": results,
    }
    print("SUMMARY " + json.dumps({
        "xpu_summary": summary["xpu_summary"],
        "dma_after": summary["dma_after"],
    }), flush=True)
    if args.json_out:
        with open(args.json_out, "w", encoding="utf-8") as f:
            json.dump(summary, f, indent=2)
    return 0


if __name__ == "__main__":
    sys.exit(main())
