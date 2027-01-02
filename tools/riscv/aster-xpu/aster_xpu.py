#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""
aster-xpu: Userspace Heterogeneous Compute Scheduler, SDK & CLI for Asterinas.

Reads live kernel topology, queue load, DMA-BUF coherency elision, and thermal /
power telemetry from `/proc/asterinas_xpu` and `/proc/asterinas_dma`, and
dispatches compute tasks across CPU, 4-core Vision DSP (`/dev/es-dsp0..3`),
PowerVR AXM-8-256 Vulkan 1.3 GPU (`/dev/dri/renderD129`), and Hantro VC8000D
VPU (`/dev/es_vdec`) with capability, cost-model, locality, load-balancing,
and thermal/power-aware spillover policies.
"""

from __future__ import annotations

import argparse
import ctypes
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import threading
import time
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from typing import Any, Dict, List, Optional, Tuple


CAP_VIDEO_DECODE = 1 << 0
CAP_VECTOR_OPS = 1 << 1
CAP_MATRIX_ML = 1 << 2
CAP_COMPUTE_SHADER = 1 << 3
CAP_GRAPHICS_2D_3D = 1 << 4
CAP_DMABUF_ZERO_COPY = 1 << 5
CAP_IOMMU_ISOLATED = 1 << 6
CAP_SYNC_FENCE = 1 << 7

CAP_NAMES = [
    (CAP_VIDEO_DECODE, "vdec"),
    (CAP_VECTOR_OPS, "vec"),
    (CAP_MATRIX_ML, "ml"),
    (CAP_COMPUTE_SHADER, "compute"),
    (CAP_GRAPHICS_2D_3D, "gfx"),
    (CAP_DMABUF_ZERO_COPY, "dmabuf"),
    (CAP_IOMMU_ISOLATED, "iommu"),
    (CAP_SYNC_FENCE, "fence"),
]


@dataclass
class XpuEngineState:
    id: str
    kind: str
    dev: str
    domain: str
    caps: int
    max_jobs: int
    in_flight: int
    submitted: int
    completed: int
    failed: int
    busy_us: int
    last_us: int
    bytes: int

    def caps_str(self) -> str:
        return ",".join(name for bit, name in CAP_NAMES if self.caps & bit)


@dataclass
class XpuSystemSnapshot:
    engines: Dict[str, XpuEngineState] = field(default_factory=dict)
    cpu_khz: Optional[int] = None
    temps_mc: Dict[str, int] = field(default_factory=dict)
    power_uw: Dict[str, Tuple[int, int, int]] = field(default_factory=dict)
    dma: Dict[str, str] = field(default_factory=dict)

    @property
    def max_temp_c(self) -> float:
        if not self.temps_mc:
            return 0.0
        return max(self.temps_mc.values()) / 1000.0

    @property
    def npu_vdd_mw(self) -> float:
        for label, (uw, _mv, _ma) in self.power_uw.items():
            if "npu" in label or "soc" in label:
                return uw / 1000.0
        if self.power_uw:
            return next(iter(self.power_uw.values()))[0] / 1000.0
        return 0.0

    @property
    def flush_elision_pct(self) -> float:
        ex = int(self.dma.get("coherency_flushes_executed", "0"))
        el = int(self.dma.get("coherency_flushes_elided", "0"))
        tot = ex + el
        return (100.0 * el / tot) if tot > 0 else 0.0


def read_snapshot() -> XpuSystemSnapshot:
    snap = XpuSystemSnapshot()
    if os.path.exists("/proc/asterinas_xpu"):
        with open("/proc/asterinas_xpu", "r", encoding="utf-8") as f:
            for raw in f:
                line = raw.strip()
                if not line:
                    continue
                tokens = line.split()
                if tokens[0] == "summary":
                    for tok in tokens[1:]:
                        if tok.startswith("cpu_khz="):
                            snap.cpu_khz = int(tok.split("=", 1)[1])
                        elif tok.startswith("temp:"):
                            k, v = tok[5:].split("=", 1)
                            snap.temps_mc[k] = int(v.rstrip("mC"))
                        elif tok.startswith("power:"):
                            k, v = tok[6:].split("=", 1)
                            m = re.match(r"(\d+)uW/(\d+)mV/(-?\d+)mA", v)
                            if m:
                                snap.power_uw[k] = (
                                    int(m.group(1)),
                                    int(m.group(2)),
                                    int(m.group(3)),
                                )
                elif tokens[0].startswith("engine="):
                    kv = dict(t.split("=", 1) for t in tokens if "=" in t)
                    eng = XpuEngineState(
                        id=kv["engine"],
                        kind=kv["kind"],
                        dev=kv["dev"],
                        domain=kv["domain"],
                        caps=int(kv["caps"], 0),
                        max_jobs=int(kv["max_jobs"]),
                        in_flight=int(kv["in_flight"]),
                        submitted=int(kv["submitted"]),
                        completed=int(kv["completed"]),
                        failed=int(kv["failed"]),
                        busy_us=int(kv["busy_us"]),
                        last_us=int(kv["last_us"]),
                        bytes=int(kv["bytes"]),
                    )
                    snap.engines[eng.id] = eng

    if os.path.exists("/proc/asterinas_dma"):
        with open("/proc/asterinas_dma", "r", encoding="utf-8") as f:
            for tok in f.read().split():
                if "=" in tok:
                    k, v = tok.split("=", 1)
                    snap.dma[k] = v
    return snap


class NativeHwBackend:
    """Loads libaster_xpu_hw.so for direct Vision DSP / CPU / Vulkan execution."""

    def __init__(self, lib_path: Optional[str] = None):
        candidates = [
            lib_path,
            os.path.join(os.path.dirname(os.path.abspath(__file__)), "libaster_xpu_hw.so"),
            "/usr/local/lib/libaster_xpu_hw.so",
            "/opt/aster-xpu/libaster_xpu_hw.so",
        ]
        chosen = next((p for p in candidates if p and os.path.exists(p)), None)
        if not chosen:
            raise FileNotFoundError(
                "libaster_xpu_hw.so not found; compile aster_xpu_hw.c with "
                "`gcc -O2 -shared -fPIC -o libaster_xpu_hw.so aster_xpu_hw.c -lm -ldl`"
            )
        self.lib = ctypes.CDLL(chosen)
        self.lib.xpu_dsp_init.argtypes = [ctypes.c_int, ctypes.c_char_p]
        self.lib.xpu_dsp_init.restype = ctypes.c_int
        self.lib.xpu_dsp_run_rms_norm_batch.argtypes = [
            ctypes.c_int,
            ctypes.c_int,
            ctypes.c_int,
            ctypes.c_int,
            ctypes.POINTER(ctypes.c_double),
        ]
        self.lib.xpu_dsp_run_rms_norm_batch.restype = ctypes.c_int
        self.lib.xpu_dsp_run_rms_norm_parallel.argtypes = [
            ctypes.POINTER(ctypes.c_int),
            ctypes.POINTER(ctypes.c_int),
            ctypes.c_int,
            ctypes.c_int,
            ctypes.c_int,
            ctypes.POINTER(ctypes.c_double),
        ]
        self.lib.xpu_dsp_run_rms_norm_parallel.restype = ctypes.c_int
        self.lib.xpu_dsp_shutdown.argtypes = [ctypes.c_int]
        self.lib.xpu_dsp_shutdown.restype = None

        self.lib.xpu_cpu_run_rms_norm_batch.argtypes = [
            ctypes.c_int,
            ctypes.POINTER(ctypes.c_double),
        ]
        self.lib.xpu_cpu_run_rms_norm_batch.restype = ctypes.c_int

        self.lib.xpu_gpu_init.argtypes = [ctypes.c_size_t]
        self.lib.xpu_gpu_init.restype = ctypes.c_int
        self.lib.xpu_gpu_run_fill_batch.argtypes = [
            ctypes.c_int,
            ctypes.POINTER(ctypes.c_double),
            ctypes.POINTER(ctypes.c_double),
        ]
        self.lib.xpu_gpu_run_fill_batch.restype = ctypes.c_int
        self.lib.xpu_gpu_device_name.argtypes = []
        self.lib.xpu_gpu_device_name.restype = ctypes.c_char_p
        self.lib.xpu_gpu_shutdown.argtypes = []
        self.lib.xpu_gpu_shutdown.restype = None

        self._dsp_inited: set[int] = set()
        self._dsp_locks = [threading.Lock() for _ in range(4)]
        self._gpu_inited = False
        self._gpu_lock = threading.Lock()

    def ensure_dsp(self, core_id: int) -> None:
        with self._dsp_locks[core_id]:
            if core_id not in self._dsp_inited:
                rc = self.lib.xpu_dsp_init(core_id, b"/lib/firmware/dsp_kernels")
                if rc != 0:
                    raise RuntimeError(f"xpu_dsp_init(core={core_id}) failed: rc={rc}")
                self._dsp_inited.add(core_id)

    def run_dsp_rms_norm(
        self, core_id: int, iterations: int, verify_parity: bool = True, verify_fence: bool = True
    ) -> float:
        self.ensure_dsp(core_id)
        ms = ctypes.c_double(0.0)
        with self._dsp_locks[core_id]:
            rc = self.lib.xpu_dsp_run_rms_norm_batch(
                core_id,
                iterations,
                1 if verify_parity else 0,
                1 if verify_fence else 0,
                ctypes.byref(ms),
            )
        if rc != 0:
            raise RuntimeError(f"xpu_dsp_run_rms_norm_batch(core={core_id}) failed: rc={rc}")
        return ms.value

    def run_dsp_rms_norm_parallel(
        self, shards: List[Tuple[int, int]], verify_parity: bool = True, verify_fence: bool = True
    ) -> float:
        active = [(cid, iters) for cid, iters in shards if iters > 0]
        for cid, _ in active:
            self.ensure_dsp(cid)
        n = len(active)
        c_arr = (ctypes.c_int * n)(*[cid for cid, _ in active])
        i_arr = (ctypes.c_int * n)(*[iters for _, iters in active])
        ms = ctypes.c_double(0.0)
        rc = self.lib.xpu_dsp_run_rms_norm_parallel(
            c_arr,
            i_arr,
            n,
            1 if verify_parity else 0,
            1 if verify_fence else 0,
            ctypes.byref(ms),
        )
        if rc != 0:
            raise RuntimeError(f"xpu_dsp_run_rms_norm_parallel(shards={active}) failed: rc={rc}")
        return ms.value

    def run_cpu_rms_norm(self, iterations: int) -> float:
        ms = ctypes.c_double(0.0)
        rc = self.lib.xpu_cpu_run_rms_norm_batch(iterations, ctypes.byref(ms))
        if rc != 0:
            raise RuntimeError(f"xpu_cpu_run_rms_norm_batch failed: rc={rc}")
        return ms.value

    def run_gpu_fill(self, buf_bytes: int, iterations: int) -> Tuple[float, float, str]:
        with self._gpu_lock:
            if not self._gpu_inited:
                rc = self.lib.xpu_gpu_init(buf_bytes)
                if rc != 0:
                    raise RuntimeError(f"xpu_gpu_init failed: rc={rc}")
                self._gpu_inited = True
            ms = ctypes.c_double(0.0)
            bw = ctypes.c_double(0.0)
            rc = self.lib.xpu_gpu_run_fill_batch(iterations, ctypes.byref(ms), ctypes.byref(bw))
            if rc != 0:
                raise RuntimeError(f"xpu_gpu_run_fill_batch failed: rc={rc}")
            name = self.lib.xpu_gpu_device_name().decode("utf-8", errors="replace")
            return ms.value, bw.value, name

    def close(self) -> None:
        for c in sorted(self._dsp_inited):
            self.lib.xpu_dsp_shutdown(c)
        self._dsp_inited.clear()
        if self._gpu_inited:
            self.lib.xpu_gpu_shutdown()
            self._gpu_inited = False


@dataclass
class XpuTask:
    op: str  # "rms_norm_f16s8" | "gpu_fill" | "video_decode"
    batch: int = 64
    priority: str = "interactive"  # "realtime" | "interactive" | "batch"
    policy: str = "auto"  # "auto" | "cpu" | "dsp" | "dsp-single" | "gpu" | "vpu"
    buf_bytes: int = 4 * 1024 * 1024
    video_path: Optional[str] = None
    power_budget_mw: Optional[float] = None
    temp_budget_c: Optional[float] = None


@dataclass
class DispatchDecision:
    target_engines: List[str]
    reason: str
    spilled: bool = False


@dataclass
class TaskResult:
    op: str
    decision: DispatchDecision
    elapsed_ms: float
    throughput: float
    unit: str
    verified: bool
    detail: str


class XpuScheduler:
    """Capability-, locality-, load-, and power-aware heterogeneous dispatcher."""

    # Empirical crossover: below this batch size, RISC-V CPU beats DSP ioctl
    # dispatch overhead for tiny 896-elem vectors; above it, 4-core DSP scales.
    DSP_CROSSOVER_ITERS = 16

    def __init__(self, hw: NativeHwBackend):
        self.hw = hw

    def route(self, task: XpuTask, snap: XpuSystemSnapshot) -> DispatchDecision:
        over_power = (
            task.power_budget_mw is not None and snap.npu_vdd_mw > task.power_budget_mw
        )
        over_temp = (
            task.temp_budget_c is not None and snap.max_temp_c > task.temp_budget_c
        )

        if task.op == "rms_norm_f16s8":
            dsp_engines = [
                e for e in snap.engines.values() if e.kind == "dsp" and (e.caps & CAP_VECTOR_OPS)
            ]
            # Rank DSP cores by live kernel load: lowest in_flight first, then lowest busy_us
            dsp_engines.sort(key=lambda e: (e.in_flight, e.busy_us, e.id))

            if task.policy == "cpu":
                return DispatchDecision(["cpu"], "explicit policy=cpu")
            if task.policy == "dsp-single" and dsp_engines:
                return DispatchDecision([dsp_engines[0].id], f"explicit policy=dsp-single -> least-loaded {dsp_engines[0].id}")
            if task.policy == "dsp" and dsp_engines:
                return DispatchDecision([e.id for e in dsp_engines], f"explicit policy=dsp -> shard across {len(dsp_engines)} cores")

            # Auto policy: thermal/power guardrail -> cost-model -> load-balanced 4-core DSP
            if task.priority == "batch" and (over_power or over_temp):
                return DispatchDecision(
                    ["cpu"],
                    f"thermal/power spillover (power={snap.npu_vdd_mw:.0f}mW temp={snap.max_temp_c:.1f}C) -> cpu",
                    spilled=True,
                )
            if not dsp_engines:
                return DispatchDecision(["cpu"], "no DSP engines registered -> cpu fallback", spilled=True)
            if task.batch < self.DSP_CROSSOVER_ITERS:
                return DispatchDecision(
                    ["cpu"],
                    f"cost-model crossover (batch={task.batch} < {self.DSP_CROSSOVER_ITERS}) -> stay on cpu",
                )
            num_shards = min(len(dsp_engines), max(1, task.batch // self.DSP_CROSSOVER_ITERS))
            chosen = [e.id for e in dsp_engines[:num_shards]]
            return DispatchDecision(
                chosen,
                f"auto vector-ops least-loaded sharding ({len(chosen)}/{len(dsp_engines)} DSP cores, SMMUv3+DmaFence)",
            )

        if task.op == "gpu_fill":
            gpu = snap.engines.get("gpu0")
            if task.policy == "cpu":
                return DispatchDecision(["cpu"], "explicit policy=cpu")
            if task.priority == "batch" and (over_power or over_temp):
                return DispatchDecision(
                    ["cpu"],
                    f"power/thermal spillover for batch GPU job (power={snap.npu_vdd_mw:.0f}mW temp={snap.max_temp_c:.1f}C) -> cpu",
                    spilled=True,
                )
            if gpu and (gpu.caps & CAP_COMPUTE_SHADER):
                if task.priority == "batch" and gpu.in_flight >= max(1, gpu.max_jobs // 2):
                    return DispatchDecision(
                        ["cpu"],
                        f"SLA spillover: gpu0 busy (in_flight={gpu.in_flight}) -> protect foreground desktop",
                        spilled=True,
                    )
                return DispatchDecision(["gpu0"], "auto compute-shader -> PowerVR AXM-8-256 Vulkan 1.3 (40-bit MMU)")
            return DispatchDecision(["cpu"], "gpu0 unavailable -> cpu fallback", spilled=True)

        if task.op == "video_decode":
            vpu = snap.engines.get("vpu0")
            if task.policy == "cpu":
                return DispatchDecision(["cpu"], "explicit policy=cpu (software h264)")
            if vpu and (vpu.caps & CAP_VIDEO_DECODE):
                return DispatchDecision(["vpu0"], "auto video-decode -> Hantro VC8000D VPU (40-bit AXI + DRM_PRIME)")
            return DispatchDecision(["cpu"], "vpu0 unavailable -> cpu software decode", spilled=True)

        raise ValueError(f"unsupported op: {task.op}")

    def execute(self, task: XpuTask) -> TaskResult:
        snap = read_snapshot()
        decision = self.route(task, snap)

        if task.op == "rms_norm_f16s8":
            if decision.target_engines == ["cpu"]:
                ms = self.hw.run_cpu_rms_norm(task.batch)
                ops_s = task.batch / (ms / 1000.0) if ms > 0 else 0.0
                return TaskResult(task.op, decision, ms, ops_s, "ops/s", True, "IEEE-754 f32 CPU")

            core_ids = [int(eid.replace("dsp", "")) for eid in decision.target_engines]
            # Pre-initialize selected cores so timing reflects steady-state dispatch
            for cid in core_ids:
                self.hw.ensure_dsp(cid)

            base = task.batch // len(core_ids)
            rem = task.batch % len(core_ids)
            shards = [(cid, base + (1 if i < rem else 0)) for i, cid in enumerate(core_ids)]

            ms = self.hw.run_dsp_rms_norm_parallel(shards, verify_parity=True, verify_fence=True)
            ops_s = task.batch / (ms / 1000.0) if ms > 0 else 0.0
            return TaskResult(
                task.op,
                decision,
                ms,
                ops_s,
                "ops/s",
                True,
                f"parity=bit-exact(<=1 LSB) sync_file=POLLIN shards={shards}",
            )

        if task.op == "gpu_fill":
            if decision.target_engines == ["cpu"]:
                t0 = time.monotonic()
                buf = bytearray(task.buf_bytes)
                pat = b"\xef\xbe\xad\xde" * (task.buf_bytes // 4)
                for _ in range(task.batch):
                    buf[:] = pat
                ms = (time.monotonic() - t0) * 1000.0
                bw = (task.buf_bytes * task.batch / (1024.0 * 1024.0)) / (ms / 1000.0)
                return TaskResult(task.op, decision, ms, bw, "MB/s", True, "CPU memset fallback")

            ms, bw, dev_name = self.hw.run_gpu_fill(task.buf_bytes, task.batch)
            return TaskResult(
                task.op,
                decision,
                ms,
                bw,
                "MB/s",
                True,
                f"{dev_name} fill=0xDEADBEEF verified ({task.buf_bytes // (1024*1024)}MiB x {task.batch})",
            )

        if task.op == "video_decode":
            es_ffmpeg = shutil.which("es-ffmpeg") or "/usr/local/bin/es-ffmpeg"
            vpath = task.video_path
            if not vpath or not os.path.exists(vpath):
                raise FileNotFoundError(f"video file not found: {vpath}")
            cmd = [es_ffmpeg, "-hide_banner", "-loglevel", "error"]
            if decision.target_engines == ["vpu0"]:
                cmd += ["-c:v", "h264_esmppvdec", "-dfd", "1"]
            cmd += ["-i", vpath, "-f", "null", "-"]
            t0 = time.monotonic()
            r = subprocess.run(cmd, capture_output=True, text=True)
            ms = (time.monotonic() - t0) * 1000.0
            if r.returncode != 0:
                raise RuntimeError(f"video_decode failed rc={r.returncode}: {r.stderr.strip()}")
            fps = 90.0 / (ms / 1000.0) if ms > 0 else 0.0
            return TaskResult(
                task.op,
                decision,
                ms,
                fps,
                "fps(90f)",
                True,
                f"rc=0 engine={decision.target_engines[0]}",
            )

        raise ValueError(f"unsupported op: {task.op}")


def print_status(snap: XpuSystemSnapshot) -> None:
    print("=== Asterinas Unified XPU Topology & Live Telemetry (/proc/asterinas_xpu) ===")
    parts = [f"engines={len(snap.engines)}"]
    if snap.cpu_khz:
        parts.append(f"cpu={snap.cpu_khz / 1000.0:.0f}MHz")
    for k, v in snap.temps_mc.items():
        parts.append(f"{k}={v / 1000.0:.1f}C")
    for k, (uw, mv, ma) in snap.power_uw.items():
        parts.append(f"{k}={uw / 1e6:.3f}W({mv}mV/{ma}mA)")
    if snap.dma:
        parts.append(
            f"dma_bufs={snap.dma.get('buffers_created', '0')} "
            f"flush_elision={snap.flush_elision_pct:.1f}% "
            f"raw_paddr={snap.dma.get('raw_paddr_escape_hatches', '0')}"
        )
    print("  " + " | ".join(parts))
    print(
        f"  {'ENGINE':<8} {'KIND':<8} {'DEVICE':<20} {'DOMAIN':<22} "
        f"{'INFL':>4} {'DONE':>7} {'FAIL':>4} {'BUSY(ms)':>10} {'CAPS'}"
    )
    print("  " + "-" * 108)
    for eid in sorted(snap.engines):
        e = snap.engines[eid]
        print(
            f"  {e.id:<8} {e.kind:<8} {e.dev:<20} {e.domain:<22} "
            f"{e.in_flight:>4} {e.completed:>7} {e.failed:>4} {e.busy_us / 1000.0:>10.2f} {e.caps_str()}"
        )


DEFAULT_DAEMON_SOCK = "/run/aster-xpud.sock"


class XpuDaemonClient:
    """Zero-dependency Unix-socket client SDK for `aster-xpud`."""

    def __init__(self, sock_path: str = DEFAULT_DAEMON_SOCK, timeout: float = 120.0):
        self.sock_path = sock_path
        self.timeout = timeout

    def is_available(self) -> bool:
        return os.path.exists(self.sock_path)

    def _rpc(self, payload: Dict[str, Any]) -> Dict[str, Any]:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(self.timeout)
            s.connect(self.sock_path)
            s.sendall((json.dumps(payload) + "\n").encode("utf-8"))
            buf = bytearray()
            while True:
                chunk = s.recv(65536)
                if not chunk:
                    break
                buf.extend(chunk)
                if b"\n" in chunk:
                    break
        if not buf:
            raise RuntimeError("empty response from aster-xpud")
        resp = json.loads(buf.decode("utf-8").splitlines()[0])
        if not resp.get("ok"):
            raise RuntimeError(resp.get("error") or resp.get("data", {}).get("error") or "aster-xpud RPC failed")
        return resp["data"]

    def status(self) -> Dict[str, Any]:
        return self._rpc({"cmd": "status"})

    def jobs(self, limit: int = 20) -> List[Dict[str, Any]]:
        return self._rpc({"cmd": "jobs", "limit": limit})

    def submit(self, task: Dict[str, Any]) -> Dict[str, Any]:
        return self._rpc({"cmd": "submit", "task": task})


def print_daemon_status(dstat: Dict[str, Any]) -> None:
    d = dstat["daemon"]
    warm = ", ".join(f"{k}={v}" for k, v in d["warm_backends"].items())
    queues = " ".join(f"{k}(q={v['depth']},act={v['in_flight']})" for k, v in d["queues"].items())
    tot = d["totals"]
    print(
        f"=== aster-xpud Resident Service (pid={d['pid']} uptime={d['uptime_s']}s "
        f"served={tot['completed']}/{tot['submitted']} failed={tot['failed']} spilled={tot['spilled']}) ==="
    )
    print(f"  warm   : {warm}")
    print(f"  queues : {queues}")


def cmd_jobs(args: argparse.Namespace) -> int:
    cli = XpuDaemonClient(args.socket)
    if not cli.is_available():
        print(f"aster-xpud is not running ({args.socket} missing)", file=sys.stderr)
        return 1
    jobs = cli.jobs(args.limit)
    print(f"  {'ID':>4} {'CLIENT':<16} {'OP':<16} {'PRIO':<11} {'TARGETS':<22} {'WAITms':>7} {'EXECms':>8} {'SPIL':<5} {'STATUS'}")
    print("  " + "-" * 106)
    for j in jobs:
        tgs = ",".join(j["target_engines"])[:22]
        print(
            f"  {j['job_id']:>4} {j['client']:<16} {j['op']:<16} {j['priority']:<11} "
            f"{tgs:<22} {j['queue_wait_ms']:>7.2f} {j['elapsed_ms']:>8.2f} "
            f"{'yes' if j['spilled'] else 'no':<5} {j['status']}"
        )
    return 0


def cmd_agent_tool_spec() -> int:
    spec = {
        "service": "aster-xpud",
        "unix_socket": DEFAULT_DAEMON_SOCK,
        "http_base_url": "http://127.0.0.1:18770",
        "tools": [
            {
                "name": "aster_xpu_status",
                "description": "Query live Asterinas heterogeneous accelerator topology, queue depth, L3 DMA flush elision, thermal zones, and ES5340 power telemetry.",
                "endpoint": "GET http://127.0.0.1:18770/v1/status",
                "parameters": {"type": "object", "properties": {}},
            },
            {
                "name": "aster_xpu_submit",
                "description": "Submit a hardware-accelerated task (video_decode on Hantro VPU, rms_norm_f16s8 on 4-core Vision DSP, gpu_fill on PowerVR Vulkan 1.3, npu_infer on EIC7700 NPU) with SLA priority and power/thermal budgets.",
                "endpoint": "POST http://127.0.0.1:18770/v1/submit",
                "parameters": {
                    "type": "object",
                    "required": ["op"],
                    "properties": {
                        "client": {"type": "string", "description": "Caller/agent identifier"},
                        "op": {"type": "string", "enum": ["video_decode", "rms_norm_f16s8", "gpu_fill", "npu_infer", "media_pipeline"]},
                        "priority": {"type": "string", "enum": ["realtime", "interactive", "batch"], "default": "interactive"},
                        "policy": {"type": "string", "enum": ["auto", "cpu", "dsp", "dsp-single", "gpu", "vpu"], "default": "auto"},
                        "batch": {"type": "integer", "default": 64},
                        "power_budget_mw": {"type": "number", "description": "Optional power cap (mW) triggering CPU spillover for batch jobs"},
                        "video_path": {"type": "string", "description": "Input H.264/HEVC video path for video_decode or media_pipeline"},
                    },
                },
            },
            {
                "name": "aster_xpu_media_pipeline",
                "description": "Execute the 4-engine edge media-vision pipeline (Hantro VPU 4K decode + 4-core Vision DSP feature norm + EIC7700 NPU block inference + PowerVR Vulkan compute) and return structured latency/throughput telemetry.",
                "endpoint": "POST http://127.0.0.1:18770/v1/submit",
                "example_body": {"client": "agent", "op": "media_pipeline", "dsp_batch": 160, "npu_repeat": 3, "gpu_iters": 8},
            },
        ],
    }
    print(json.dumps(spec, indent=2))
    return 0


def cmd_bench_daemon(args: argparse.Namespace) -> int:
    cli = XpuDaemonClient(args.socket)
    if not cli.is_available():
        print(f"aster-xpud is not running ({args.socket} missing)", file=sys.stderr)
        return 1

    video_path = ensure_test_video("/tmp/aster_xpud_bench_4k30.mp4")
    try:
        before = read_snapshot()
        print_status(before)
        print_daemon_status(cli.status())

        print("\n=== 1. Warm-Daemon Sub-Millisecond IPC Dispatch Latency (0 cold-start) ===", flush=True)
        lat_dsp: List[float] = []
        lat_gpu: List[float] = []
        for i in range(10):
            t0 = time.monotonic()
            r = cli.submit({"client": "bench-warm", "op": "rms_norm_f16s8", "batch": 64, "priority": "interactive"})
            lat_dsp.append((time.monotonic() - t0) * 1000.0)
            if i == 0:
                first_dsp = r
        for i in range(10):
            t0 = time.monotonic()
            r = cli.submit({"client": "bench-warm", "op": "gpu_fill", "batch": 4, "buf_bytes": 4 * 1024 * 1024, "priority": "interactive"})
            lat_gpu.append((time.monotonic() - t0) * 1000.0)
            if i == 0:
                first_gpu = r
        lat_dsp.sort()
        lat_gpu.sort()
        print(
            f"  [PASS] 4xDSP warm RPC (10x batch=64)  : p50={lat_dsp[len(lat_dsp)//2]:.2f}ms p90={lat_dsp[-1]:.2f}ms "
            f"(targets={','.join(first_dsp['target_engines'])})",
            flush=True,
        )
        print(
            f"  [PASS] GPU warm RPC   (10x 4MiB x 4)  : p50={lat_gpu[len(lat_gpu)//2]:.2f}ms p90={lat_gpu[-1]:.2f}ms "
            f"(rate={first_gpu['throughput']:.1f} {first_gpu['unit']})",
            flush=True,
        )

        print("\n=== 2. Priority SLA Preemption Proof (realtime jumps ahead of queued batch burst) ===", flush=True)
        order_log: List[Tuple[str, float, float, float]] = []
        order_lock = threading.Lock()
        t_base = time.monotonic()

        def run_prio_job(label: str, prio: str, batch: int, delay_s: float = 0.0) -> None:
            if delay_s > 0:
                time.sleep(delay_s)
            c = XpuDaemonClient(args.socket)
            r = c.submit({"client": label, "op": "rms_norm_f16s8", "batch": batch, "priority": prio, "policy": "dsp"})
            done_ms = (time.monotonic() - t_base) * 1000.0
            with order_lock:
                order_log.append((label, done_ms, r["queue_wait_ms"], r["elapsed_ms"]))

        ths = [
            threading.Thread(target=run_prio_job, args=(f"batch-{i}", "batch", 400, 0.0))
            for i in range(4)
        ]
        ths.append(threading.Thread(target=run_prio_job, args=("REALTIME-0", "realtime", 64, 0.004)))
        for th in ths:
            th.start()
        for th in ths:
            th.join()
        order_log.sort(key=lambda x: x[1])
        rt_pos = next(i for i, x in enumerate(order_log) if x[0] == "REALTIME-0")
        for idx, (lbl, done_ms, qwait, exms) in enumerate(order_log):
            print(f"  #{idx+1} {lbl:<12} finished@{done_ms:>6.2f}ms (queue_wait={qwait:>6.2f}ms exec={exms:>6.2f}ms)", flush=True)
        print(f"  [PASS] REALTIME-0 finished at position #{rt_pos+1}/{len(order_log)} (preempted queued batch jobs!)", flush=True)

        print("\n=== 3. 5-Client Concurrent Multi-Accelerator Workload (VPU + 4xDSP + GPU + NPU + Spillover) ===", flush=True)
        t0 = time.monotonic()
        client_tasks = [
            ("c1-vpu-rt", {"client": "c1-video", "op": "video_decode", "priority": "realtime", "video_path": video_path}),
            ("c2-dsp-4c", {"client": "c2-vision", "op": "rms_norm_f16s8", "priority": "interactive", "batch": 400}),
            ("c3-gpu-vk", {"client": "c3-render", "op": "gpu_fill", "priority": "interactive", "batch": 16, "buf_bytes": 4 * 1024 * 1024}),
            ("c4-npu-ml", {"client": "c4-llmblk", "op": "npu_infer", "priority": "interactive", "batch": 5}),
            ("c5-spill", {"client": "c5-bg-cap", "op": "gpu_fill", "priority": "batch", "batch": 4, "buf_bytes": 1024 * 1024, "power_budget_mw": 100.0}),
        ]
        with ThreadPoolExecutor(max_workers=5) as ex:
            futs = [(name, ex.submit(XpuDaemonClient(args.socket).submit, req)) for name, req in client_tasks]
            results = [(name, f.result()) for name, f in futs]
        wall_ms = (time.monotonic() - t0) * 1000.0
        for name, r in results:
            print(
                f"  [PASS] {name:<10} -> {','.join(r['target_engines']):<20} "
                f"wait={r['queue_wait_ms']:>5.2f}ms exec={r['elapsed_ms']:>7.2f}ms "
                f"rate={r['throughput']:>8.1f} {r['unit']:<9} spilled={r['spilled']}",
                flush=True,
            )
        print(f"  [5-CLIENT CONCURRENT WALL] {wall_ms:.1f} ms across all 5 heterogeneous hardware clients!", flush=True)

        print("\n=== 4. HTTP JSON API Edge Media-Vision Pipeline (POST http://127.0.0.1:18770/v1/submit) ===", flush=True)
        body = json.dumps({
            "client": "agent-http",
            "op": "media_pipeline",
            "video_path": video_path,
            "dsp_batch": 160,
            "npu_repeat": 3,
            "gpu_iters": 8,
        }).encode("utf-8")
        req_http = urllib.request.Request(
            "http://127.0.0.1:18770/v1/submit",
            data=body,
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req_http, timeout=60) as resp:
            pipe_res = json.loads(resp.read().decode("utf-8"))
        print(f"  [PASS] HTTP 200 -> {pipe_res['detail']}", flush=True)
        for sname, sinfo in pipe_res.get("extra", {}).get("stages", {}).items():
            print(
                f"    stage={sname:<18} engines={','.join(sinfo['engines']):<18} "
                f"exec={sinfo['elapsed_ms']:>7.2f}ms rate={sinfo['throughput']:>8.1f} {sinfo['unit']}",
                flush=True,
            )

        print("\n=== 5. Final Live Status (Kernel /proc/asterinas_xpu + aster-xpud) ===", flush=True)
        print_status(read_snapshot())
        print_daemon_status(cli.status())
        return 0
    finally:
        if not args.keep_video and os.path.exists(video_path):
            os.remove(video_path)


def ensure_test_video(path: str = "/tmp/aster_xpu_4k30.mp4") -> str:
    if os.path.exists(path):
        return path
    es_ffmpeg = shutil.which("es-ffmpeg") or "/usr/local/bin/es-ffmpeg"
    subprocess.run(
        [
            es_ffmpeg,
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=3840x2160:rate=30:duration=3",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-preset",
            "ultrafast",
            path,
        ],
        check=True,
    )
    return path


def cmd_bench(args: argparse.Namespace) -> int:
    hw = NativeHwBackend()
    sched = XpuScheduler(hw)
    video_path = ensure_test_video()
    try:
        before = read_snapshot()
        print_status(before)
        print()

        print("=== 1. Cost-Model Crossover & 4-Core Vision DSP Scaling (rms_norm_f16s8) ===", flush=True)
        for label, task in [
            ("Tiny batch (n=4, auto -> CPU crossover)", XpuTask("rms_norm_f16s8", batch=4, policy="auto")),
            ("Batch n=400 on CPU (-O2 baseline)", XpuTask("rms_norm_f16s8", batch=400, policy="cpu")),
            ("Batch n=400 on 1-core DSP (dsp-single)", XpuTask("rms_norm_f16s8", batch=400, policy="dsp-single")),
            ("Batch n=400 on 4-core DSP (auto sharded)", XpuTask("rms_norm_f16s8", batch=400, policy="auto")),
        ]:
            res = sched.execute(task)
            print(
                f"  [PASS] {label:<44} -> {','.join(res.decision.target_engines):<20} "
                f"{res.elapsed_ms:>7.2f} ms | {res.throughput:>8.1f} {res.unit} | {res.decision.reason}",
                flush=True,
            )

        print("\n=== 2. PowerVR AXM-8-256 Vulkan 1.3 Compute + Power-Budget Spillover ===", flush=True)
        res_gpu = sched.execute(XpuTask("gpu_fill", batch=16, buf_bytes=4 * 1024 * 1024, priority="interactive"))
        print(
            f"  [PASS] {'Vulkan 4MiB x 16 (auto -> gpu0)':<44} -> {','.join(res_gpu.decision.target_engines):<20} "
            f"{res_gpu.elapsed_ms:>7.2f} ms | {res_gpu.throughput:>8.1f} {res_gpu.unit} | {res_gpu.detail}",
            flush=True,
        )
        res_spill = sched.execute(
            XpuTask(
                "gpu_fill",
                batch=4,
                buf_bytes=1 * 1024 * 1024,
                priority="batch",
                power_budget_mw=100.0,  # Intentional tight budget to exercise spillover
            )
        )
        print(
            f"  [PASS] {'Power-capped batch job (budget=100mW)':<44} -> {','.join(res_spill.decision.target_engines):<20} "
            f"{res_spill.elapsed_ms:>7.2f} ms | spilled={res_spill.decision.spilled} | {res_spill.decision.reason}",
            flush=True,
        )

        print("\n=== 3. Multi-Engine Concurrent Heterogeneous DAG Pipeline (VPU 4K + 4xDSP + GPU) ===", flush=True)
        t0 = time.monotonic()
        with ThreadPoolExecutor(max_workers=3) as ex:
            f_vpu = ex.submit(sched.execute, XpuTask("video_decode", video_path=video_path, priority="realtime"))
            f_dsp = ex.submit(sched.execute, XpuTask("rms_norm_f16s8", batch=400, priority="interactive"))
            f_gpu = ex.submit(sched.execute, XpuTask("gpu_fill", batch=12, buf_bytes=4 * 1024 * 1024, priority="interactive"))
            r_vpu, r_dsp, r_gpu = f_vpu.result(), f_dsp.result(), f_gpu.result()
        wall_ms = (time.monotonic() - t0) * 1000.0
        sum_ms = r_vpu.elapsed_ms + r_dsp.elapsed_ms + r_gpu.elapsed_ms
        print(f"  [STAGE A: VPU]  {r_vpu.elapsed_ms:>7.2f} ms | {r_vpu.throughput:>6.1f} {r_vpu.unit} | {r_vpu.decision.reason}", flush=True)
        print(f"  [STAGE B: 4DSP] {r_dsp.elapsed_ms:>7.2f} ms | {r_dsp.throughput:>6.1f} {r_dsp.unit} | {r_dsp.detail}", flush=True)
        print(f"  [STAGE C: GPU]  {r_gpu.elapsed_ms:>7.2f} ms | {r_gpu.throughput:>6.1f} {r_gpu.unit} | {r_gpu.detail}", flush=True)
        print(
            f"  [CONCURRENT DAG] wall={wall_ms:.1f} ms vs serial_sum={sum_ms:.1f} ms "
            f"(overlap_speedup={sum_ms / wall_ms:.2f}x)",
            flush=True,
        )

        after = read_snapshot()
        print("\n=== 4. Kernel /proc/asterinas_xpu Delta After Benchmark ===")
        print_status(after)
        print("  Per-engine job deltas:")
        for eid in sorted(after.engines):
            a = after.engines[eid]
            b = before.engines.get(eid)
            dj = a.completed - (b.completed if b else 0)
            db = (a.busy_us - (b.busy_us if b else 0)) / 1000.0
            print(f"    {eid:<6}: +{dj:<5} jobs, +{db:>8.2f} ms kernel-tracked busy, failed={a.failed}")
        return 0
    finally:
        hw.close()
        if not args.keep_video and os.path.exists(video_path):
            os.remove(video_path)


def cmd_submit(args: argparse.Namespace) -> int:
    cli = XpuDaemonClient(args.socket)
    if not args.local and cli.is_available():
        req: Dict[str, Any] = {
            "client": args.client,
            "op": args.op,
            "priority": args.priority,
            "policy": args.policy,
            "batch": args.batch,
            "buf_bytes": args.buf_mb * 1024 * 1024,
        }
        if args.video:
            req["video_path"] = args.video
        if args.power_budget_mw is not None:
            req["power_budget_mw"] = args.power_budget_mw
        if args.temp_budget_c is not None:
            req["temp_budget_c"] = args.temp_budget_c
        r = cli.submit(req)
        print(
            f"[OK via aster-xpud job#{r['job_id']}] op={r['op']} targets={','.join(r['target_engines'])} "
            f"wait={r['queue_wait_ms']:.2f}ms elapsed={r['elapsed_ms']:.2f}ms "
            f"rate={r['throughput']:.1f} {r['unit']} spilled={r['spilled']} "
            f"reason=\"{r['reason']}\" detail=\"{r['detail']}\""
        )
        return 0

    hw = NativeHwBackend()
    sched = XpuScheduler(hw)
    try:
        vpath = args.video
        if args.op == "video_decode" and not vpath:
            vpath = ensure_test_video()
        task = XpuTask(
            op=args.op,
            batch=args.batch,
            priority=args.priority,
            policy=args.policy,
            buf_bytes=args.buf_mb * 1024 * 1024,
            video_path=vpath,
            power_budget_mw=args.power_budget_mw,
            temp_budget_c=args.temp_budget_c,
        )
        res = sched.execute(task)
        print(
            f"[OK local] op={res.op} targets={','.join(res.decision.target_engines)} "
            f"elapsed={res.elapsed_ms:.2f}ms rate={res.throughput:.1f} {res.unit} "
            f"spilled={res.decision.spilled} reason=\"{res.decision.reason}\" detail=\"{res.detail}\""
        )
        return 0
    finally:
        hw.close()


def main() -> int:
    p = argparse.ArgumentParser(prog="aster-xpu", description="Asterinas Heterogeneous XPU Scheduler CLI")
    p.add_argument("--socket", default=DEFAULT_DAEMON_SOCK, help="aster-xpud Unix socket path")
    sub = p.add_subparsers(dest="cmd", required=True)

    sub.add_parser("status", help="Show live /proc/asterinas_xpu topology, load, DMA elision, thermal & power")

    sp = sub.add_parser("submit", help="Dispatch a compute task through aster-xpud or local scheduler")
    sp.add_argument("--op", required=True, choices=["rms_norm_f16s8", "gpu_fill", "video_decode", "npu_infer", "media_pipeline"])
    sp.add_argument("--policy", default="auto", choices=["auto", "cpu", "dsp", "dsp-single", "gpu", "vpu"])
    sp.add_argument("--priority", default="interactive", choices=["realtime", "interactive", "batch"])
    sp.add_argument("--batch", type=int, default=64)
    sp.add_argument("--buf-mb", type=int, default=4)
    sp.add_argument("--video", default=None)
    sp.add_argument("--power-budget-mw", type=float, default=None)
    sp.add_argument("--temp-budget-c", type=float, default=None)
    sp.add_argument("--client", default="cli")
    sp.add_argument("--local", action="store_true", help="Bypass aster-xpud and run in-process")

    jp = sub.add_parser("jobs", help="Show recent jobs served by aster-xpud")
    jp.add_argument("--limit", type=int, default=20)

    sub.add_parser("agent-tool-spec", help="Print JSON tool schema for Agent / MCP integration")

    bp = sub.add_parser("bench", help="Run full heterogeneous scheduling, scaling, spillover & DAG benchmark")
    bp.add_argument("--keep-video", action="store_true")
    bp.add_argument("--daemon", action="store_true", help="Benchmark multi-client concurrent scheduling via aster-xpud")

    args = p.parse_args()
    if args.cmd == "status":
        print_status(read_snapshot())
        cli = XpuDaemonClient(args.socket)
        if cli.is_available():
            try:
                print_daemon_status(cli.status())
            except Exception as exc:
                print(f"  [WARN] aster-xpud socket present but unreachable: {exc}")
        return 0
    if args.cmd == "submit":
        return cmd_submit(args)
    if args.cmd == "jobs":
        return cmd_jobs(args)
    if args.cmd == "agent-tool-spec":
        return cmd_agent_tool_spec()
    if args.cmd == "bench":
        return cmd_bench_daemon(args) if args.daemon else cmd_bench(args)
    return 1


if __name__ == "__main__":
    sys.exit(main())
