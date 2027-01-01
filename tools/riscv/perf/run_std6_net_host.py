#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Host-side Suite 6 Physical Gigabit NIC (`dwmac`) Official Benchmark Runner.

Runs unmodified official `netperf 2.7.1` (TCP_RR, TCP_CRR, TCP_STREAM) and `iperf3 3.18`
(RX & TX) over the real Gigabit Ethernet link between this host and Megrez (58.206.232.20).
Assumes `netserver` and `iperf3 -s` are already listening on the target IP.
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys


def run_netbench(args: list[str], timeout: int = 30) -> str:
    cp = subprocess.run(
        ["docker", "run", "--rm", "--network=host", "asterinas-host-netbench", *args],
        text=True, capture_output=True, timeout=timeout, check=False,
    )
    if cp.returncode != 0:
        print(f"WARN cmd={args} rc={cp.returncode} err={cp.stderr.strip()}", file=sys.stderr)
    return cp.stdout


def parse_netperf_last_num(out: str) -> float:
    nums = []
    for ln in out.splitlines():
        parts = ln.strip().split()
        if len(parts) >= 5:
            try:
                nums.append(float(parts[-1]))
            except ValueError:
                pass
    return round(nums[-1], 2) if nums else -1.0


def parse_iperf3_mbps(out: str, role: str = "receiver") -> float:
    for ln in reversed(out.splitlines()):
        if role in ln:
            m = re.search(r"([0-9.]+)\s+Mbits/sec", ln)
            if m:
                return round(float(m.group(1)), 2)
    return -1.0


def measure_physical_nic(target: str) -> dict:
    rr_out = run_netbench(["netperf", "-H", target, "-t", "TCP_RR", "-l", "5"])
    crr_out = run_netbench(["netperf", "-H", target, "-t", "TCP_CRR", "-l", "5"])
    stream_out = run_netbench(["netperf", "-H", target, "-t", "TCP_STREAM", "-l", "5"])
    ip_rx = run_netbench(["iperf3", "-c", target, "-t", "5", "-f", "m"])
    ip_tx = run_netbench(["iperf3", "-c", target, "-t", "5", "-R", "-f", "m"])
    return {
        "netperf_tcp_rr_tps": parse_netperf_last_num(rr_out),
        "netperf_tcp_crr_tps": parse_netperf_last_num(crr_out),
        "netperf_tcp_stream_mbps": parse_netperf_last_num(stream_out),
        "iperf3_host_to_board_rx_mbps": parse_iperf3_mbps(ip_rx, "receiver"),
        "iperf3_board_to_host_tx_mbps": parse_iperf3_mbps(ip_tx, "sender"),
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--target", default="58.206.232.20")
    ap.add_argument("--out", default="")
    args = ap.parse_args()
    res = measure_physical_nic(args.target)
    txt = json.dumps(res, indent=2)
    if args.out:
        open(args.out, "w").write(txt + "\n")
    print(txt)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
