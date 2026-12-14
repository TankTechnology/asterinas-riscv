#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0

set -euo pipefail

export DISPLAY=:0
export HOME=/home/asterinas
export XAUTHORITY="$HOME/.Xauthority"
SESSION_LOG="$HOME/desktop-m5-session.log"
readonly DISPLAY_PROVIDER="${ASTERINAS_DISPLAY_PROVIDER:-fbdev}"

emit_stage() {
    local stage="$1" pid="${2:-0}" detail="${3:-}" uptime ignored fraction now=0 line
    if IFS=' ' read -r uptime ignored </proc/uptime &&
        [[ "$uptime" =~ ^([0-9]+)\.([0-9]+)$ ]]; then
        fraction="${BASH_REMATCH[2]}000000000"
        now="${BASH_REMATCH[1]}${fraction:0:9}"
    fi
    line="BROWSER_WEB_DESKTOP_STAGE=$stage guest_monotonic_ns=$now pid=$pid"
    [[ -z "$detail" ]] || line="$line $detail"
    printf '%s\n' "$line" >&2
    printf '%s\n' "$line" >>/dev/console 2>/dev/null || true
}

# PCManFM handles ordinary directory windows in the desktop process. Recover
# once per session after a crash. Respect logout, --desktop-off and SIGTERM.
run_desktop_shell() {
    local desktop_pid finished status attempt
    for attempt in 0 1; do
        /usr/bin/pcmanfm --desktop --profile Asterinas &
        desktop_pid=$!
        if (( attempt == 0 )); then
            emit_stage desktop-start "$desktop_pid"
            /usr/bin/lxpanel --profile Asterinas &
            emit_stage panel-start "$!"
        else
            emit_stage desktop-restart "$desktop_pid"
        fi
        status=0
        wait -n -p finished "$window_manager_pid" "$desktop_pid" || status=$?
        if [[ "${finished:-}" == "$window_manager_pid" ]]; then
            return "$status"
        fi
        if [[ "${finished:-}" != "$desktop_pid" ]]; then
            emit_stage desktop-wait-failed "$desktop_pid" "status=$status"
            break
        fi
        emit_stage desktop-exit "$desktop_pid" "status=$status"
        case "$status" in
            132|134|135|136|139) ;; # SIGILL, SIGABRT, SIGBUS, SIGFPE, SIGSEGV
            *) break ;;
        esac
        (( attempt == 0 )) || break
        /usr/bin/sleep 1
        kill -0 "$window_manager_pid" 2>/dev/null || break
    done
    wait "$window_manager_pid"
}

if [[ "${1-}" == --online-user-session ]]; then
    (( EUID == 1000 )) || exit 1
    export GTK_IM_MODULE=fcitx QT_IM_MODULE=fcitx XMODIFIERS=@im=fcitx
    export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/1000}"
    export DBUS_SESSION_BUS_ADDRESS="unix:path=$XDG_RUNTIME_DIR/bus"
    user_manager_ready=0
    session_bus_dir=
    close_desktop_session() {
        local -a desktop_jobs
        if (( user_manager_ready )); then
            /usr/bin/timeout 5 /usr/bin/systemctl --user stop \
                asterinas-workbench.service >/dev/null 2>&1 || true
        fi
        # Reaped desktop PIDs may already have been reused.
        mapfile -t desktop_jobs < <(jobs -pr)
        if (( ${#desktop_jobs[@]} )); then
            kill "${desktop_jobs[@]}" 2>/dev/null || true
        fi
        if [[ -n "$session_bus_dir" ]]; then
            /usr/bin/rm -f -- "$session_bus_dir/bus"
            /usr/bin/rmdir -- "$session_bus_dir"
        fi
    }
    trap close_desktop_session EXIT
    trap 'exit 0' TERM HUP INT
    for _ in {1..12}; do
        if [[ -S "$XDG_RUNTIME_DIR/bus" ]] &&
            /usr/bin/timeout 1 /usr/bin/systemctl --user import-environment DISPLAY XAUTHORITY; then
            user_manager_ready=1
            break
        fi
        /usr/bin/sleep 0.25
    done
    if (( user_manager_ready )); then
        emit_stage user-manager-ready
    else
        # Keep input available on kernels where the user manager cannot start.
        # A separate socket lets a later systemd activation bind its own bus.
        session_bus_dir=$(/usr/bin/mktemp -d "$XDG_RUNTIME_DIR/desktop-bus.XXXXXXXX")
        export DBUS_SESSION_BUS_ADDRESS="unix:path=$session_bus_dir/bus"
        /usr/bin/dbus-daemon --session --nofork --nopidfile \
            --address="$DBUS_SESSION_BUS_ADDRESS" &
        for _ in {1..10}; do
            [[ -S "$session_bus_dir/bus" ]] && break
            /usr/bin/sleep 0.1
        done
        [[ -S "$session_bus_dir/bus" ]] || exit 1
        emit_stage user-manager-fallback
    fi
    if [[ -x /usr/bin/fcitx5 ]]; then
        /usr/bin/fcitx5 --replace --disable xim &
        /usr/bin/sleep 1
    fi
    /usr/bin/openbox --sm-disable &
    readonly window_manager_pid=$!
    emit_stage window-manager-start "$window_manager_pid"
    run_desktop_shell
    exit $?
fi

# A damaged desktop log must not prevent the display from starting.
if ! : >>"$SESSION_LOG" 2>/dev/null; then
    SESSION_LOG="$HOME/desktop-m5-session-${EPOCHSECONDS:-0}.log"
fi
readonly SESSION_LOG

if provider_config_directory="$(/usr/lib/asterinas/desktop-display-provider)"; then
    readonly provider_config_directory
else
    readonly provider_status=$?
    emit_stage display-provider-failed 0 \
        "provider=$DISPLAY_PROVIDER status=$provider_status"
    exit "$provider_status"
fi
emit_stage display-provider-ready 0 "provider=$DISPLAY_PROVIDER"

if [[ "${ASTERINAS_BROWSER_WEB_SESSION:-0}" == 1 ]]; then
    # The online browser image does not need xinit's nested session, xterm, or
    # matchbox helper. Start Xorg directly and keep one lightweight WM so
    # Firefox gets a stable root window without the extra process chain.
    # Keep the marker on stderr as well as the console: systemd captures the
    # service stderr in the journal, while some Asterinas console devices do
    # not support direct writes from an unprivileged session process.
    emit_stage xorg-start
    # Mirror the online provider's Xorg logfile into the service stream.  Xorg
    # expects a regular logfile (using /dev/stderr makes it exit immediately
    # on this guest), while a failed gate may not persist the writable root.
    # The bounded tail keeps the decisive fbdev/VT error observable in the
    # journal+console stream without changing the Xorg invocation semantics.
    #
    # The log lives in $HOME, but a damaged inode (EIO/ESTALE) or a read-only
    # root must not take the whole session down: fall back to the volatile
    # /tmp path and say so on the service stream.
    xorg_log="$HOME/Xorg.0.log"
    if ! : >"$xorg_log" 2>/dev/null; then
        /usr/bin/rm -f -- "$xorg_log" 2>/dev/null || true
        if ! : >"$xorg_log" 2>/dev/null; then
            xorg_log="${TMPDIR:-/tmp}/asterinas-desktop-m5-Xorg.log"
            : >"$xorg_log"
            emit_stage xorg-log-fallback 0 "path=$xorg_log"
        fi
    fi
    emit_stage xorg-log-ready 0 "path=$xorg_log"
    # A failed Xorg can leave its Unix socket behind.  Never advertise that
    # stale endpoint as a live display to Firefox.
    /usr/bin/rm -f -- /tmp/.X11-unix/X0
    /usr/bin/tail -n 0 -f "$xorg_log" >&2 &
    readonly xorg_log_tailer_pid=$!
    emit_stage xorg-spawn-start
    /usr/bin/Xorg :0 -noreset -nolisten tcp -ac -novtswitch -keeptty -extension GLX \
        -configdir "$provider_config_directory" \
        -logfile "$xorg_log" vt1 &
    readonly xorg_pid=$!
    emit_stage xorg-spawned "$xorg_pid"
    xorg_ready=0
    xorg_probe_failure=socket-timeout
    xorg_deadline=$((SECONDS + 120))
    while (( SECONDS < xorg_deadline )); do
        if [[ -S /tmp/.X11-unix/X0 ]]; then
            xorg_probe_failure=display-probe-timeout
            if /usr/bin/timeout 5 /usr/bin/xdpyinfo -display "$DISPLAY" >/dev/null 2>&1; then
                xorg_ready=1
                break
            fi
        fi
        if ! kill -0 "$xorg_pid" 2>/dev/null; then
            kill "$xorg_log_tailer_pid" 2>/dev/null || true
            emit_stage xorg-failed "$xorg_pid" reason=process-exited
            exit 1
        fi
        /usr/bin/sleep 1
    done
    if (( ! xorg_ready )); then
        kill "$xorg_log_tailer_pid" 2>/dev/null || true
        emit_stage xorg-failed "$xorg_pid" "reason=$xorg_probe_failure"
        exit 1
    fi
    emit_stage x-socket-ready "$xorg_pid"
    # Xorg owns the VT. Start the desktop as a PAM login so logind keeps the
    # user's manager alive for the desktop session, including after SSH exits.
    /usr/bin/install -d -o asterinas -g asterinas -m 0700 /run/user/1000 \
        2>/dev/null || true
    readonly session_unit=asterinas-local-desktop.service
    close_display_provider() {
        /usr/bin/timeout 10 /usr/bin/systemctl stop "$session_unit" >/dev/null 2>&1 || true
        kill "$xorg_pid" "$xorg_log_tailer_pid" 2>/dev/null || true
    }
    trap close_display_provider EXIT
    trap 'exit 0' TERM HUP INT
    session_vt=()
    if [[ $(/usr/bin/timeout 3 /usr/bin/loginctl --no-pager show-seat seat0 \
        -p CanTTY --value) == yes ]]; then
        session_vt+=(--property=TTYPath=/dev/tty1 --setenv=XDG_VTNR=1)
    fi
    /usr/bin/systemd-run --quiet --collect --wait --unit="$session_unit" \
        --property=User=asterinas --property=PAMName=login \
        --property=TimeoutStopSec=6s \
        --property=PartOf=asterinas-desktop-m5.service \
        --setenv=XDG_SESSION_CLASS=user --setenv=XDG_SESSION_TYPE=x11 \
        --setenv=XDG_SEAT=seat0 "${session_vt[@]}" \
        "$0" --online-user-session &
    readonly desktop_session_pid=$!
    session_status=0
    wait -n "$xorg_pid" "$desktop_session_pid" || session_status=$?
    exit "$session_status"
fi

if [[ "${1-}" == --xsession ]]; then
    /usr/bin/matchbox-window-manager -use_titlebar yes &
    readonly window_manager_pid=$!
    /usr/bin/sleep 1
    /usr/bin/xterm -geometry 100x30+48+72 -title "Asterinas Browser M5" &
    wait "$window_manager_pid"
    exit $?
fi

exec /usr/bin/xinit "$0" --xsession -- \
    /usr/bin/Xorg :0 -noreset -nolisten tcp -extension GLX \
    -configdir "$provider_config_directory" \
    -logfile "$HOME/Xorg.0.log" vt1 \
    >>"$SESSION_LOG" 2>&1
