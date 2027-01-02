#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""M4 Self-Healing & Peripheral Recovery Verification Suite for Milk-V Megrez."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import time
import urllib.request


def wait_until(fn, timeout_s: float = 15.0, interval_s: float = 0.5) -> tuple[bool, float]:
    t0 = time.monotonic()
    while time.monotonic() - t0 < timeout_s:
        if fn():
            return True, round(time.monotonic() - t0, 2)
        time.sleep(interval_s)
    return False, round(time.monotonic() - t0, 2)


def http_ok(url: str) -> bool:
    try:
        with urllib.request.urlopen(url, timeout=2.0) as r:
            return r.status == 200
    except Exception:
        return False


def main() -> int:
    results = []

    # 1. aster-xpud crash -> automatic systemd recovery
    pid_before = subprocess.check_output(["pgrep", "-f", "aster_xpud.py"], text=True).strip().splitlines()[0]
    subprocess.run(["kill", "-9", pid_before], check=False)
    ok, dt = wait_until(lambda: http_ok("http://127.0.0.1:18770/v1/status"), timeout_s=15.0)
    pid_after = subprocess.check_output(["pgrep", "-f", "aster_xpud.py"], text=True).strip().splitlines()[0] if ok else ""
    results.append({"test": "aster_xpud_crash_recovery", "pass": ok and pid_after != pid_before, "recover_s": dt, "pid_before": pid_before, "pid_after": pid_after})

    # 2. megrez-control crash -> automatic systemd recovery
    cpid_before = subprocess.check_output(["pgrep", "-f", "megrez-control.py"], text=True).strip().splitlines()[0]
    subprocess.run(["kill", "-9", cpid_before], check=False)
    ok, dt = wait_until(lambda: http_ok("http://127.0.0.1:7701/api/state"), timeout_s=15.0)
    cpid_after = subprocess.check_output(["pgrep", "-f", "megrez-control.py"], text=True).strip().splitlines()[0] if ok else ""
    results.append({"test": "megrez_control_crash_recovery", "pass": ok and cpid_after != cpid_before, "recover_s": dt, "pid_before": cpid_before, "pid_after": cpid_after})

    # 3. fcitx5 crash -> weston-watchdog auto-recovery
    fpid_before = subprocess.check_output(["pgrep", "-x", "fcitx5"], text=True).strip().splitlines()[0]
    subprocess.run(["kill", "-9", fpid_before], check=False)
    def fcitx_alive() -> bool:
        r = subprocess.run(
            ["su", "-s", "/bin/sh", "asterinas", "-c", "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus fcitx5-remote --check"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        return r.returncode == 0
    ok, dt = wait_until(fcitx_alive, timeout_s=15.0)
    fpid_after = subprocess.check_output(["pgrep", "-x", "fcitx5"], text=True).strip().splitlines()[0] if ok else ""
    results.append({"test": "fcitx5_watchdog_recovery", "pass": ok and fpid_after != fpid_before, "recover_s": dt, "pid_before": fpid_before, "pid_after": fpid_after})

    # 4. Stale Firefox lock auto-cleanup when Firefox is stopped
    subprocess.run(["pkill", "-TERM", "-x", "firefox-esr"], check=False)
    time.sleep(0.5)
    lock_path = "/home/asterinas/.mozilla/asterinas-browser-web/.parentlock"
    open(lock_path, "w").close()
    ok, dt = wait_until(lambda: not os.path.exists(lock_path), timeout_s=12.0)
    results.append({"test": "stale_firefox_lock_cleanup", "pass": ok, "recover_s": dt})

    # 5. Input udev & ALSA peripheral reload
    r_udev = subprocess.run(["/usr/local/bin/asterinas-populate-input-udev.sh"], capture_output=True, text=True)
    r_a1 = subprocess.run(["/usr/local/bin/megrez-audio", "hdmi"], capture_output=True, text=True)
    r_a2 = subprocess.run(["/usr/local/bin/megrez-audio", "headphone"], capture_output=True, text=True)
    r_a3 = subprocess.run(["/usr/local/bin/megrez-audio", "both"], capture_output=True, text=True)
    r_at = subprocess.run(["/usr/local/bin/megrez-audio", "test"], capture_output=True, text=True)
    results.append({
        "test": "input_udev_and_audio_reload",
        "pass": all(r.returncode == 0 for r in (r_udev, r_a1, r_a2, r_a3, r_at)),
    })

    # 6. Network link & QoS state health
    r_ip = subprocess.run(["ip", "-4", "addr", "show", "eth0"], capture_output=True, text=True)
    r_qos = subprocess.run(["/usr/local/bin/megrez-qos", "apply"], capture_output=True, text=True)
    results.append({
        "test": "network_and_qos_health",
        "pass": (("UP" in r_ip.stdout) and ("inet " in r_ip.stdout) and r_qos.returncode == 0),
    })

    for row in results:
        print(json.dumps(row), flush=True)
    passed = sum(1 for r in results if r["pass"])
    print(f"M4_RECOVERY_SUMMARY passed={passed}/{len(results)}", flush=True)
    return 0 if passed == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())
