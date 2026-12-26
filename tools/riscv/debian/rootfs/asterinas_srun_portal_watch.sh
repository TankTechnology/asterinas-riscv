#!/bin/sh
# SPDX-License-Identifier: MPL-2.0

# Keep the campus SRUN portal session alive without operator intervention.
# Uses two independent HTTPS probes so one mirror outage does not re-login.

set -u
PATH=/usr/sbin:/usr/bin:/sbin:/bin
URL1="https://mirrors.tuna.tsinghua.edu.cn/debian/dists/trixie/Release"
URL2="https://mirrors.ustc.edu.cn/debian/dists/trixie/Release"

probe() {
    c1="$(curl -m 6 -s -o /dev/null -w '%{http_code}' "$URL1" 2>/dev/null || true)"
    [ "$c1" = "200" ] && { echo 200; return 0; }
    c2="$(curl -m 6 -s -o /dev/null -w '%{http_code}' "$URL2" 2>/dev/null || true)"
    [ "$c2" = "200" ] && { echo 200; return 0; }
    echo "${c1:-000}/${c2:-000}"
    return 1
}

while :; do
    code="$(probe)" || true
    if [ "$code" != "200" ]; then
        echo "ASTERINAS_SRUN_PORTAL probe_failed code=${code}"
        if python3 /usr/lib/asterinas/srun-portal-login.py; then
            sleep 10
        else
            sleep 20
        fi
    else
        sleep 60
    fi
done
