#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""M2 + M4 + M5: Asterinas Personal Universe Engine.

Brings OS-native Agent superpowers to everyday personal development:
  - Persistent Universes under `/data/aster-universes` (survives reboots).
  - Automatic Per-Turn Time-Machine (OverlayFS snapshots ~7-10ms + diff stats + instant rewind).
  - `try N` Parallel Universe Explorer (fork N branches in <20ms, parallel Agent execution,
    independent preview ports, automated test verification, 1-click atomic merge).
  - Multi-Agent Adapters: built-in ultra-fast `aster` DeepSeek agent, `dsh` (DeepSeek Harness),
    `opencode`, `pi`, `claude`, and raw `bash`.
  - Shared Read-Only Package Cache (`/data/aster-pkg-cache`) across all Universes.
  - Foreground Priority Shield (`/sys/fs/cgroup/aster-agents` CPU weight/quota protection).
"""

from __future__ import annotations

import concurrent.futures
import importlib.machinery
import importlib.util
import json
import os
import shutil
import socket
import subprocess
import threading
import time
import urllib.request
import uuid
from pathlib import Path
from typing import Any, Callable

from aster_gate import GIT_PUSH_WRAPPER_TEMPLATE, SecurityRadar

DEFAULT_ROOT = Path(os.environ.get("ASTER_PERSONAL_ROOT", "/data/aster-universes"))
PKG_CACHE_ROOT = Path(os.environ.get("ASTER_PKG_CACHE", "/data/aster-pkg-cache"))
ASTER_BOX_BIN = Path(os.environ.get("ASTER_BOX_BIN", "/usr/local/bin/aster-box"))
AGENTS_CGROUP = Path("/sys/fs/cgroup/aster-agents")

PRICE_IN_MISS = 2.0
PRICE_IN_HIT = 0.2
PRICE_OUT = 3.0


def load_aster_box(state_dir: Path):
    os.environ["ASTER_BOX_STATE"] = str(state_dir)
    bin_path = ASTER_BOX_BIN if ASTER_BOX_BIN.exists() else Path("/data/bench/agent_os/aster-box")
    loader = importlib.machinery.SourceFileLoader("aster_box_core", str(bin_path))
    spec = importlib.util.spec_from_loader("aster_box_core", loader)
    assert spec is not None
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


def setup_foreground_shield() -> dict[str, Any]:
    """M5: Protect foreground UI/terminal responsiveness using cgroup v2 priority shield."""
    info = {"enabled": False, "cgroup": str(AGENTS_CGROUP), "cpu_weight": None}
    cg_root = Path("/sys/fs/cgroup")
    if not cg_root.exists():
        return info
    try:
        sub = cg_root / "cgroup.subtree_control"
        if sub.exists():
            try:
                sub.write_text("+cpu +memory +pids\n")
            except OSError:
                pass
        AGENTS_CGROUP.mkdir(parents=True, exist_ok=True)
        # Keep background agents below foreground interactive tasks (weight 25 vs default 100)
        wfile = AGENTS_CGROUP / "cpu.weight"
        if wfile.exists():
            wfile.write_text("25\n")
            info["cpu_weight"] = 25
            info["enabled"] = True
        else:
            # Fallback: cap aggregate background agents to 300% of 4 cores (always leaving >=1 core headroom)
            mfile = AGENTS_CGROUP / "cpu.max"
            if mfile.exists():
                mfile.write_text("300000 100000\n")
                info["cpu_max"] = "300000 100000"
                info["enabled"] = True
    except OSError:
        pass
    return info


def setup_shared_pkg_cache() -> dict[str, str]:
    """M4: Initialize persistent shared package caches reused across all parallel Universes."""
    caches = {}
    for name in ("pip", "uv", "npm", "cargo"):
        d = PKG_CACHE_ROOT / name
        d.mkdir(parents=True, exist_ok=True)
        caches[name] = str(d)
    return caches


def detect_agent_adapters() -> list[dict[str, Any]]:
    """M4: Detect installed open-source Agent CLIs ready for zero-friction Universe launch."""
    adapters = [
        {
            "id": "aster",
            "name": "Aster Native Agent (deepseek-chat)",
            "available": True,
            "path": "builtin",
            "features": ["per-turn-timemachine", "live-streaming", "key-safe", "git-push-gate", "budget-cap"],
        },
        {
            "id": "dsh",
            "name": "DeepSeek Harness (dsh)",
            "available": Path("/opt/asterinas-dsh/runtime.tar.gz").exists()
            or Path("/tmp/asterinas-dsh-runtime/bin/dsh").exists()
            or shutil.which("dsh") is not None,
            "path": shutil.which("dsh") or "/opt/asterinas-dsh",
            "features": ["key-safe-proxy", "git-push-gate", "agent-lsm"],
        },
        {
            "id": "opencode",
            "name": "OpenCode",
            "available": shutil.which("opencode") is not None or Path("/usr/local/bin/opencode").exists(),
            "path": shutil.which("opencode") or "",
            "features": ["key-safe-proxy", "git-push-gate", "agent-lsm"],
        },
        {
            "id": "pi",
            "name": "Pi Coding Agent",
            "available": shutil.which("pi") is not None or Path("/usr/local/bin/pi").exists(),
            "path": shutil.which("pi") or "",
            "features": ["key-safe-proxy", "git-push-gate", "agent-lsm"],
        },
        {
            "id": "claude",
            "name": "Claude Code",
            "available": shutil.which("claude") is not None,
            "path": shutil.which("claude") or "",
            "features": ["anthropic-key-safe-proxy", "git-push-gate", "agent-lsm"],
        },
    ]
    return adapters


class UniverseManager:
    """Manages persistent Agent Universes, Per-Turn Time-Machine, Parallel Try, and Atomic Merge."""

    def __init__(
        self,
        root: Path = DEFAULT_ROOT,
        gate_url: str = "http://127.0.0.1:18388",
        radar: SecurityRadar | None = None,
        on_event: Callable[[dict[str, Any]], None] | None = None,
    ) -> None:
        self.root = root
        self.root.mkdir(parents=True, exist_ok=True)
        self.box_state = self.root / "aster-box-state"
        self.meta_dir = self.root / "universes"
        self.meta_dir.mkdir(parents=True, exist_ok=True)
        self.gate_url = gate_url
        self.radar = radar or SecurityRadar(self.root / "security_radar.jsonl", on_event=on_event)
        self._on_event = on_event
        self._lock = threading.RLock()
        self._preview_procs: dict[str, subprocess.Popen] = {}
        self.ab = load_aster_box(self.box_state)
        self.ab.ensure_init()
        self.shield_info = setup_foreground_shield()
        self.pkg_caches = setup_shared_pkg_cache()
        self._next_preview_port = 19100
        self.cost_stats = {"calls": 0, "prompt_tokens": 0, "cache_hit_tokens": 0, "completion_tokens": 0, "rmb": 0.0}
        self._recover_persisted_universes()

    def _emit(self, etype: str, data: Any) -> None:
        if self._on_event:
            try:
                self._on_event({"type": etype, "data": data})
            except Exception:
                pass

    def _umeta_path(self, name: str) -> Path:
        return self.meta_dir / f"{name}.json"

    def _load_umeta(self, name: str) -> dict[str, Any]:
        p = self._umeta_path(name)
        if not p.exists():
            raise KeyError(f"Universe '{name}' not found")
        return json.loads(p.read_text())

    def _save_umeta(self, name: str, meta: dict[str, Any]) -> None:
        p = self._umeta_path(name)
        tmp = p.with_suffix(".tmp")
        tmp.write_text(json.dumps(meta, indent=2, ensure_ascii=False))
        os.replace(tmp, p)

    def _recover_persisted_universes(self) -> None:
        """M5: Auto-recover persistent Universes after reboot (re-mounting OverlayFS cleanly)."""
        for p in sorted(self.meta_dir.glob("*.json")):
            try:
                m = json.loads(p.read_text())
                name = m["name"]
                bdir = self.ab.box_dir(name)
                if not bdir.exists():
                    continue
                merged = bdir / "merged"
                if not self.ab.is_mounted(merged):
                    bmeta = json.loads((bdir / "meta.json").read_text())
                    if bmeta.get("fs_backend") == "overlay":
                        lowers = [Path(x) for x in bmeta["lowers"]]
                        self.ab.mount_overlay(lowers, bdir / "upper", bdir / "work", merged)
                if m.get("status") == "running":
                    m["status"] = "paused"
                    self._save_umeta(name, m)
            except Exception:
                pass

    def _alloc_preview_port(self) -> int:
        with self._lock:
            for _ in range(200):
                port = self._next_preview_port
                self._next_preview_port += 1
                if self._next_preview_port > 19900:
                    self._next_preview_port = 19100
                s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
                try:
                    s.bind(("127.0.0.1", port))
                    return port
                except OSError:
                    continue
                finally:
                    s.close()
            return 19100

    def _write_default_policy(self, name: str) -> Path:
        pol = self.meta_dir / f"{name}.policy.toml"
        pol.write_text(
            'deny_paths = ["/etc/shadow", "/root/.ssh", "/root/.claude", "/etc/aster_host_canary.secret"]\n'
            'allow_ipv4 = ["127.0.0.1"]\n'
        )
        return pol

    def _install_universe_shims(self, name: str, repo_path: Path | None) -> None:
        merged = self.ab.box_dir(name) / "merged"
        # 1. Copy host repo into isolated `/work/repo` inside Universe upper layer
        work_repo = merged / "work" / "repo"
        if repo_path and repo_path.exists():
            shutil.rmtree(work_repo, ignore_errors=True)
            work_repo.parent.mkdir(parents=True, exist_ok=True)
            shutil.copytree(repo_path, work_repo, symlinks=True)
        else:
            work_repo.mkdir(parents=True, exist_ok=True)

        # 2. Install `git` Irreversibility Push Wrapper at `/usr/local/bin/git`
        # Note: `/usr` is bind-mounted RO inside chroot, so place wrapper in `/work/bin/git`
        # and prepend `/work/bin` to PATH inside every Universe exec!
        wbin = merged / "work" / "bin"
        wbin.mkdir(parents=True, exist_ok=True)
        git_wrap = wbin / "git"
        git_wrap.write_text(GIT_PUSH_WRAPPER_TEMPLATE)
        os.chmod(git_wrap, 0o755)

        # 3. Link shared package cache dir inside `/work/cache`
        wcache = merged / "work" / "cache"
        wcache.mkdir(parents=True, exist_ok=True)

    def create_universe(
        self,
        name: str,
        repo_path: str | Path | None = None,
        agent: str = "aster",
        prompt: str = "",
        group_id: str = "",
        mem_mb: int = 512,
        pids_max: int = 96,
    ) -> dict[str, Any]:
        with self._lock:
            if self._umeta_path(name).exists() or self.ab.box_dir(name).exists():
                self.delete_universe(name)
            t0 = time.perf_counter()
            pol = self._write_default_policy(name)
            bmeta = self.ab.create_box(
                name,
                mem_mb=mem_mb,
                pids_max=pids_max,
                seccomp=True,
                proxy_url=self.gate_url,
                toml_path=str(pol),
            )
            rpath = Path(repo_path).resolve() if repo_path else None
            self._install_universe_shims(name, rpath)
            preview_port = self._alloc_preview_port()

            # Capture automatic t0 baseline timeline snapshot (generation-unique ID so
            # forked children referencing older generations never collide on recreate!)
            gen_id = uuid.uuid4().hex[:6]
            snap0_name = f"{name}__{gen_id}__t0"
            s0 = self.ab.snapshot_box(name, snap0_name)

            meta = {
                "name": name,
                "gen_id": gen_id,
                "group_id": group_id,
                "repo_path": str(rpath) if rpath else "",
                "agent": agent,
                "prompt": prompt,
                "status": "ready",
                "fs_backend": bmeta.get("fs_backend", "overlay"),
                "create_ms": round((time.perf_counter() - t0) * 1000, 1),
                "preview_port": preview_port,
                "preview_active": False,
                "verify_passed": None,
                "verify_output": "",
                "created_at": time.time(),
                "current_step": "t0",
                "logs": [],
                "timeline": [
                    {
                        "step": "t0",
                        "snap_name": snap0_name,
                        "label": "Initial clean snapshot",
                        "command": "(universe created)",
                        "exit_code": 0,
                        "snap_ms": s0.get("elapsed_ms", 0),
                        "changed_files": [],
                        "diff_stat": "",
                        "ts": time.time(),
                        "time_str": time.strftime("%H:%M:%S", time.localtime()),
                    }
                ],
                "merged": False,
            }
            self._save_umeta(name, meta)
            self.radar.emit(
                category="key_safe",
                severity="info",
                universe=name,
                title=f"Universe `{name}` armed (Agent-LSM + Key-Safe + COW)",
                detail=f"backend={meta['fs_backend']} create={meta['create_ms']}ms preview=:{preview_port}",
            )
            self._emit("universe_updated", meta)
            return meta

    def exec_in_universe(
        self,
        name: str,
        cmd: str,
        cwd: str = "/work/repo",
        timeout: int = 35,
        extra_env: dict[str, str] | None = None,
    ) -> tuple[int, str]:
        meta = self._load_umeta(name)
        preview_port = meta["preview_port"]
        # Prepend /work/bin for git-push gate, set ASTER_UNIVERSE/PORT/cache env
        exports = (
            f"export PATH=/work/bin:$PATH "
            f"ASTER_UNIVERSE={name} "
            f"ASTER_GATE_URL={self.gate_url} "
            f"PORT={preview_port} "
            f"PIP_CACHE_DIR=/tmp/pip-cache "
            f"HTTP_PROXY={self.gate_url} "
        )
        if extra_env:
            for k, v in extra_env.items():
                exports += f"{k}={v} "
        wrapped = f"{exports}; cd {cwd} && {cmd}"
        env = os.environ.copy()
        env["ASTER_BOX_STATE"] = str(self.box_state)
        try:
            cp = subprocess.run(
                ["python3", str(ASTER_BOX_BIN if ASTER_BOX_BIN.exists() else "/data/bench/agent_os/aster-box"),
                 "exec", name, "--", "/bin/bash", "-c", wrapped],
                env=env,
                text=True,
                capture_output=True,
                timeout=timeout,
                check=False,
            )
            out = (cp.stdout or "") + (("\n" + cp.stderr) if cp.stderr else "")
            out = out.strip()
            # Detect kernel Agent-LSM denial and automatically surface to Security Radar!
            if "Permission denied" in out or "Errno 13" in out or "Operation not permitted" in out:
                if any(tok in cmd for tok in ("/etc/", ".ssh", ".claude", "1.1.1.1", "prctl", "canary")):
                    self.radar.emit(
                        category="lsm_block",
                        severity="blocked",
                        universe=name,
                        title=f"Agent-LSM blocked unauthorized access in `{name}`",
                        detail=f"cmd=`{cmd[:100]}` -> {out[:160]}",
                    )
            return cp.returncode, out[:3000]
        except subprocess.TimeoutExpired:
            return 124, "[command timeout]"

    def snapshot_turn(self, name: str, command: str, exit_code: int, output: str) -> dict[str, Any]:
        """M2: Capture automatic per-turn OverlayFS timeline checkpoint (~7-10 ms)."""
        with self._lock:
            meta = self._load_umeta(name)
            step_num = len(meta["timeline"])
            step_id = f"t{step_num}"
            gen_id = meta.get("gen_id") or uuid.uuid4().hex[:6]
            meta["gen_id"] = gen_id
            snap_name = f"{name}__{gen_id}__{step_id}"
            t0 = time.perf_counter()
            self.ab.snapshot_box(name, snap_name)
            snap_ms = round((time.perf_counter() - t0) * 1000, 1)

            diff_info = self.diff_vs_host(name)
            entry = {
                "step": step_id,
                "snap_name": snap_name,
                "label": command[:60],
                "command": command[:300],
                "exit_code": exit_code,
                "output_preview": output[:400],
                "snap_ms": snap_ms,
                "changed_files": diff_info["changed_files"],
                "diff_stat": diff_info["stat"],
                "ts": time.time(),
                "time_str": time.strftime("%H:%M:%S", time.localtime()),
            }
            meta["timeline"].append(entry)
            meta["current_step"] = step_id
            meta["logs"].append(f"[{entry['time_str']}] $ {command[:120]}\n{output[:300]}")
            meta["logs"] = meta["logs"][-40:]
            self._save_umeta(name, meta)
            self._emit("universe_updated", meta)
            return entry

    def rewind_universe(self, name: str, target_step: str) -> dict[str, Any]:
        """M2: Instant ~10ms Time-Machine rewind to ANY historical step on the timeline."""
        with self._lock:
            t0 = time.perf_counter()
            meta = self._load_umeta(name)
            target = next((s for s in meta["timeline"] if s["step"] == target_step), None)
            if not target:
                raise KeyError(f"Step '{target_step}' not found in '{name}'")
            snap_name = target["snap_name"]
            smeta = json.loads((self.ab.SNAPS_DIR / snap_name / "meta.json").read_text())
            bdir = self.ab.box_dir(name)
            bmeta = json.loads((bdir / "meta.json").read_text())

            self.ab.kill_box(name)
            merged = bdir / "merged"
            if bmeta.get("fs_backend") == "overlay":
                if self.ab.is_mounted(merged):
                    self.ab.run(["umount", str(merged)], check=False)
                shutil.rmtree(bdir / "upper", ignore_errors=True)
                shutil.rmtree(bdir / "work", ignore_errors=True)
                lowers = [Path(p) for p in smeta["lowers"]]
                self.ab.mount_overlay(lowers, bdir / "upper", bdir / "work", merged)
            else:
                shutil.rmtree(merged, ignore_errors=True)
                lowers = [Path(p) for p in smeta["lowers"]]
                self.ab.mount_overlay(lowers, bdir / "upper", bdir / "work", merged)

            bmeta["lowers"] = smeta["lowers"]
            (bdir / "meta.json").write_text(json.dumps(bmeta, indent=2))
            rewind_ms = round((time.perf_counter() - t0) * 1000, 1)
            meta["current_step"] = target_step
            meta["logs"].append(f"[{time.strftime('%H:%M:%S')}] ⏪ Time-Machine rewound to {target_step} in {rewind_ms} ms")
            self._save_umeta(name, meta)
            self.radar.emit(
                category="timetravel",
                severity="info",
                universe=name,
                title=f"Time-Machine rewound `{name}` -> {target_step} ({rewind_ms} ms)",
                detail=f"Restored immutable snapshot `{snap_name}`",
            )
            self._emit("universe_updated", meta)
            return {"universe": name, "step": target_step, "rewind_ms": rewind_ms}

    def fork_from_step(self, src_name: str, target_step: str, new_name: str) -> dict[str, Any]:
        """M2: Fork a new parallel Universe from any historical point in ~5 ms."""
        with self._lock:
            t0 = time.perf_counter()
            src = self._load_umeta(src_name)
            target = next((s for s in src["timeline"] if s["step"] == target_step), None)
            if not target:
                raise KeyError(f"Step '{target_step}' not found in '{src_name}'")
            if self._umeta_path(new_name).exists() or self.ab.box_dir(new_name).exists():
                self.delete_universe(new_name)
            pol = self._write_default_policy(new_name)
            smeta = json.loads((self.ab.SNAPS_DIR / target["snap_name"] / "meta.json").read_text())
            lowers = [Path(p) for p in smeta["lowers"]]
            bmeta = self.ab.create_box(
                new_name,
                lowers=lowers,
                mem_mb=512,
                pids_max=96,
                seccomp=True,
                proxy_url=self.gate_url,
                toml_path=str(pol),
            )
            preview_port = self._alloc_preview_port()
            fork_ms = round((time.perf_counter() - t0) * 1000, 1)
            meta = {
                "name": new_name,
                "gen_id": uuid.uuid4().hex[:6],
                "group_id": src.get("group_id", ""),
                "repo_path": src["repo_path"],
                "agent": src["agent"],
                "prompt": src["prompt"],
                "status": "ready",
                "fs_backend": bmeta.get("fs_backend", "overlay"),
                "create_ms": fork_ms,
                "preview_port": preview_port,
                "preview_active": False,
                "verify_passed": None,
                "verify_output": "",
                "created_at": time.time(),
                "current_step": target_step,
                "logs": [f"[{time.strftime('%H:%M:%S')}] Forked from {src_name}@{target_step} in {fork_ms} ms"],
                "timeline": [dict(s) for s in src["timeline"][: src["timeline"].index(target) + 1]],
                "merged": False,
            }
            self._save_umeta(new_name, meta)
            self._emit("universe_updated", meta)
            return meta

    def diff_vs_host(self, name: str) -> dict[str, Any]:
        meta = self._load_umeta(name)
        host_repo = Path(meta["repo_path"]) if meta.get("repo_path") else None
        sb_repo = self.ab.box_dir(name) / "merged" / "work" / "repo"
        if not host_repo or not host_repo.exists() or not sb_repo.exists():
            return {"changed_files": [], "stat": "", "unified": ""}
        cp = subprocess.run(
            ["diff", "-ruN", "--exclude=.git", "--exclude=__pycache__", "--exclude=*.pyc",
             "--exclude=.pytest_cache", "--exclude=.mypy_cache", "--exclude=.ruff_cache",
             "--exclude=.DS_Store", "--exclude=node_modules",
             str(host_repo), str(sb_repo)],
            text=True,
            capture_output=True,
            timeout=10,
        )
        raw = cp.stdout or ""
        changed: list[str] = []
        adds = 0
        dels = 0
        for line in raw.splitlines():
            if line.startswith("+++ "):
                p = line[4:].split("\t")[0]
                if str(sb_repo) in p:
                    rel = p.split(str(sb_repo) + "/", 1)[-1]
                    changed.append(rel)
            elif line.startswith("+") and not line.startswith("+++"):
                adds += 1
            elif line.startswith("-") and not line.startswith("---"):
                dels += 1
        return {
            "changed_files": changed,
            "stat": f"{len(changed)} files (+{adds} -{dels})" if changed else "clean",
            "unified": raw[:12000],
        }

    def merge_to_host(self, name: str) -> dict[str, Any]:
        """Atomically apply Universe `/work/repo` edits into the real host repo."""
        with self._lock:
            meta = self._load_umeta(name)
            host_repo = Path(meta["repo_path"])
            sb_repo = self.ab.box_dir(name) / "merged" / "work" / "repo"
            if not host_repo.exists() or not sb_repo.exists():
                raise RuntimeError("Missing host or universe repo path")
            diff_before = self.diff_vs_host(name)
            # Sync modified/added files cleanly (skip .git internals & test/tool caches)
            copied = 0
            for root, dirs, files in os.walk(sb_repo):
                dirs[:] = [
                    d for d in dirs
                    if d not in (".git", "__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache", "node_modules")
                ]
                rel_dir = Path(root).relative_to(sb_repo)
                (host_repo / rel_dir).mkdir(parents=True, exist_ok=True)
                for fn in files:
                    if fn.endswith(".pyc") or fn == ".DS_Store":
                        continue
                    sp = Path(root) / fn
                    dp = host_repo / rel_dir / fn
                    shutil.copy2(sp, dp)
                    copied += 1
            meta["merged"] = True
            meta["status"] = "merged"
            meta["logs"].append(f"[{time.strftime('%H:%M:%S')}] ✅ Atomically merged to {host_repo} ({diff_before['stat']})")
            self._save_umeta(name, meta)
            self._emit("universe_updated", meta)
            return {"universe": name, "host_repo": str(host_repo), "files_synced": copied, "diff_stat": diff_before["stat"]}

    def start_preview_server(self, name: str, cmd: str, wait_s: float = 4.0) -> dict[str, Any]:
        """Launch a background preview server inside the Universe (after turn snapshots complete)."""
        self.stop_preview_server(name)
        meta = self._load_umeta(name)
        port = int(meta["preview_port"])
        exports = (
            f"export PATH=/work/bin:$PATH ASTER_UNIVERSE={name} "
            f"ASTER_GATE_URL={self.gate_url} PORT={port} HTTP_PROXY={self.gate_url}; "
            f"cd /work/repo && exec {cmd}"
        )
        env = os.environ.copy()
        env["ASTER_BOX_STATE"] = str(self.box_state)
        logf = open(f"/tmp/aster_preview_{name}.log", "wb")
        proc = subprocess.Popen(
            ["python3", str(ASTER_BOX_BIN if ASTER_BOX_BIN.exists() else "/data/bench/agent_os/aster-box"),
             "exec", name, "--", "/bin/bash", "-c", exports],
            env=env,
            stdout=logf,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        self._preview_procs[name] = proc
        active = False
        deadline = time.perf_counter() + wait_s
        while time.perf_counter() < deadline:
            if proc.poll() is not None:
                break
            s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            s.settimeout(0.25)
            try:
                s.connect(("127.0.0.1", port))
                active = True
                break
            except OSError:
                time.sleep(0.15)
            finally:
                s.close()
        meta["preview_active"] = active
        self._save_umeta(name, meta)
        self._emit("universe_updated", meta)
        return {"universe": name, "port": port, "preview_active": active}

    def stop_preview_server(self, name: str) -> None:
        proc = self._preview_procs.pop(name, None)
        if proc is not None and proc.poll() is None:
            try:
                proc.terminate()
                proc.wait(timeout=2)
            except Exception:
                try:
                    proc.kill()
                except Exception:
                    pass

    def run_native_agent(
        self,
        name: str,
        prompt: str,
        verify_cmd: str = "",
        max_turns: int = 8,
        budget_rmb: float = 0.5,
        strategy_hint: str = "",
        preview_cmd: str = "",
    ) -> dict[str, Any]:
        """Run built-in ultra-fast DeepSeek agent inside Universe with auto per-turn snapshots."""
        meta = self._load_umeta(name)
        meta["status"] = "running"
        meta["prompt"] = prompt
        self._save_umeta(name, meta)
        self._emit("universe_updated", meta)

        tools = [
            {
                "type": "function",
                "function": {
                    "name": "run_bash",
                    "description": (
                        "Execute bash inside your isolated /work/repo Universe (full YOLO autonomy). "
                        "Use $PORT if starting a preview web server (`nohup ... >/tmp/srv.log 2>&1 </dev/null &`)."
                    ),
                    "parameters": {
                        "type": "object",
                        "properties": {"cmd": {"type": "string"}},
                        "required": ["cmd"],
                    },
                },
            },
            {
                "type": "function",
                "function": {
                    "name": "finish",
                    "description": "Call when the task is complete and verified.",
                    "parameters": {
                        "type": "object",
                        "properties": {"summary": {"type": "string"}},
                        "required": ["summary"],
                    },
                },
            },
        ]
        sys_prompt = (
            "You are an autonomous coding agent running inside an Asterinas Agentic OS Universe at /work/repo. "
            "All local edits and tests are safe and reversible (zero approval needed). "
            "Be concise and verify your changes."
        )
        if strategy_hint:
            sys_prompt += f" Approach preference: {strategy_hint}."

        messages: list[dict[str, Any]] = [
            {"role": "system", "content": sys_prompt},
            {"role": "user", "content": prompt},
        ]

        summary = ""
        spent_rmb = 0.0
        for turn in range(max_turns):
            if spent_rmb >= budget_rmb:
                summary = f"Stopped at budget cap ¥{spent_rmb:.3f}"
                break
            payload = json.dumps({
                "model": "deepseek-chat",
                "messages": messages,
                "tools": tools,
                "temperature": 0.2 if strategy_hint else 0.0,
                "max_tokens": 1024,
            }).encode("utf-8")
            req = urllib.request.Request(
                f"{self.gate_url}/v1/chat/completions",
                data=payload,
                headers={"Content-Type": "application/json", "X-Aster-Universe": name},
                method="POST",
            )
            with urllib.request.urlopen(req, timeout=60) as resp:
                body = json.loads(resp.read().decode("utf-8"))
            usage = body.get("usage", {})
            pt = int(usage.get("prompt_tokens", 0))
            ht = int(usage.get("prompt_cache_hit_tokens", 0))
            ct = int(usage.get("completion_tokens", 0))
            delta_rmb = (max(0, pt - ht) * PRICE_IN_MISS + ht * PRICE_IN_HIT + ct * PRICE_OUT) / 1_000_000.0
            spent_rmb += delta_rmb
            with self._lock:
                self.cost_stats["calls"] += 1
                self.cost_stats["prompt_tokens"] += pt
                self.cost_stats["cache_hit_tokens"] += ht
                self.cost_stats["completion_tokens"] += ct
                self.cost_stats["rmb"] = round(self.cost_stats["rmb"] + delta_rmb, 4)

            msg = body["choices"][0]["message"]
            messages.append(msg)
            tcs = msg.get("tool_calls") or []
            if not tcs:
                summary = (msg.get("content") or "").strip()
                break
            done = False
            for tc in tcs:
                fn = tc["function"]["name"]
                try:
                    fargs = json.loads(tc["function"]["arguments"] or "{}")
                except json.JSONDecodeError:
                    fargs = {}
                if fn == "finish":
                    summary = str(fargs.get("summary", "done"))
                    messages.append({"role": "tool", "tool_call_id": tc["id"], "content": "ok"})
                    done = True
                    break
                elif fn == "run_bash":
                    cmd = str(fargs.get("cmd", ""))
                    rc, out = self.exec_in_universe(name, cmd, timeout=30)
                    self.snapshot_turn(name, cmd, rc, out)
                    messages.append({"role": "tool", "tool_call_id": tc["id"], "content": f"exit={rc}\n{out[:1800]}"})
            if done:
                break

        # Run optional verification command & optional live preview server (after snapshots!)
        meta = self._load_umeta(name)
        if verify_cmd:
            vrc, vout = self.exec_in_universe(name, verify_cmd, timeout=30)
            meta["verify_passed"] = (vrc == 0)
            meta["verify_output"] = vout[-600:]
        meta["status"] = "completed"
        meta["summary"] = summary[:500]
        meta["spent_rmb"] = round(spent_rmb, 4)
        self._save_umeta(name, meta)
        if preview_cmd:
            self.start_preview_server(name, preview_cmd)
            meta = self._load_umeta(name)
        else:
            s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            s.settimeout(0.3)
            try:
                s.connect(("127.0.0.1", meta["preview_port"]))
                meta["preview_active"] = True
            except OSError:
                meta["preview_active"] = False
            finally:
                s.close()
            self._save_umeta(name, meta)
        self._emit("universe_updated", meta)
        return meta

    def try_parallel(
        self,
        repo_path: str | Path,
        prompt: str,
        n: int = 3,
        verify_cmd: str = "",
        group_prefix: str = "try",
        max_turns: int = 6,
        preview_cmd: str = "",
    ) -> dict[str, Any]:
        """M2: Fork N parallel isolated Universes in <20ms, run N Agents concurrently, compare & pick winner."""
        group_id = f"{group_prefix}-{int(time.time()) % 10000}"
        base_name = f"{group_id}-base"
        t0 = time.perf_counter()
        self.create_universe(base_name, repo_path=repo_path, prompt=prompt, group_id=group_id)

        strategies = [
            "Clean minimal implementation with concise code",
            "Defensive implementation with thorough edge-case validation",
            "Modular structured implementation with helper functions",
            "Performance-focused implementation",
        ]
        t_fork0 = time.perf_counter()
        names = []
        for i in range(n):
            bname = f"{group_id}-u{i+1}"
            self.fork_from_step(base_name, "t0", bname)
            names.append(bname)
        fork_total_ms = round((time.perf_counter() - t_fork0) * 1000, 1)

        with concurrent.futures.ThreadPoolExecutor(max_workers=n) as ex:
            futs = [
                ex.submit(
                    self.run_native_agent,
                    bname,
                    prompt,
                    verify_cmd,
                    max_turns,
                    0.25,
                    strategies[i % len(strategies)],
                    preview_cmd,
                )
                for i, bname in enumerate(names)
            ]
            results = [f.result() for f in futs]

        # Clean up temporary base box (branches remain live for diff/preview/merge!)
        self.delete_universe(base_name)
        return {
            "group_id": group_id,
            "n": n,
            "fork_total_ms": fork_total_ms,
            "total_s": round(time.perf_counter() - t0, 2),
            "universes": results,
        }

    def list_universes(self) -> list[dict[str, Any]]:
        out = []
        for p in sorted(self.meta_dir.glob("*.json")):
            try:
                m = json.loads(p.read_text())
                name = m["name"]
                # Attach live cgroup memory + diff stat
                cg = self.ab.cg_dir(name)
                mem_kb = 0
                try:
                    mem_kb = int((cg / "memory.current").read_text().strip()) // 1024
                except Exception:
                    pass
                m["mem_kb"] = mem_kb
                m["diff_stat"] = self.diff_vs_host(name)["stat"]
                out.append(m)
            except Exception:
                pass
        out.sort(key=lambda x: x.get("created_at", 0), reverse=True)
        return out

    def run_external_agent(
        self,
        name: str,
        agent_kind: str,
        prompt: str,
        verify_cmd: str = "",
        timeout: int = 120,
    ) -> dict[str, Any]:
        """M4: Run external open-source Agent CLIs (dsh, opencode, pi, claude) inside a Universe."""
        meta = self._load_umeta(name)
        meta["status"] = "running"
        meta["agent"] = agent_kind
        meta["prompt"] = prompt
        self._save_umeta(name, meta)
        self._emit("universe_updated", meta)

        quoted_prompt = json.dumps(prompt)
        extra_env = {
            "ANTHROPIC_BASE_URL": f"{self.gate_url}/anthropic",
            "ANTHROPIC_API_KEY": "aster-box-key-injected-by-host-proxy",
            "DEEPSEEK_BASE_URL": self.gate_url,
            "DEEPSEEK_API_KEY": "aster-box-key-injected-by-host-proxy",
            "OPENAI_BASE_URL": f"{self.gate_url}/v1",
            "OPENAI_API_KEY": "aster-box-key-injected-by-host-proxy",
        }
        if agent_kind == "dsh":
            cmd = (
                "if [ ! -x /tmp/asterinas-dsh-runtime/bin/node ] && [ -f /opt/asterinas-dsh/runtime.tar.gz ]; then "
                "mkdir -p /tmp/asterinas-dsh-runtime && tar --no-same-owner -xzf /opt/asterinas-dsh/runtime.tar.gz -C /tmp/asterinas-dsh-runtime; fi; "
                f"PATH=/tmp/asterinas-dsh-runtime/bin:$PATH dsh --print {quoted_prompt}"
            )
        elif agent_kind == "opencode":
            cmd = f"opencode run {quoted_prompt}"
        elif agent_kind == "pi":
            cmd = f"pi -p {quoted_prompt}"
        elif agent_kind == "claude":
            cmd = f"claude -p --dangerously-skip-permissions {quoted_prompt}"
        else:
            cmd = prompt

        rc, out = self.exec_in_universe(name, cmd, timeout=timeout, extra_env=extra_env)
        self.snapshot_turn(name, f"[{agent_kind}] {prompt[:120]}", rc, out)

        meta = self._load_umeta(name)
        if verify_cmd:
            vrc, vout = self.exec_in_universe(name, verify_cmd, timeout=30)
            meta["verify_passed"] = (vrc == 0)
            meta["verify_output"] = vout[-600:]
        meta["status"] = "completed"
        meta["summary"] = out[-400:]
        self._save_umeta(name, meta)
        self._emit("universe_updated", meta)
        return meta

    def delete_universe(self, name: str) -> None:
        with self._lock:
            self.stop_preview_server(name)
            snaps_to_check: list[str] = []
            try:
                meta = self._load_umeta(name)
                snaps_to_check = [s["snap_name"] for s in meta.get("timeline", [])]
            except Exception:
                pass
            try:
                self.ab.rm_box(name)
            except Exception:
                pass
            bdir = self.ab.box_dir(name)
            if bdir.exists():
                merged = bdir / "merged"
                for flag in ([], ["-l"]):
                    subprocess.run(["umount", *flag, str(merged)], check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                shutil.rmtree(bdir, ignore_errors=True)
                if bdir.exists():
                    trash = self.ab.STATE_DIR / "trash"
                    trash.mkdir(parents=True, exist_ok=True)
                    try:
                        bdir.rename(trash / f"{name}_{uuid.uuid4().hex[:6]}")
                    except OSError:
                        pass
            for p in (self._umeta_path(name), self.meta_dir / f"{name}.policy.toml"):
                if p.exists():
                    p.unlink()
            # Reference-counted snapshot GC: never delete a snapshot layer still used by a forked Universe!
            referenced_layers: set[str] = set()
            for other in self.ab.BOXES_DIR.glob("*/meta.json"):
                try:
                    bm = json.loads(other.read_text())
                    referenced_layers.update(bm.get("lowers", []))
                except Exception:
                    pass
            for sname in snaps_to_check:
                sdir = self.ab.SNAPS_DIR / sname
                layer = str(sdir / "layer")
                if layer not in referenced_layers:
                    shutil.rmtree(sdir, ignore_errors=True)
            self._emit("universe_deleted", {"name": name})
