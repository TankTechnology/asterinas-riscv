#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
#
# Install M2-M4 Megrez 2K HiDPI desktop polish, fcitx5 IME fix, audio switcher,
# unified Control Center (Cockpit + aster-xpud), and interactive QoS / watchdog.
set -eu

DIR="$(cd "$(dirname "$0")" && pwd)"

# 1. Fontconfig & GTK3 2K HiDPI polish
mkdir -p /etc/fonts /home/asterinas/.config/gtk-3.0
install -m 644 "$DIR/local-fonts.conf" /etc/fonts/local.conf
install -m 644 "$DIR/gtk3-settings.ini" /home/asterinas/.config/gtk-3.0/settings.ini
chown -R asterinas:asterinas /home/asterinas/.config/gtk-3.0 2>/dev/null || true
fc-cache -f >/dev/null 2>&1 || true

# 2. HiDPI, Audio, QoS, Self-Healing Watchdog, and Unified Control Center binaries
install -m 755 "$DIR/megrez-hidpi" /usr/local/bin/megrez-hidpi
install -m 755 "$DIR/megrez-audio" /usr/local/bin/megrez-audio
install -m 755 "$DIR/megrez-qos" /usr/local/bin/megrez-qos
install -m 755 "$DIR/weston-watchdog.sh" /usr/local/bin/weston-watchdog.sh
install -m 755 "$DIR/megrez-control.py" /usr/local/bin/megrez-control.py
install -m 755 "$DIR/bench_m3_qos.py" /usr/local/bin/bench_m3_qos.py
install -m 755 "$DIR/verify_m4_recovery.py" /usr/local/bin/verify_m4_recovery.py
install -m 755 "$DIR/soak_m4_30m.py" /usr/local/bin/soak_m4_30m.py
install -m 644 "$DIR/megrez-qos.service" /etc/systemd/system/megrez-qos.service
if [ -f "$DIR/../vpu/weston.ini" ]; then
    install -m 644 "$DIR/../vpu/weston.ini" /etc/weston/weston.ini
fi
if [ -f "$DIR/../vpu/launch-wayland-firefox.sh" ]; then
    install -m 755 "$DIR/../vpu/launch-wayland-firefox.sh" /usr/local/bin/launch-wayland-firefox.sh
fi
if [ -f "$DIR/../vpu/90-asterinas-megrez-perf.js" ]; then
    install -m 644 "$DIR/../vpu/90-asterinas-megrez-perf.js" /etc/firefox/90-asterinas-megrez-perf.js
fi

# 3. Apply default 2K HiDPI scale (1.25x) & M3 Interactive QoS
/usr/local/bin/megrez-hidpi 1.25
systemctl daemon-reload || true
systemctl enable megrez-qos.service || true
/usr/local/bin/megrez-qos apply || true

# 4. Clean stale fcitx5 temp profile artifacts & eliminate portalsettingmonitor timeout spam
rm -f /home/asterinas/.config/fcitx5/profile_* /home/asterinas/.config/fcitx5/crash.log 2>/dev/null || true
if [ -f /usr/local/bin/switch-desktop.sh ]; then
    sed -i 's/fcitx5 --disable=waylandim -d/fcitx5 --disable=waylandim,portalsettingmonitor -d/g' /usr/local/bin/switch-desktop.sh || true
fi

# 5. Restart unified control center & self-healing watchdog
systemctl restart megrez-control.service || true
systemctl restart asterinas-weston-watchdog.service || true
echo "INSTALLED_MEGREZ_DESKTOP_M2_M4_OK"
