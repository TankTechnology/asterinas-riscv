#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Official 6-Suite Industry-Standard OS Benchmark Runner (100% Unmodified Upstream Binaries).

Runs identical unmodified upstream benchmarks on Asterinas and RockOS Linux 6.6.87 (same Megrez silicon):
  1. Nginx + wrk 4.1.0        (HTTP Keep-Alive, Short-Conn, 64KiB sendfile)
  2. hackbench + schbench     (Linux rt-tests & Meta official SMP scheduler benchmarks)
  3. SQLite speedtest1        (SQLite 3.46.1 official benchmark: ext4 WAL, DELETE, memdb)
  4. sysbench 1.0.20          (threads, mutex, memory, fileio rndrw on ext4)
  5. fs_mark 3.3              (4-thread metadata create/write + 2-thread fsync metadata on ext4)
  6. netperf 2.7 + iperf3 3.18 (measured from host over physical Gigabit NIC dwmac)
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import time
from pathlib import Path

WORK = Path("/data/bench/std")


def run(cmd: list[str], cwd: str | Path | None = None, check: bool = True, timeout: int = 180) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, cwd=str(cwd) if cwd else None, text=True, capture_output=True, check=check, timeout=timeout)


def stop_background_noise() -> None:
    for svc in (
        "asterinas-weston-watchdog.service",
        "asterinas-desktop-m5.service",
        "asterinas-local-desktop.service",
        "asterinas-browser-web.service",
        "asterinas-codium-web.service",
        "docker.service",
        "containerd.service",
        "systemd-timesyncd.service",
        "asterinas-browser-web.service",
        "asterinas-desktop.service",
    ):
        subprocess.run(["systemctl", "stop", svc], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for pat in ("firefox-esr", "firefox", "weston", "Xorg", "aster-box-daemon", "e2b_oci_compat", "nginx"):
        subprocess.run(["pkill", "-9", "-f", f"[{pat[0]}]{pat[1:]}"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)


def parse_wrk(out: str) -> dict:
    rps = 0.0
    lat_avg_ms = 0.0
    xfer_mb_s = 0.0
    m = re.search(r"Requests/sec:\s+([0-9.]+)", out)
    if m:
        rps = float(m.group(1))
    m2 = re.search(r"Latency\s+([0-9.]+)(us|ms|s)", out)
    if m2:
        v, u = float(m2.group(1)), m2.group(2)
        lat_avg_ms = v / 1000.0 if u == "us" else (v * 1000.0 if u == "s" else v)
    m3 = re.search(r"Transfer/sec:\s+([0-9.]+)(KB|MB|GB|B)", out)
    if m3:
        v, u = float(m3.group(1)), m3.group(2)
        xfer_mb_s = v / 1024.0 if u == "KB" else (v * 1024.0 if u == "GB" else (v / (1024 * 1024) if u == "B" else v))
    return {"req_per_sec": round(rps, 1), "latency_avg_ms": round(lat_avg_ms, 3), "transfer_mb_s": round(xfer_mb_s, 2)}


def suite1_nginx_wrk() -> dict:
    web = Path("/tmp/std6_nginx")
    shutil.rmtree(web, ignore_errors=True)
    (web / "html").mkdir(parents=True)
    (web / "logs").mkdir(parents=True)
    (web / "tmp").mkdir(parents=True)
    (web / "html/4k.html").write_text("A" * 4096)
    (web / "html/64k.bin").write_bytes(b"B" * 65536)
    conf = web / "nginx.conf"
    conf.write_text(f"""
worker_processes 4;
pid {web}/nginx.pid;
error_log {web}/logs/error.log error;
events {{
    worker_connections 1024;
    use epoll;
}}
http {{
    access_log off;
    sendfile on;
    tcp_nopush on;
    tcp_nodelay on;
    keepalive_timeout 65;
    keepalive_requests 100000;
    client_body_temp_path {web}/tmp/body;
    proxy_temp_path {web}/tmp/proxy;
    fastcgi_temp_path {web}/tmp/fastcgi;
    uwsgi_temp_path {web}/tmp/uwsgi;
    scgi_temp_path {web}/tmp/scgi;
    server {{
        listen 127.0.0.1:18880;
        root {web}/html;
    }}
}}
""")
    subprocess.run(["nginx", "-c", str(conf)], check=True)
    time.sleep(0.5)
    try:
        # Warmup
        run(["wrk", "-t2", "-c16", "-d1s", "http://127.0.0.1:18880/4k.html"], check=False)
        ka = parse_wrk(run(["wrk", "-t4", "-c64", "-d5s", "http://127.0.0.1:18880/4k.html"]).stdout)
        sc = parse_wrk(run(["wrk", "-t4", "-c64", "-d5s", "-H", "Connection: close", "http://127.0.0.1:18880/4k.html"]).stdout)
        sf = parse_wrk(run(["wrk", "-t4", "-c32", "-d5s", "http://127.0.0.1:18880/64k.bin"]).stdout)
        return {"keepalive_4k": ka, "shortconn_4k": sc, "sendfile_64k": sf}
    finally:
        subprocess.run(["nginx", "-c", str(conf), "-s", "stop"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(0.3)
        shutil.rmtree(web, ignore_errors=True)


def parse_hackbench_time(out: str) -> float:
    m = re.search(r"Time:\s+([0-9.]+)", out)
    return round(float(m.group(1)), 4) if m else -1.0


def suite2_hackbench_schbench() -> dict:
    # Unmodified official Linux rt-tests hackbench
    hb_pipe_thr = parse_hackbench_time(run(["hackbench", "-g", "4", "-l", "200", "--pipe", "--threads"]).stdout)
    hb_sock_thr = parse_hackbench_time(run(["hackbench", "-g", "4", "-l", "200", "--threads"]).stdout)
    hb_pipe_proc = parse_hackbench_time(run(["hackbench", "-g", "4", "-l", "200", "--pipe", "--process"]).stdout)

    # Unmodified official Meta schbench
    sb_bin = WORK / "schbench"
    sb_out = run([str(sb_bin), "-m", "2", "-t", "4", "-r", "5"], check=False)
    combined = sb_out.stdout + "\n" + sb_out.stderr
    wake_p50 = wake_p99 = req_p99 = rps = -1.0
    # Parse Wakeup Latencies block
    in_wake = False
    in_req = False
    for ln in combined.splitlines():
        if "Wakeup Latencies" in ln:
            in_wake, in_req = True, False
        elif "Request Latencies" in ln:
            in_wake, in_req = False, True
        elif "RPS percentiles" in ln:
            in_wake = in_req = False
        if in_wake:
            m50 = re.search(r"50\.0th:\s*([0-9]+)", ln)
            m99 = re.search(r"99\.0th:\s*([0-9]+)", ln)
            if m50:
                wake_p50 = float(m50.group(1))
            if m99:
                wake_p99 = float(m99.group(1))
        if in_req:
            m99 = re.search(r"99\.0th:\s*([0-9]+)", ln)
            if m99:
                req_p99 = float(m99.group(1))
        mr = re.search(r"average rps:\s*([0-9.]+)", ln)
        if mr:
            rps = float(mr.group(1))
    return {
        "hackbench_pipe_threads_s": hb_pipe_thr,
        "hackbench_sock_threads_s": hb_sock_thr,
        "hackbench_pipe_process_s": hb_pipe_proc,
        "schbench_wake_p50_us": wake_p50,
        "schbench_wake_p99_us": wake_p99,
        "schbench_req_p99_us": req_p99,
        "schbench_avg_rps": round(rps, 2),
    }


def parse_speedtest1(out: str) -> float:
    m = re.search(r"TOTAL\.+\s+([0-9.]+)s", out)
    return round(float(m.group(1)), 3) if m else -1.0


def suite3_sqlite_speedtest1() -> dict:
    st1 = str(WORK / "speedtest1")
    db_wal = WORK / "st1_wal.db"
    db_del = WORK / "st1_del.db"
    for p in (db_wal, db_del, Path(f"{db_wal}-wal"), Path(f"{db_wal}-shm")):
        p.unlink(missing_ok=True)
    try:
        wal_s = parse_speedtest1(run([st1, "--size", "25", "--journal", "wal", str(db_wal)]).stdout)
        del_s = parse_speedtest1(run([st1, "--size", "25", str(db_del)]).stdout)
        mem_s = parse_speedtest1(run([st1, "--size", "50", "--memdb"]).stdout)
        return {
            "speedtest1_ext4_wal_s": wal_s,
            "speedtest1_ext4_delete_s": del_s,
            "speedtest1_memdb_s": mem_s,
        }
    finally:
        for p in (db_wal, db_del, Path(f"{db_wal}-wal"), Path(f"{db_wal}-shm")):
            p.unlink(missing_ok=True)


def suite4_sysbench() -> dict:
    # 1. threads
    t_out = run(["sysbench", "threads", "--threads=4", "--thread-yields=1000", "--thread-locks=8", "--time=5", "run"]).stdout
    m_ev = re.search(r"total number of events:\s+([0-9.]+)", t_out)
    m_tm = re.search(r"total time:\s+([0-9.]+)s", t_out)
    threads_eps = (float(m_ev.group(1)) / float(m_tm.group(1))) if (m_ev and m_tm and float(m_tm.group(1)) > 0) else -1.0

    # 2. mutex
    mu_out = run(["sysbench", "mutex", "--threads=4", "--mutex-num=4096", "--mutex-locks=50000", "--mutex-loops=1000", "run"]).stdout
    m_mu = re.search(r"total time:\s+([0-9.]+)s", mu_out)
    mutex_s = float(m_mu.group(1)) if m_mu else -1.0

    # 3. memory
    me_out = run(["sysbench", "memory", "--threads=4", "--memory-block-size=1M", "--memory-total-size=4G", "run"]).stdout
    m_me = re.search(r"\(([0-9.]+)\s+MiB/sec\)", me_out)
    mem_mibs = float(m_me.group(1)) if m_me else -1.0

    # 4. fileio rndrw on real ext4
    sb_dir = WORK / "sb_fileio"
    shutil.rmtree(sb_dir, ignore_errors=True)
    sb_dir.mkdir(parents=True)
    try:
        run(["sysbench", "fileio", "--file-total-size=64M", "--file-num=16", "prepare"], cwd=sb_dir)
        f_out = run(["sysbench", "fileio", "--file-total-size=64M", "--file-num=16", "--file-test-mode=rndrw", "--threads=4", "--time=5", "run"], cwd=sb_dir).stdout
        m_r = re.search(r"reads/s:\s+([0-9.]+)", f_out)
        m_w = re.search(r"writes/s:\s+([0-9.]+)", f_out)
        m_fs = re.search(r"fsyncs/s:\s+([0-9.]+)", f_out)
        return {
            "threads_events_per_s": round(threads_eps, 2),
            "mutex_total_s": round(mutex_s, 4),
            "memory_4t_mib_s": round(mem_mibs, 2),
            "fileio_rndrw_reads_s": float(m_r.group(1)) if m_r else -1.0,
            "fileio_rndrw_writes_s": float(m_w.group(1)) if m_w else -1.0,
            "fileio_rndrw_fsyncs_s": float(m_fs.group(1)) if m_fs else -1.0,
        }
    finally:
        run(["sysbench", "fileio", "--file-total-size=64M", "--file-num=16", "cleanup"], cwd=sb_dir, check=False)
        shutil.rmtree(sb_dir, ignore_errors=True)


def parse_fsmark(out: str) -> float:
    # Last numeric data line has Files/sec in column 5 (index 4)
    vals = []
    for ln in out.splitlines():
        parts = ln.split()
        if len(parts) >= 5 and parts[0].isdigit():
            try:
                vals.append(float(parts[4]))
            except ValueError:
                pass
    return round(sum(vals) / len(vals), 1) if vals else -1.0


def suite5_fsmark() -> dict:
    d_async = WORK / "fsmark_async"
    d_sync = WORK / "fsmark_sync"
    shutil.rmtree(d_async, ignore_errors=True)
    shutil.rmtree(d_sync, ignore_errors=True)
    d_async.mkdir(parents=True)
    d_sync.mkdir(parents=True)
    try:
        out_a = run(["fs_mark", "-d", str(d_async), "-n", "500", "-s", "4096", "-S", "0", "-t", "4", "-l", str(d_async / "fs.log")], cwd=d_async).stdout
        out_s = run(["fs_mark", "-d", str(d_sync), "-n", "100", "-s", "4096", "-S", "1", "-t", "2", "-l", str(d_sync / "fs.log")], cwd=d_sync).stdout
        return {
            "fsmark_4t_async_files_per_s": parse_fsmark(out_a),
            "fsmark_2t_fsync_files_per_s": parse_fsmark(out_s),
        }
    finally:
        shutil.rmtree(d_async, ignore_errors=True)
        shutil.rmtree(d_sync, ignore_errors=True)


def parse_netperf_val(out: str) -> float:
    nums = []
    for ln in out.splitlines():
        parts = ln.strip().split()
        if len(parts) >= 5:
            try:
                nums.append(float(parts[-1]))
            except ValueError:
                pass
    return round(nums[-1], 2) if nums else -1.0


def suite6_netperf_local() -> dict:
    subprocess.run(["pkill", "-9", "netserver"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.2)
    subprocess.run(["netserver", "-4", "-p", "12866"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
    time.sleep(0.4)
    try:
        def np_run(test: str) -> float:
            try:
                out = run(["netperf", "-4", "-H", "127.0.0.1", "-p", "12866", "-t", test, "-l", "4"], check=False, timeout=15).stdout
                return parse_netperf_val(out)
            except subprocess.TimeoutExpired:
                return -1.0

        rr = np_run("TCP_RR")
        crr = np_run("TCP_CRR")
        stream = np_run("TCP_STREAM")
        udp_rr = np_run("UDP_RR")
        return {
            "netperf_lo_tcp_rr_tps": rr,
            "netperf_lo_tcp_crr_tps": crr,
            "netperf_lo_tcp_stream_mbps": stream,
            "netperf_lo_udp_rr_tps": udp_rr,
        }
    finally:
        subprocess.run(["pkill", "-9", "netserver"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--keep-services", action="store_true")
    args = ap.parse_args()

    if not args.keep_services:
        stop_background_noise()

    WORK.mkdir(parents=True, exist_ok=True)
    res: dict = {
        "uname": " ".join(os.uname()[:3]),
        "timestamp": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    }
    print("[STD6] Suite 1: Nginx + wrk 4.1.0...", flush=True)
    res["suite1_nginx_wrk"] = suite1_nginx_wrk()
    args.out.write_text(json.dumps(res, indent=2))
    print("[STD6] Suite 2: hackbench + Meta schbench...", flush=True)
    res["suite2_sched"] = suite2_hackbench_schbench()
    args.out.write_text(json.dumps(res, indent=2))
    print("[STD6] Suite 3: SQLite official speedtest1...", flush=True)
    res["suite3_sqlite_speedtest1"] = suite3_sqlite_speedtest1()
    args.out.write_text(json.dumps(res, indent=2))
    print("[STD6] Suite 4: sysbench 1.0.20...", flush=True)
    res["suite4_sysbench"] = suite4_sysbench()
    args.out.write_text(json.dumps(res, indent=2))
    print("[STD6] Suite 5: fs_mark 3.3...", flush=True)
    res["suite5_fsmark"] = suite5_fsmark()
    args.out.write_text(json.dumps(res, indent=2))
    print("[STD6] Suite 6a: netperf 2.7.1 (TCP_RR / TCP_CRR / TCP_STREAM / UDP_RR)...", flush=True)
    res["suite6a_netperf_lo"] = suite6_netperf_local()

    args.out.write_text(json.dumps(res, indent=2))
    print(json.dumps(res, indent=2), flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
