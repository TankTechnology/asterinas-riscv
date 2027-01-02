#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
#
# M4 Hardened Self-Healing Watchdog for Milk-V Megrez Desktop & Services.
# Monitors and auto-recovers:
#   1. Weston 2K PowerVR desktop (+ immediate megrez-qos re-application)
#   2. fcitx5 Chinese IME daemon (without portalsettingmonitor timeout spam)
#   3. Input hotplug udev metadata refresh when /dev/input/event* changes
#   4. Stale Firefox profile locks when firefox-esr is not running
#   5. Resident aster-xpud and megrez-control services

last_ev_sig=""

check_input_hotplug() {
    cur_sig="$(ls -1 /dev/input/event* 2>/dev/null | tr '\n' ',')"
    if [ -n "$last_ev_sig" ] && [ "$cur_sig" != "$last_ev_sig" ]; then
        echo "[weston-watchdog] input devices changed ($last_ev_sig -> $cur_sig), refreshing udev..." >&2
        /usr/local/bin/asterinas-populate-input-udev.sh >/dev/null 2>&1 || true
    fi
    last_ev_sig="$cur_sig"
}

clean_stale_firefox_locks() {
    if ! pgrep -x firefox-esr >/dev/null 2>&1; then
        for prof in /home/asterinas/.mozilla/asterinas-browser-web; do
            if [ -d "$prof" ]; then
                rm -f "$prof/lock" "$prof/.parentlock" "$prof/parent.lock" 2>/dev/null || true
            fi
        done
    fi
}

ensure_fcitx5() {
    if [ -S /run/user/1000/wayland-1 ] && ! pgrep -x fcitx5 >/dev/null 2>&1; then
        echo "[weston-watchdog] fcitx5 missing, restarting..." >&2
        su -s /bin/sh asterinas -c "export HOME=/home/asterinas XDG_RUNTIME_DIR=/run/user/1000 WAYLAND_DISPLAY=wayland-1 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus GTK_IM_MODULE=fcitx QT_IM_MODULE=fcitx XMODIFIERS=@im=fcitx; nohup fcitx5 --disable=waylandim,portalsettingmonitor -d >/tmp/fcitx5-weston.log 2>&1 &" || true
    fi
}

ensure_services() {
    for svc in aster-xpud.service megrez-control.service; do
        if systemctl is-enabled "$svc" >/dev/null 2>&1 && ! systemctl is-active "$svc" >/dev/null 2>&1; then
            echo "[weston-watchdog] $svc inactive, restarting..." >&2
            systemctl start "$svc" >/dev/null 2>&1 || true
        fi
    done
}

while true; do
    sleep 5
    if [ -f /run/weston-paused ]; then
        continue
    fi

    check_input_hotplug
    clean_stale_firefox_locks
    ensure_services

    if ! pgrep -x weston >/dev/null 2>&1; then
        echo "[weston-watchdog] weston exited, restarting desktop..." >&2
        /usr/local/bin/switch-desktop.sh weston >/tmp/weston-watchdog-restart.log 2>&1 || true
        /usr/local/bin/megrez-qos apply >/dev/null 2>&1 || true
        sleep 8
    else
        ensure_fcitx5
    fi
done
