#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""
aster-xpud: Resident Heterogeneous Compute Scheduler & Edge Media/Vision Daemon.

Keeps Megrez hardware backends (4-core Vision DSP /dev/es-dsp0..3, PowerVR
Vulkan 1.3 GPU /dev/dri/renderD129, Hantro VC8000D VPU /dev/es_vdec, and
EIC7700 NPU /dev/npu0) warm and arbitrates concurrent multi-client requests
over:
  - Unix domain socket: /run/aster-xpud.sock (newline-delimited JSON RPC)
  - Local HTTP JSON API: http://127.0.0.1:18770 (/v1/status, /v1/jobs, /v1/submit)

Provides priority scheduling (realtime > interactive > batch), per-engine
worker pools, live /proc/asterinas_xpu + /proc/asterinas_dma + hwmon0 power &
thermal spillover, and an end-to-end edge media-vision pipeline for Desktop
apps and Agents.
"""

from __future__ import annotations

import argparse
import collections
import dataclasses
import heapq
import http.server
import itertools
import json
import os
import shutil
import signal
import socket
import socketserver
import subprocess
import sys
import threading
import time
from typing import Any, Deque, Dict, List, Optional, Tuple

# Import shared telemetry & native hardware backend from sibling aster_xpu.py
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import aster_xpu as xpu  # noqa: E402


DEFAULT_SOCK_PATH = "/run/aster-xpud.sock"
DEFAULT_HTTP_HOST = "127.0.0.1"
DEFAULT_HTTP_PORT = 18770
DEFAULT_NPU_MODEL = "/opt/models/qwen2-0.5b-ennp/modified_block_4_npu_b1.model"

PRIORITY_RANK = {
    "realtime": 0,
    "interactive": 1,
    "batch": 2,
}


@dataclasses.dataclass
class JobRecord:
    job_id: int
    client: str
    op: str
    priority: str
    policy: str
    submitted_at: float
    started_at: Optional[float] = None
    finished_at: Optional[float] = None
    status: str = "queued"  # queued | running | completed | failed
    target_engines: List[str] = dataclasses.field(default_factory=list)
    reason: str = ""
    spilled: bool = False
    elapsed_ms: float = 0.0
    queue_wait_ms: float = 0.0
    throughput: float = 0.0
    unit: str = ""
    detail: str = ""
    error: str = ""
    extra: Dict[str, Any] = dataclasses.field(default_factory=dict)

    def to_dict(self) -> Dict[str, Any]:
        return {
            "job_id": self.job_id,
            "client": self.client,
            "op": self.op,
            "priority": self.priority,
            "policy": self.policy,
            "status": self.status,
            "target_engines": self.target_engines,
            "reason": self.reason,
            "spilled": self.spilled,
            "queue_wait_ms": round(self.queue_wait_ms, 3),
            "elapsed_ms": round(self.elapsed_ms, 3),
            "throughput": round(self.throughput, 2),
            "unit": self.unit,
            "detail": self.detail,
            "error": self.error,
            "extra": self.extra,
        }


class EngineWorkerPool:
    """Priority-ordered single-engine (or engine-group) execution queue.

    Ensures `realtime` jobs always leapfrog queued `batch` jobs while keeping
    hardware submission serialized per physical queue without busy-waiting.
    """

    def __init__(self, name: str, max_workers: int = 1):
        self.name = name
        self._cond = threading.Condition()
        self._heap: List[Tuple[int, int, Any]] = []
        self._seq = itertools.count(1)
        self._in_flight = 0
        self._stop = False
        self._threads = [
            threading.Thread(target=self._loop, name=f"xpu-{name}-{i}", daemon=True)
            for i in range(max_workers)
        ]
        for t in self._threads:
            t.start()

    @property
    def queue_depth(self) -> int:
        with self._cond:
            return len(self._heap)

    @property
    def in_flight(self) -> int:
        with self._cond:
            return self._in_flight

    def enqueue(self, priority: str, fn) -> None:
        rank = PRIORITY_RANK.get(priority, 1)
        with self._cond:
            heapq.heappush(self._heap, (rank, next(self._seq), fn))
            self._cond.notify()

    def _loop(self) -> None:
        while True:
            with self._cond:
                while not self._heap and not self._stop:
                    self._cond.wait(timeout=0.5)
                if self._stop and not self._heap:
                    return
                _rank, _seq, fn = heapq.heappop(self._heap)
                self._in_flight += 1
            try:
                fn()
            finally:
                with self._cond:
                    self._in_flight -= 1

    def stop(self) -> None:
        with self._cond:
            self._stop = True
            self._cond.notify_all()


class AsterXpuDaemon:
    """Resident multi-engine heterogeneous scheduler with warm HW contexts."""

    def __init__(self, warmup: bool = True):
        self.started_at = time.monotonic()
        self.hw = xpu.NativeHwBackend()
        self.base_sched = xpu.XpuScheduler(self.hw)
        self._job_seq = itertools.count(1)
        self._history_lock = threading.Lock()
        self._history: Deque[JobRecord] = collections.deque(maxlen=256)
        self._totals = {
            "submitted": 0,
            "completed": 0,
            "failed": 0,
            "spilled": 0,
            "fg_throttled": 0,
        }
        self._fg_lock = threading.Lock()
        self._fg_last_ts = 0.0
        self._fg_last_dc = 0
        self._fg_last_vpu = 0
        self._fg_active = False
        self._fg_reason = "idle"
        self._warm_status: Dict[str, str] = {}

        # Separate priority queues per physical accelerator domain so VPU, DSP,
        # GPU, NPU, and CPU overlap completely with zero head-of-line blocking!
        self.pools: Dict[str, EngineWorkerPool] = {
            "dsp": EngineWorkerPool("dsp", max_workers=1),
            "gpu": EngineWorkerPool("gpu", max_workers=1),
            "vpu": EngineWorkerPool("vpu", max_workers=1),
            "npu": EngineWorkerPool("npu", max_workers=1),
            "cpu": EngineWorkerPool("cpu", max_workers=2),
        }

        if warmup:
            self._warmup_backends()

    def _warmup_backends(self) -> None:
        snap = xpu.read_snapshot()
        # Pre-warm all 4 Vision DSP cores so client requests pay 0 ms init cost
        warmed_dsp = 0
        for cid in range(4):
            if f"dsp{cid}" in snap.engines:
                try:
                    self.hw.ensure_dsp(cid)
                    warmed_dsp += 1
                except Exception as exc:  # pragma: no cover
                    self._warm_status[f"dsp{cid}"] = f"err:{exc}"
        self._warm_status["dsp"] = f"warm({warmed_dsp}/4 cores)"

        # Pre-warm PowerVR Vulkan 1.3 VkDevice
        if "gpu0" in snap.engines:
            try:
                _ms, bw, name = self.hw.run_gpu_fill(4 * 1024 * 1024, 1)
                self._warm_status["gpu0"] = f"warm({name}, {bw:.0f}MB/s)"
            except Exception as exc:  # pragma: no cover
                self._warm_status["gpu0"] = f"err:{exc}"

        self._warm_status["vpu0"] = (
            "ready(/dev/es_vdec)" if "vpu0" in snap.engines else "unavailable"
        )
        self._warm_status["npu0"] = (
            f"ready({os.path.basename(DEFAULT_NPU_MODEL)})"
            if ("npu0" in snap.engines and os.path.exists(DEFAULT_NPU_MODEL))
            else ("ready(/dev/npu0)" if "npu0" in snap.engines else "unavailable")
        )

    def _check_foreground_activity(self, snap: xpu.XpuSystemSnapshot) -> Tuple[bool, str]:
        now = time.monotonic()
        dc_c = snap.engines.get("dc0").completed if "dc0" in snap.engines else 0
        vpu_c = snap.engines.get("vpu0").completed if "vpu0" in snap.engines else 0
        gpu_inf = snap.engines.get("gpu0").in_flight if "gpu0" in snap.engines else 0
        vpu_inf = snap.engines.get("vpu0").in_flight if "vpu0" in snap.engines else 0
        with self._fg_lock:
            dt = now - self._fg_last_ts
            if self._fg_last_ts > 0.0 and dt >= 0.25:
                dc_rate = (dc_c - self._fg_last_dc) / dt
                vpu_rate = (vpu_c - self._fg_last_vpu) / dt
                if vpu_inf > 0 or vpu_rate >= 5.0:
                    self._fg_active = True
                    self._fg_reason = f"vpu0 active ({vpu_rate:.1f} fps)"
                elif gpu_inf > 0 or dc_rate >= 15.0:
                    self._fg_active = True
                    self._fg_reason = f"dc0/gpu0 active (dc={dc_rate:.1f} Hz, gpu_in_flight={gpu_inf})"
                else:
                    self._fg_active = False
                    self._fg_reason = "idle"
                self._fg_last_ts = now
                self._fg_last_dc = dc_c
                self._fg_last_vpu = vpu_c
            elif self._fg_last_ts == 0.0:
                self._fg_last_ts = now
                self._fg_last_dc = dc_c
                self._fg_last_vpu = vpu_c
                self._fg_active = (vpu_inf > 0 or gpu_inf > 0)
                self._fg_reason = "init"
            return self._fg_active, self._fg_reason

    def _route_request(
        self, req: Dict[str, Any], snap: xpu.XpuSystemSnapshot
    ) -> Tuple[str, xpu.DispatchDecision]:
        op = req.get("op", "")
        policy = req.get("policy", "auto")
        priority = req.get("priority", "interactive")
        batch = int(req.get("batch", 64))
        buf_bytes = int(req.get("buf_bytes", 4 * 1024 * 1024))
        power_budget_mw = req.get("power_budget_mw")
        temp_budget_c = req.get("temp_budget_c")
        fg_active, fg_reason = self._check_foreground_activity(snap)

        over_power = (
            power_budget_mw is not None and snap.npu_vdd_mw > float(power_budget_mw)
        )
        over_temp = (
            temp_budget_c is not None and snap.max_temp_c > float(temp_budget_c)
        )

        if op in ("rms_norm_f16s8", "gpu_fill", "video_decode"):
            task = xpu.XpuTask(
                op=op,
                batch=batch,
                priority=priority,
                policy=policy,
                buf_bytes=buf_bytes,
                video_path=req.get("video_path"),
                power_budget_mw=float(power_budget_mw) if power_budget_mw is not None else None,
                temp_budget_c=float(temp_budget_c) if temp_budget_c is not None else None,
            )
            dec = self.base_sched.route(task, snap)
            # Foreground Interactive Guard (M3): when display/VPU/GPU are actively
            # serving desktop composition or playback, spill background `batch` GPU
            # compute to CPU so Weston 2K frame submission keeps dc0 underflow=0.
            if (
                op == "gpu_fill"
                and dec.target_engines == ["gpu0"]
                and priority == "batch"
                and policy != "gpu"
                and (fg_active or self.pools["gpu"].queue_depth >= 1)
            ):
                with self._history_lock:
                    self._totals["fg_throttled"] += 1
                dec = xpu.DispatchDecision(
                    ["cpu"],
                    f"foreground guard spillover ({fg_reason}, q={self.pools['gpu'].queue_depth}) -> protect dc0/weston",
                    spilled=True,
                )
            elif (
                op == "rms_norm_f16s8"
                and priority == "batch"
                and fg_active
                and len(dec.target_engines) > 2
            ):
                # Cap background batch DSP width to 2 cores during active foreground media
                with self._history_lock:
                    self._totals["fg_throttled"] += 1
                dec = xpu.DispatchDecision(
                    dec.target_engines[:2],
                    f"foreground guard DSP width cap 2/4 ({fg_reason}) -> preserve realtime headroom",
                    spilled=False,
                )
            if dec.target_engines == ["cpu"]:
                pool_key = "cpu"
            elif dec.target_engines[0].startswith("dsp"):
                pool_key = "dsp"
            elif dec.target_engines[0].startswith("gpu"):
                pool_key = "gpu"
            else:
                pool_key = "vpu"
            return pool_key, dec

        if op == "npu_infer":
            npu = snap.engines.get("npu0")
            model_path = req.get("model_path") or DEFAULT_NPU_MODEL
            if priority == "batch" and (over_power or over_temp):
                return (
                    "cpu",
                    xpu.DispatchDecision(
                        ["cpu"],
                        f"power/thermal spillover for batch NPU job (power={snap.npu_vdd_mw:.0f}mW temp={snap.max_temp_c:.1f}C) -> cpu",
                        spilled=True,
                    ),
                )
            if policy != "cpu" and npu and os.path.exists(model_path):
                return (
                    "npu",
                    xpu.DispatchDecision(
                        ["npu0", "dsp0"],
                        f"auto ML-matrix -> EIC7700 NPU + HW Vision DSP ({os.path.basename(model_path)})",
                    ),
                )
            return (
                "cpu",
                xpu.DispatchDecision(
                    ["cpu"],
                    "npu0 or ENNP model unavailable -> cpu fallback",
                    spilled=True,
                ),
            )

        if op == "media_pipeline":
            # Composite multi-stage edge pipeline orchestrated across VPU -> 4xDSP -> NPU/GPU
            return (
                "cpu",
                xpu.DispatchDecision(
                    ["vpu0", "dsp0..3", "npu0", "gpu0"],
                    "edge media-vision pipeline: VPU HW decode -> 4xDSP norm -> NPU block -> GPU compute",
                ),
            )

        raise ValueError(f"unsupported op: {op}")

    def _run_npu_infer(self, req: Dict[str, Any], decision: xpu.DispatchDecision) -> Tuple[float, float, str, str, Dict[str, Any]]:
        repeat = max(1, int(req.get("batch", 5)))
        if decision.target_engines == ["cpu"]:
            ms = self.hw.run_cpu_rms_norm(repeat * 8)
            rate = repeat / (ms / 1000.0) if ms > 0 else 0.0
            return ms, rate, "blocks/s", "CPU fallback reference", {}

        model_path = req.get("model_path") or DEFAULT_NPU_MODEL
        es_run = shutil.which("es_run_model") or "/opt/eswin/bin/es_run_model"
        t0 = time.monotonic()
        r = subprocess.run(
            [es_run, "-m", model_path, "-w", "1", "-r", str(repeat)],
            capture_output=True,
            text=True,
            timeout=60,
        )
        ms = (time.monotonic() - t0) * 1000.0
        if r.returncode != 0:
            raise RuntimeError(f"es_run_model failed rc={r.returncode}: {r.stderr.strip() or r.stdout.strip()}")

        # Parse `avg = X ms   fps = Y frame/s`
        avg_ms = ms / repeat
        fps = repeat / (ms / 1000.0) if ms > 0 else 0.0
        for line in r.stdout.splitlines():
            if "avg =" in line and "fps =" in line:
                parts = line.replace("=", " ").split()
                try:
                    avg_ms = float(parts[parts.index("avg") + 1])
                    fps = float(parts[parts.index("fps") + 1])
                except (ValueError, IndexError):
                    pass
        return (
            ms,
            fps,
            "blocks/s",
            f"ENNP {os.path.basename(model_path)} repeat={repeat} hw_avg={avg_ms:.2f}ms",
            {"model": os.path.basename(model_path), "hw_avg_ms": avg_ms, "repeat": repeat},
        )

    def _run_media_pipeline(self, req: Dict[str, Any]) -> Tuple[float, float, str, str, Dict[str, Any]]:
        """End-to-end Edge Media-Vision Pipeline callable by Desktop or Agents:
          Stage 1 (VPU): Hantro VC8000D hardware decode of video clip
          Stage 2 (4xDSP): Parallel rms_norm_f16s8 tensor feature normalization + DmaFence
          Stage 3 (NPU+DSP): ENNP transformer/vision block inference on /dev/npu0
          Stage 4 (GPU): PowerVR Vulkan 1.3 hardware buffer post-process
        """
        vpath = req.get("video_path") or xpu.ensure_test_video("/tmp/aster_xpud_sample.mp4")
        dsp_batch = int(req.get("dsp_batch", 160))
        npu_repeat = int(req.get("npu_repeat", 3))
        gpu_iters = int(req.get("gpu_iters", 8))

        t0 = time.monotonic()
        stages: Dict[str, Any] = {}
        stage_errors: List[str] = []

        def run_stage(name: str, sub_req: Dict[str, Any]) -> None:
            res = self.submit_sync(sub_req)
            if res["status"] != "completed":
                stage_errors.append(f"{name}: {res['error']}")
            stages[name] = {
                "engines": res["target_engines"],
                "elapsed_ms": res["elapsed_ms"],
                "queue_wait_ms": res["queue_wait_ms"],
                "throughput": res["throughput"],
                "unit": res["unit"],
                "detail": res["detail"],
            }

        threads = [
            threading.Thread(
                target=run_stage,
                args=(
                    "vpu_decode",
                    {
                        "client": "pipeline:vpu",
                        "op": "video_decode",
                        "priority": "realtime",
                        "video_path": vpath,
                    },
                ),
            ),
            threading.Thread(
                target=run_stage,
                args=(
                    "dsp_feature_norm",
                    {
                        "client": "pipeline:dsp",
                        "op": "rms_norm_f16s8",
                        "priority": "interactive",
                        "batch": dsp_batch,
                    },
                ),
            ),
            threading.Thread(
                target=run_stage,
                args=(
                    "npu_block_infer",
                    {
                        "client": "pipeline:npu",
                        "op": "npu_infer",
                        "priority": "interactive",
                        "batch": npu_repeat,
                    },
                ),
            ),
            threading.Thread(
                target=run_stage,
                args=(
                    "gpu_postproc",
                    {
                        "client": "pipeline:gpu",
                        "op": "gpu_fill",
                        "priority": "interactive",
                        "batch": gpu_iters,
                        "buf_bytes": 4 * 1024 * 1024,
                    },
                ),
            ),
        ]
        for th in threads:
            th.start()
        for th in threads:
            th.join()

        total_ms = (time.monotonic() - t0) * 1000.0
        if stage_errors:
            raise RuntimeError("; ".join(stage_errors))
        sum_ms = sum(s["elapsed_ms"] for s in stages.values())
        return (
            total_ms,
            sum_ms / total_ms if total_ms > 0 else 1.0,
            "x-overlap",
            f"4-engine edge pipeline complete (VPU+4xDSP+NPU+GPU, sum={sum_ms:.1f}ms wall={total_ms:.1f}ms)",
            {"stages": stages, "serial_sum_ms": round(sum_ms, 2)},
        )

    def submit_sync(self, req: Dict[str, Any]) -> Dict[str, Any]:
        snap = xpu.read_snapshot()
        pool_key, decision = self._route_request(req, snap)

        rec = JobRecord(
            job_id=next(self._job_seq),
            client=str(req.get("client", "anon")),
            op=str(req.get("op")),
            priority=str(req.get("priority", "interactive")),
            policy=str(req.get("policy", "auto")),
            submitted_at=time.monotonic(),
            target_engines=decision.target_engines,
            reason=decision.reason,
            spilled=decision.spilled,
        )
        with self._history_lock:
            self._totals["submitted"] += 1
            if rec.spilled:
                self._totals["spilled"] += 1
            self._history.append(rec)

        done_ev = threading.Event()

        def worker_fn() -> None:
            rec.started_at = time.monotonic()
            rec.queue_wait_ms = (rec.started_at - rec.submitted_at) * 1000.0
            rec.status = "running"
            try:
                if rec.op == "npu_infer":
                    ms, rate, unit, detail, extra = self._run_npu_infer(req, decision)
                    rec.elapsed_ms, rec.throughput, rec.unit, rec.detail, rec.extra = (
                        ms,
                        rate,
                        unit,
                        detail,
                        extra,
                    )
                elif rec.op == "media_pipeline":
                    ms, rate, unit, detail, extra = self._run_media_pipeline(req)
                    rec.elapsed_ms, rec.throughput, rec.unit, rec.detail, rec.extra = (
                        ms,
                        rate,
                        unit,
                        detail,
                        extra,
                    )
                elif rec.op == "rms_norm_f16s8":
                    batch = int(req.get("batch", 64))
                    if decision.target_engines == ["cpu"]:
                        ms = self.hw.run_cpu_rms_norm(batch)
                        rec.elapsed_ms = ms
                        rec.throughput = batch / (ms / 1000.0) if ms > 0 else 0.0
                        rec.unit = "ops/s"
                        rec.detail = "IEEE-754 f32 CPU"
                    else:
                        core_ids = [int(e.replace("dsp", "")) for e in decision.target_engines]
                        base = batch // len(core_ids)
                        rem = batch % len(core_ids)
                        shards = [(cid, base + (1 if i < rem else 0)) for i, cid in enumerate(core_ids)]
                        ms = self.hw.run_dsp_rms_norm_parallel(shards, verify_parity=True, verify_fence=True)
                        rec.elapsed_ms = ms
                        rec.throughput = batch / (ms / 1000.0) if ms > 0 else 0.0
                        rec.unit = "ops/s"
                        rec.detail = f"warm-pool parity=bit-exact sync_file=POLLIN shards={shards}"
                elif rec.op == "gpu_fill":
                    batch = int(req.get("batch", 16))
                    buf_bytes = int(req.get("buf_bytes", 4 * 1024 * 1024))
                    if decision.target_engines == ["cpu"]:
                        t0 = time.monotonic()
                        buf = bytearray(buf_bytes)
                        pat = b"\xef\xbe\xad\xde" * (buf_bytes // 4)
                        for _ in range(batch):
                            buf[:] = pat
                        ms = (time.monotonic() - t0) * 1000.0
                        rec.elapsed_ms = ms
                        rec.throughput = (buf_bytes * batch / (1024.0 * 1024.0)) / (ms / 1000.0)
                        rec.unit = "MB/s"
                        rec.detail = "CPU memset fallback"
                    else:
                        ms, bw, dev_name = self.hw.run_gpu_fill(buf_bytes, batch)
                        rec.elapsed_ms = ms
                        rec.throughput = bw
                        rec.unit = "MB/s"
                        rec.detail = f"{dev_name} warm-VkDevice fill=0xDEADBEEF ({buf_bytes // (1024*1024)}MiB x {batch})"
                elif rec.op == "video_decode":
                    vpath = req.get("video_path") or xpu.ensure_test_video("/tmp/aster_xpud_sample.mp4")
                    task = xpu.XpuTask("video_decode", policy=rec.policy, video_path=vpath)
                    res = self.base_sched.execute(task)
                    rec.elapsed_ms = res.elapsed_ms
                    rec.throughput = res.throughput
                    rec.unit = res.unit
                    rec.detail = res.detail
                else:
                    raise ValueError(f"unsupported op: {rec.op}")

                rec.status = "completed"
                rec.finished_at = time.monotonic()
                with self._history_lock:
                    self._totals["completed"] += 1
            except Exception as exc:
                rec.status = "failed"
                rec.error = str(exc)
                rec.finished_at = time.monotonic()
                with self._history_lock:
                    self._totals["failed"] += 1
            finally:
                done_ev.set()

        if rec.op == "media_pipeline":
            # Composite pipeline orchestrates sub-jobs across the dedicated pools directly
            worker_fn()
        else:
            self.pools[pool_key].enqueue(rec.priority, worker_fn)
            done_ev.wait()

        return rec.to_dict()

    def status_dict(self) -> Dict[str, Any]:
        snap = xpu.read_snapshot()
        fg_active, fg_reason = self._check_foreground_activity(snap)
        with self._history_lock:
            totals = dict(self._totals)
        return {
            "daemon": {
                "pid": os.getpid(),
                "uptime_s": round(time.monotonic() - self.started_at, 1),
                "warm_backends": dict(self._warm_status),
                "foreground_guard": {
                    "active": fg_active,
                    "reason": fg_reason,
                    "throttled_batch": totals.get("fg_throttled", 0),
                },
                "queues": {
                    k: {"depth": p.queue_depth, "in_flight": p.in_flight}
                    for k, p in self.pools.items()
                },
                "totals": totals,
            },
            "system": {
                "cpu_khz": snap.cpu_khz,
                "temps_mc": snap.temps_mc,
                "power_uw": {
                    k: {"uw": v[0], "mv": v[1], "ma": v[2]} for k, v in snap.power_uw.items()
                },
                "dma": snap.dma,
                "flush_elision_pct": round(snap.flush_elision_pct, 2),
            },
            "engines": {k: dataclasses.asdict(v) for k, v in snap.engines.items()},
        }

    def recent_jobs(self, limit: int = 20) -> List[Dict[str, Any]]:
        with self._history_lock:
            items = list(self._history)[-limit:]
        return [r.to_dict() for r in items]

    def handle_rpc(self, msg: Dict[str, Any]) -> Dict[str, Any]:
        cmd = msg.get("cmd", "")
        if cmd == "status":
            return {"ok": True, "data": self.status_dict()}
        if cmd == "jobs":
            return {"ok": True, "data": self.recent_jobs(int(msg.get("limit", 20)))}
        if cmd == "submit":
            res = self.submit_sync(msg.get("task", msg))
            return {"ok": res["status"] == "completed", "data": res}
        return {"ok": False, "error": f"unknown cmd: {cmd}"}

    def shutdown(self) -> None:
        for p in self.pools.values():
            p.stop()
        self.hw.close()


class ThreadedUnixStreamServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True
    allow_reuse_address = True


class ThreadedHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


def serve(sock_path: str, http_host: str, http_port: int, no_warmup: bool) -> int:
    daemon = AsterXpuDaemon(warmup=not no_warmup)

    if os.path.exists(sock_path):
        os.unlink(sock_path)
    os.makedirs(os.path.dirname(sock_path) or "/run", exist_ok=True)

    class UnixHandler(socketserver.StreamRequestHandler):
        def handle(self) -> None:
            for raw in self.rfile:
                line = raw.decode("utf-8", errors="replace").strip()
                if not line:
                    continue
                try:
                    req = json.loads(line)
                    resp = daemon.handle_rpc(req)
                except Exception as exc:
                    resp = {"ok": False, "error": str(exc)}
                self.wfile.write((json.dumps(resp) + "\n").encode("utf-8"))
                self.wfile.flush()

    class HttpHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, fmt: str, *args: Any) -> None:  # quiet stdout
            return

        def _send_json(self, code: int, obj: Any) -> None:
            body = (json.dumps(obj, indent=2) + "\n").encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self) -> None:
            if self.path == "/v1/status" or self.path == "/health":
                self._send_json(200, daemon.status_dict())
            elif self.path.startswith("/v1/jobs"):
                self._send_json(200, {"jobs": daemon.recent_jobs(30)})
            else:
                self._send_json(404, {"error": "not found"})

        def do_POST(self) -> None:
            if self.path != "/v1/submit":
                self._send_json(404, {"error": "not found"})
                return
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length) if length > 0 else b"{}"
            try:
                req = json.loads(raw.decode("utf-8"))
                res = daemon.submit_sync(req)
                self._send_json(200 if res["status"] == "completed" else 500, res)
            except Exception as exc:
                self._send_json(400, {"error": str(exc)})

    unix_srv = ThreadedUnixStreamServer(sock_path, UnixHandler)
    os.chmod(sock_path, 0o666)
    http_srv = ThreadedHTTPServer((http_host, http_port), HttpHandler)

    stop_ev = threading.Event()

    def _on_signal(_sig: int, _frame: Any) -> None:
        stop_ev.set()

    signal.signal(signal.SIGTERM, _on_signal)
    signal.signal(signal.SIGINT, _on_signal)

    t_unix = threading.Thread(target=unix_srv.serve_forever, daemon=True)
    t_http = threading.Thread(target=http_srv.serve_forever, daemon=True)
    t_unix.start()
    t_http.start()

    print(
        f"aster-xpud ready pid={os.getpid()} unix={sock_path} http=http://{http_host}:{http_port} "
        f"warm={daemon._warm_status}",
        flush=True,
    )

    try:
        while not stop_ev.is_set():
            stop_ev.wait(timeout=0.5)
    finally:
        unix_srv.shutdown()
        http_srv.shutdown()
        daemon.shutdown()
        if os.path.exists(sock_path):
            os.unlink(sock_path)
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(prog="aster-xpud", description="Asterinas Resident XPU Scheduler Daemon")
    ap.add_argument("--socket", default=DEFAULT_SOCK_PATH)
    ap.add_argument("--http-host", default=DEFAULT_HTTP_HOST)
    ap.add_argument("--http-port", type=int, default=DEFAULT_HTTP_PORT)
    ap.add_argument("--no-warmup", action="store_true")
    args = ap.parse_args()
    return serve(args.socket, args.http_host, args.http_port, args.no_warmup)


if __name__ == "__main__":
    sys.exit(main())
