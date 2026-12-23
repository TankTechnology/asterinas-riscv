#!/bin/sh
# SPDX-License-Identifier: MPL-2.0

set -u

physical_gate=${ASTERINAS_PHYSICAL_GATE:-/run/asterinas-tools/physical-graphics-gate}
offline_desktop=${ASTERINAS_DESKTOP_OFFLINE:-0}
case "$offline_desktop" in
    0|1) ;;
    *) exit 2 ;;
esac

# An earlier automatic fallback must not turn a new probe into an
# explicitly offline session when systemd starts this helper again.
if [ "${ASTERINAS_DESKTOP_INPUT_FALLBACK:-0}" = 1 ]; then
    offline_desktop=0
fi

systemctl_bounded() {
    /usr/bin/timeout --kill-after=1s 10s /usr/bin/systemctl "$@"
}

die_usage() {
    exit 2
}

is_uint() {
    case "$1" in
        '' | *[!0-9]*) return 1 ;;
        # Linux PIDs are commonly capped below 2^22, but accept a full
        # unsigned 32-bit decimal width so the guest helper does not impose a
        # smaller PID namespace contract than the host.
        *) [ "${#1}" -le 10 ] ;;
    esac
}

is_seconds() {
    case "$1" in
        '' | '.' | *[!0-9.]* | *.*.*) return 1 ;;
        *) [ "${#1}" -le 8 ] ;;
    esac
}

is_nonce() {
    [ "${#1}" -eq 4 ] || return 1
    case "$1" in
        *[!0-9]*) return 1 ;;
        *) return 0 ;;
    esac
}

is_experiment_id() {
    [ "${#1}" -eq 32 ] || return 1
    case "$1" in
        *[!0-9a-f]*) return 1 ;;
        *) return 0 ;;
    esac
}

is_profile_timeout() {
    is_uint "$1" && [ "$1" -ge 1 ] && [ "$1" -le 120 ]
}

input_identity() {
    # Read the rootfs's precompiled standard-library bytecode without writing
    # caches. PYTHONPYCACHEPREFIX would bypass those files and recompile source
    # under peak Firefox memory pressure.
    PYTHONDONTWRITEBYTECODE=1 \
        /usr/bin/timeout --kill-after=1s 10s /usr/bin/python3 -c 'import glob,os,runpy;m=runpy.run_path("/run/asterinas-tools/desktop-input-identity");d=[(os.path.basename(p),m["read_identity"](p)) for p in glob.glob("/dev/input/event*")];uk=(3,"usb_boot_keyboard","xhci/input0");um=(3,"usb_boot_mouse","xhci/input1");qk=(6,"QEMU Virtio Keyboard","virtio/input0");qm=(6,"QEMU Virtio Tablet","virtio/input0");ks=[p for p,x in d if x in (uk,qk)];ms=[p for p,x in d if x in (um,qm)];print(sum(x in (uk,um) for _,x in d),int(sum(x==uk for _,x in d)==1),int(sum(x==um for _,x in d)==1),ks[0] if len(ks)==1 else "missing",ms[0] if len(ms)==1 else "missing")' 2>/dev/null || printf '0 0 0 missing missing\n'
}

browser_stage() {
    printf '__ASTERINAS_PHYSICAL_BROWSER_STAGE__ stage=%s\n' "$1"
}

preflight() {
    input_nodes=0
    for node in /dev/input/event*; do
        [ -c "$node" ] && input_nodes=$((input_nodes + 1))
    done
    framebuffer=0
    if [ -c /dev/fb0 ] || [ -c /dev/dri/card0 ]; then
        framebuffer=1
    fi
    set -- $(input_identity)
    usb_inputs=${1:-0}
    usb_keyboard=${2:-0}
    usb_mouse=${3:-0}
    keyboard_node=${4:-missing}
    mouse_node=${5:-missing}
    xorg=0
    xorg_keyboard=0
    xorg_mouse=0
    for xorg_pid in $(pgrep -x Xorg 2>/dev/null); do
        for xorg_fd in /proc/$xorg_pid/fd/*; do
            xorg_target=$(readlink "$xorg_fd" 2>/dev/null || true)
            case "$xorg_target" in
                /dev/fb0 | /dev/dri/card0) [ -S /tmp/.X11-unix/X0 ] && xorg=1 ;;
            esac
            [ "$xorg_target" = "/dev/input/$keyboard_node" ] && xorg_keyboard=1
            [ "$xorg_target" = "/dev/input/$mouse_node" ] && xorg_mouse=1
        done
    done
    openbox=0
    pgrep -u 1000 -x openbox >/dev/null 2>&1 && openbox=1
    service=$(systemctl is-active asterinas-browser-web.service 2>/dev/null || true)
    pid=$(systemctl show --property MainPID --value asterinas-browser-web.service 2>/dev/null || true)
    restarts=$(systemctl show --property NRestarts --value asterinas-browser-web.service 2>/dev/null || true)
    firefox=0
    case "$pid" in
        '' | *[!0-9]*) ;;
        *) grep -Eq '^firefox(-esr)?$' "/proc/$pid/comm" 2>/dev/null && firefox=1 ;;
    esac
    printf '__ASTERINAS_PHYSICAL_PREFLIGHT__ browser_pid=%s input_nodes=%s framebuffer=%s xorg_fbdev=%s openbox=%s firefox=%s browser_service=%s browser_restarts=%s usb_inputs=%s usb_keyboard=%s usb_mouse=%s keyboard_node=%s mouse_node=%s xorg_keyboard=%s xorg_mouse=%s\n' \
        "$pid" "$input_nodes" "$framebuffer" "$xorg" "$openbox" "$firefox" \
        "$service" "$restarts" "$usb_inputs" "$usb_keyboard" "$usb_mouse" \
        "$keyboard_node" "$mouse_node" "$xorg_keyboard" "$xorg_mouse"
}

start_browser() {
    reset_existing=$1
    runtime_provider_root=/run/asterinas-physical-display-providers
    runtime_config_directory=$runtime_provider_root/fbdev/xorg.conf.d
    runtime_config=$runtime_config_directory/20-asterinas.conf
    status=0
    source_config=/etc/asterinas/display-providers/fbdev/xorg.conf.d/20-asterinas.conf
    if [ "$offline_desktop" -eq 1 ]; then
        source_config=/etc/asterinas/display-providers/fbdev/xorg.conf.d/20-asterinas-no-input.conf
        [ -f "$source_config" ] || status=126
    else
        [ -f "$source_config" ] || source_config=/etc/X11/xorg.conf.d/20-asterinas.conf
    fi
    if [ "$reset_existing" -eq 1 ]; then
        systemctl_bounded stop --no-block asterinas-browser-web.service \
            >/dev/null 2>&1 || status=$?
        systemctl_bounded stop --no-block asterinas-desktop-m5.service \
            >/dev/null 2>&1 || status=$?
        stop_attempt=0
        while [ "$status" -eq 0 ]; do
            service_states=$(systemctl_bounded is-active \
                asterinas-browser-web.service asterinas-desktop-m5.service \
                2>/dev/null || true)
            set -- $service_states
            if [ "$#" -ne 2 ]; then
                status=124
                break
            fi
            all_quiesced=1
            for service_state in "$@"; do
                case "$service_state" in
                    inactive | failed) ;;
                    active | activating | deactivating | reloading)
                        all_quiesced=0
                        ;;
                    *)
                        status=124
                        all_quiesced=0
                        ;;
                esac
            done
            [ "$status" -ne 0 ] && break
            [ "$all_quiesced" -eq 1 ] && break
            stop_attempt=$((stop_attempt + 1))
            if [ "$stop_attempt" -ge 120 ]; then
                status=124
                break
            fi
            /usr/bin/sleep 1
        done
    fi

    # The isolated debug console replaces systemd's default.target with
    # asterinas-debug-console.target, and that target carries
    # DefaultDependencies=no and wants only the console service. Nothing under
    # basic.target.wants therefore starts on its own -- including the resolver
    # shim, which is why the guest resolved nothing even with the tunnel up.
    # The browser units survive the same cut only because they are started here
    # with ignore-dependencies, so the shim is started the same way. It runs
    # before the input-wait window so its probe has that long to answer and
    # publish resolv.conf before the browser resolves anything.
    if [ "$status" -eq 0 ] && [ "$offline_desktop" -eq 0 ]; then
        systemctl_bounded reset-failed asterinas-dns-shim.service \
            >/dev/null 2>&1 || true
        if ! systemctl_bounded start --no-block --job-mode=ignore-dependencies \
            asterinas-dns-shim.service >/dev/null 2>&1; then
            # Reported, not fatal: browsing goes through the host proxy, which
            # resolves the names it is asked for, so a missing shim costs the
            # guest its own resolver but not the desktop.
            boot_phase 'ASTERINAS_DESKTOP_DNS_SHIM_START status=1'
        fi
    fi

    keyboard_node=missing
    mouse_node=missing
    no_input=$offline_desktop
    input_fallback=0
    if [ "$offline_desktop" -eq 1 ]; then
        browser_stage input-disabled
    else
        browser_stage input-wait
        input_start=$(monotonic_seconds) || return 1
        attempt=0
        while [ "$status" -eq 0 ]; do
            set -- $(input_identity)
            if [ "$#" -eq 5 ] && [ "$4" != missing ] && [ "$5" != missing ] && [ "$4" != "$5" ]; then
                keyboard_node=$4
                mouse_node=$5
                browser_stage input-ready
                break
            fi
            attempt=$((attempt + 1))
            # Give xHCI time to enumerate. A missing pair must not consume
            # the rest of the safe-reboot window or suppress the desktop.
            input_now=$(monotonic_seconds) || return 1
            if [ "$attempt" -ge 30 ] || [ "$((input_now - input_start))" -ge 30 ]; then
                no_input=1
                input_fallback=1
                source_config=/etc/asterinas/display-providers/fbdev/xorg.conf.d/20-asterinas-no-input.conf
                browser_stage input-fallback
                break
            fi
            /usr/bin/sleep 1
        done
    fi

    if [ "$status" -eq 0 ]; then
        [ -f "$source_config" ] || status=126
    fi
    if [ "$status" -eq 0 ]; then
        /usr/bin/mkdir -p "$runtime_config_directory" || status=126
    fi
    if [ "$status" -eq 0 ] && [ "$no_input" -eq 1 ]; then
        /usr/bin/cp "$source_config" "$runtime_config" || status=126
    fi
    if [ "$status" -eq 0 ] && [ "$no_input" -eq 0 ]; then
        /usr/bin/sed \
            -e '/Identifier "Asterinas keyboard"/,/EndSection/ s#Option "Device" "[^"]*"#Option "Device" "/dev/input/'"$keyboard_node"'"#' \
            -e '/Identifier "Asterinas pointer"/,/EndSection/ s#Option "Device" "[^"]*"#Option "Device" "/dev/input/'"$mouse_node"'"#' \
            "$source_config" >"$runtime_config" || status=126
    fi
    if [ "$status" -eq 0 ] && [ "$no_input" -eq 0 ]; then
        grep -Fq "Option \"Device\" \"/dev/input/$keyboard_node\"" "$runtime_config" &&
            grep -Fq "Option \"Device\" \"/dev/input/$mouse_node\"" "$runtime_config" || status=126
    fi
    drm_source_config=/etc/asterinas/display-providers/drm/xorg.conf.d/20-asterinas.conf
    if [ "$no_input" -eq 1 ]; then
        drm_source_config=/etc/asterinas/display-providers/drm/xorg.conf.d/20-asterinas-no-input.conf
    fi
    if [ "$status" -eq 0 ] && [ -f "$drm_source_config" ]; then
        drm_runtime_directory=$runtime_provider_root/drm/xorg.conf.d
        drm_runtime_config=$drm_runtime_directory/20-asterinas.conf
        /usr/bin/mkdir -p "$drm_runtime_directory" || status=126
        if [ "$status" -eq 0 ] && [ "$no_input" -eq 1 ]; then
            /usr/bin/cp "$drm_source_config" "$drm_runtime_config" || status=126
        elif [ "$status" -eq 0 ]; then
            /usr/bin/sed \
                -e '/Identifier "Asterinas keyboard"/,/EndSection/ s#Option "Device" "[^"]*"#Option "Device" "/dev/input/'"$keyboard_node"'"#' \
                -e '/Identifier "Asterinas pointer"/,/EndSection/ s#Option "Device" "[^"]*"#Option "Device" "/dev/input/'"$mouse_node"'"#' \
                "$drm_source_config" >"$drm_runtime_config" || status=126
        fi
    fi
    if [ "$status" -eq 0 ]; then
        # The installed device-access helper uses DESKTOP_OFFLINE to skip
        # its second input wait. Keep browser and DNS policy independent.
        systemctl_bounded set-environment \
            ASTERINAS_DESKTOP_OFFLINE="$no_input" \
            ASTERINAS_DESKTOP_INPUT_FALLBACK="$input_fallback" \
            ASTERINAS_DISPLAY_PROVIDER_ROOT="$runtime_provider_root" \
            >/dev/null 2>&1 || status=126
    fi
    if [ "$status" -eq 0 ]; then
        systemctl_bounded reset-failed asterinas-desktop-m5.service \
            asterinas-browser-web.service >/dev/null 2>&1 || status=$?
    fi
    if [ "$status" -eq 0 ]; then
        browser_stage desktop-start
        systemctl_bounded start --no-block --job-mode=ignore-dependencies \
            asterinas-desktop-m5.service >/dev/null 2>&1 || status=$?
    fi
    attempt=0
    while [ "$status" -eq 0 ] && ! systemctl_bounded is-active --quiet \
        asterinas-desktop-m5.service 2>/dev/null; do
        attempt=$((attempt + 1))
        if [ "$attempt" -ge 30 ]; then
            status=127
            break
        fi
        /usr/bin/sleep 1
    done
    [ "$status" -ne 0 ] || browser_stage desktop-ready

    # The desktop itself is ready at this point.  A browser/network failure
    # must not turn desktop-ready into a failed unit or hold the boot; report
    # it as an optional stage and keep the desktop readiness result.
    if [ "$status" -eq 0 ]; then
        systemctl_bounded reset-failed asterinas-browser-web.service \
            >/dev/null 2>&1 || true
    fi
    if [ "$status" -eq 0 ] && [ "$offline_desktop" -eq 0 ]; then
        # ignore-dependencies skips the sysinit timeline unit. Reset as the
        # file owner so stale markers from a persistent HOME cannot be
        # accepted as this boot's Firefox startup evidence.
        /usr/bin/timeout --kill-after=1s 8s \
            /usr/sbin/runuser --user asterinas -- \
            /usr/lib/asterinas/browser-web-timeline reset-physical \
            >/dev/null 2>&1 || status=$?
    fi
    if [ "$status" -eq 0 ]; then
        browser_stage browser-start
        if ! systemctl_bounded start --no-block --job-mode=ignore-dependencies \
            asterinas-browser-web.service >/dev/null 2>&1; then
            boot_phase 'ASTERINAS_DESKTOP_BROWSER_OPTIONAL start=failed'
        fi
    fi
    printf '__ASTERINAS_PHYSICAL_BROWSER_START__ status=%s\n' "$status"
    return "$status"
}

boot_phase() {
    # The isolated debug shell owns ttyS0, so both /dev/console and systemd's
    # console output can lose readiness lines.  Kernel logging retains the
    # journal copy and uses the already-proven serial klog path.
    printf '<6>%s\n' "$1" >/dev/kmsg
}

monotonic_seconds() {
    IFS=' ' read -r uptime _ </proc/uptime || return 1
    case "$uptime" in
        [0-9]*.[0-9]*) printf '%s\n' "${uptime%%.*}" ;;
        *) return 1 ;;
    esac
}

startup_ready_once() {
    readiness_reason=debug-console
    systemctl_bounded is-active --quiet asterinas-debug-console.service \
        >/dev/null 2>&1 || return 1
    readiness_reason=framebuffer
    [ -c /dev/fb0 ] || [ -c /dev/dri/card0 ] || return 1
    readiness_reason=x11-socket
    [ -S /tmp/.X11-unix/X0 ] || return 1
    readiness_reason=xorg-fbdev
    xorg_ready=0
    for xorg_pid in $(pgrep -x Xorg 2>/dev/null); do
        for xorg_fd in /proc/$xorg_pid/fd/*; do
            case "$(readlink "$xorg_fd" 2>/dev/null || true)" in
                /dev/fb0 | /dev/dri/card0) xorg_ready=1 ;;
            esac
        done
    done
    [ "$xorg_ready" -eq 1 ] || return 1
    readiness_reason=openbox
    pgrep -u 1000 -x openbox >/dev/null 2>&1 || return 1
    # Firefox is deliberately optional here: the desktop is ready when Xorg
    # and openbox own the display.  A browser or network failure must not
    # keep the desktop-ready unit activating or turn it into a failed unit.
    return 0
}

startup_ready() {
    watchdog=/proc/sys/kernel/asterinas_reboot_watchdog
    watchdog_armed=0
    if [ -r "$watchdog" ] && [ -w "$watchdog" ] &&
        [ "$(cat "$watchdog" 2>/dev/null || true)" = 1 ]; then
        watchdog_armed=1
    else
        # The self-reboot timer is off by default now; desktop readiness must
        # not fail just because there is no watchdog to disarm.
        boot_phase 'ASTERINAS_DESKTOP_WATCHDOG_ABSENT'
    fi
    start_browser 0 || {
        boot_phase 'ASTERINAS_DESKTOP_BOOT_FAIL reason=browser-start'
        return 1
    }
    readiness_started=$(monotonic_seconds) || {
        boot_phase 'ASTERINAS_DESKTOP_BOOT_FAIL reason=monotonic-clock'
        return 1
    }
    # Leave enough of the kernel's 300-second watchdog window to record the
    # terminal blocker before the watchdog performs the recovery reboot.
    readiness_deadline=$((readiness_started + 220))
    attempt=0
    last_reported_reason=
    readiness_reason=unknown
    while ! startup_ready_once; do
        attempt=$((attempt + 1))
        readiness_now=$(monotonic_seconds) || {
            boot_phase 'ASTERINAS_DESKTOP_BOOT_FAIL reason=monotonic-clock'
            return 1
        }
        if [ "$readiness_now" -ge "$readiness_deadline" ]; then
            boot_phase "ASTERINAS_DESKTOP_BOOT_FAIL reason=$readiness_reason"
            return 1
        fi
        if [ "$readiness_reason" != "$last_reported_reason" ]; then
            readiness_remaining=$((readiness_deadline - readiness_now))
            boot_phase "ASTERINAS_DESKTOP_BOOT_WAIT reason=$readiness_reason remaining=$readiness_remaining"
            last_reported_reason=$readiness_reason
        fi
        /usr/bin/sleep 1
    done
    boot_phase 'ASTERINAS_DESKTOP_DISPLAY_READY'
    browser_identity
    [ -n "$pid" ] || pid=0
    boot_phase "ASTERINAS_DESKTOP_FIREFOX_READY pid=$pid user=1000 optional=1"
    if [ "$watchdog_armed" -eq 1 ]; then
        printf '0\n' >"$watchdog" || {
            boot_phase 'ASTERINAS_DESKTOP_BOOT_FAIL reason=watchdog-write'
            return 1
        }
        [ "$(cat "$watchdog" 2>/dev/null || true)" = 0 ] || {
            boot_phase 'ASTERINAS_DESKTOP_BOOT_FAIL reason=watchdog-readback'
            return 1
        }
        boot_phase 'ASTERINAS_DESKTOP_WATCHDOG_DISARMED'
    fi
    # The userspace sync/reboot timer is independent of the kernel watchdog.
    # Publish a boot-bound handoff only after the kernel disarm is confirmed;
    # otherwise it must still shut down the writable ext2 root safely.
    ready_boot=$(cat /proc/sys/kernel/random/boot_id 2>/dev/null) || {
        boot_phase 'ASTERINAS_DESKTOP_BOOT_FAIL reason=boot-id-read'
        return 1
    }
    ready_temp=$(mktemp /run/.asterinas-desktop-ready.XXXXXXXX) || {
        boot_phase 'ASTERINAS_DESKTOP_BOOT_FAIL reason=handoff-create'
        return 1
    }
    if ! printf '%s\n' "$ready_boot" >"$ready_temp" ||
        ! mv -f -T -- "$ready_temp" /run/asterinas-desktop-ready; then
        rm -f -- "$ready_temp"
        boot_phase 'ASTERINAS_DESKTOP_BOOT_FAIL reason=handoff-publish'
        return 1
    fi
    boot_phase "ASTERINAS_DESKTOP_BOOT_READY firefox_pid=$pid"
}

startup_snapshot() {
    service=$(systemctl is-active asterinas-browser-web.service 2>/dev/null || true)
    pid=$(systemctl show --property MainPID --value asterinas-browser-web.service 2>/dev/null || true)
    state=missing
    threads=0
    cpu_ticks=0
    task_count=0
    rss_kb=0
    read_bytes=0
    rchar=0
    voluntary_ctxt=0
    nonvoluntary_ctxt=0
    case "$pid" in
        '' | *[!0-9]*) pid=0 ;;
        *)
            if [ -r "/proc/$pid/status" ] && [ -r "/proc/$pid/stat" ]; then
                state=$(awk '/^State:/{print $2}' "/proc/$pid/status" 2>/dev/null || true)
                threads=$(awk '/^Threads:/{print $2}' "/proc/$pid/status" 2>/dev/null || true)
                rss_kb=$(awk '/^VmRSS:/{print $2}' "/proc/$pid/status" 2>/dev/null || true)
                voluntary_ctxt=$(awk '$1 == "voluntary_ctxt_switches:" {print $2}' "/proc/$pid/status" 2>/dev/null || true)
                nonvoluntary_ctxt=$(awk '$1 == "nonvoluntary_ctxt_switches:" {print $2}' "/proc/$pid/status" 2>/dev/null || true)
                cpu_ticks=$(awk '{print $14 + $15}' "/proc/$pid/stat" 2>/dev/null || true)
                read_bytes=$(awk '$1 == "read_bytes:" {print $2}' "/proc/$pid/io" 2>/dev/null || true)
                rchar=$(awk '$1 == "rchar:" {print $2}' "/proc/$pid/io" 2>/dev/null || true)
                for task in /proc/$pid/task/[0-9]*; do
                    [ -d "$task" ] && task_count=$((task_count + 1))
                done
            fi
            ;;
    esac
    [ -n "$state" ] || state=unknown
    [ -n "$threads" ] || threads=0
    [ -n "$rss_kb" ] || rss_kb=0
    [ -n "$cpu_ticks" ] || cpu_ticks=0
    [ -n "$read_bytes" ] || read_bytes=0
    [ -n "$rchar" ] || rchar=0
    [ -n "$voluntary_ctxt" ] || voluntary_ctxt=0
    [ -n "$nonvoluntary_ctxt" ] || nonvoluntary_ctxt=0
    all_window_ids=$(/usr/bin/timeout --kill-after=1s 5s /usr/bin/env \
        DISPLAY=:0 XAUTHORITY=/home/asterinas/.Xauthority \
        /usr/bin/xdotool search --class firefox 2>/dev/null || true)
    set -- $all_window_ids
    all_windows=$#
    visible_window_ids=$(/usr/bin/timeout --kill-after=1s 5s /usr/bin/env \
        DISPLAY=:0 XAUTHORITY=/home/asterinas/.Xauthority \
        /usr/bin/xdotool search --onlyvisible --class firefox 2>/dev/null || true)
    set -- $visible_window_ids
    visible_windows=$#
    watchdog=$(cat /proc/sys/kernel/asterinas_reboot_watchdog 2>/dev/null || true)
    [ -n "$watchdog" ] || watchdog=missing
    uptime=$(cut -d' ' -f1 /proc/uptime 2>/dev/null || true)
    [ -n "$uptime" ] || uptime=missing
    runqueue=$(awk '{print $4}' /proc/loadavg 2>/dev/null || true)
    [ -n "$runqueue" ] || runqueue=missing
    procs_running=$(awk '$1 == "procs_running" {print $2}' /proc/stat 2>/dev/null || true)
    [ -n "$procs_running" ] || procs_running=missing
    printf '__ASTERINAS_STARTUP_SNAPSHOT__ uptime=%s service=%s pid=%s state=%s threads=%s tasks=%s cpu_ticks=%s rss_kb=%s read_bytes=%s rchar=%s voluntary_ctxt=%s nonvoluntary_ctxt=%s runqueue=%s procs_running=%s all_windows=%s visible_windows=%s watchdog=%s\n' \
        "$uptime" "$service" "$pid" "$state" "$threads" "$task_count" \
        "$cpu_ticks" "$rss_kb" "$read_bytes" "$rchar" "$voluntary_ctxt" \
        "$nonvoluntary_ctxt" "$runqueue" "$procs_running" "$all_windows" \
        "$visible_windows" "$watchdog"
}

browser_identity() {
    pid=$(systemctl show --property MainPID --value asterinas-browser-web.service 2>/dev/null || true)
    restarts=$(systemctl show --property NRestarts --value asterinas-browser-web.service 2>/dev/null || true)
}

cycle() {
    [ "$#" -eq 7 ] || die_usage
    cycle=$1
    nonce=$2
    timeout=$3
    setup_timeout=$4
    expected_pid=$5
    width=$6
    height=$7
    case "$cycle" in 1 | 2 | 3) ;; *) die_usage ;; esac
    is_nonce "$nonce" || die_usage
    is_seconds "$timeout" || die_usage
    is_seconds "$setup_timeout" || die_usage
    is_uint "$expected_pid" || die_usage
    is_uint "$width" || die_usage
    is_uint "$height" || die_usage

    browser_identity
    original_pid=$pid
    status=125
    case "$original_pid" in
        '' | *[!0-9]*) ;;
        *)
            if [ "$expected_pid" != 0 ] && [ "$original_pid" != "$expected_pid" ]; then
                status=124
            else
                PYTHONDONTWRITEBYTECODE=1 \
                    nsenter -t "$original_pid" -n \
                    "$physical_gate" \
                    --nonce "$nonce" --cycle "$cycle" --firefox-pid "$original_pid" \
                    --timeout "$timeout" --setup-timeout "$setup_timeout" \
                    --expected-width "$width" --expected-height "$height"
                status=$?
            fi
            ;;
    esac
    browser_identity
    [ "$pid" = "$original_pid" ] && [ "$restarts" = 0 ] || status=126
    printf '__ASTERINAS_PHYSICAL_COMMAND_STATUS__cycle=%s status=%s\n' \
        "$cycle" "$status"
}

final() {
    [ "$#" -eq 5 ] || die_usage
    cycle=$1
    nonce=$2
    timeout=$3
    setup_timeout=$4
    expected_pid=$5
    case "$cycle" in 1 | 3) ;; *) die_usage ;; esac
    is_nonce "$nonce" || die_usage
    is_seconds "$timeout" || die_usage
    is_seconds "$setup_timeout" || die_usage
    is_uint "$expected_pid" || die_usage

    browser_identity
    original_pid=$pid
    status=124
    if [ "$original_pid" = "$expected_pid" ]; then
        PYTHONDONTWRITEBYTECODE=1 \
            nsenter -t "$original_pid" -n \
            "$physical_gate" \
            --nonce "$nonce" --cycle "$cycle" --firefox-pid "$original_pid" \
            --verify-final --timeout "$timeout" --setup-timeout "$setup_timeout"
        status=$?
    fi
    browser_identity
    [ "$pid" = "$original_pid" ] && [ "$restarts" = 0 ] || status=126
    printf '__ASTERINAS_PHYSICAL_FINAL_STATUS__ status=%s\n' "$status"
}

daily_use() {
    [ "$#" -eq 3 ] || die_usage
    experiment_id=$1
    timeout_seconds=$2
    expected_pid=$3
    is_experiment_id "$experiment_id" || die_usage
    is_profile_timeout "$timeout_seconds" || die_usage
    is_uint "$expected_pid" || die_usage
    [ "$expected_pid" -gt 1 ] || die_usage

    fixture_source='http://10.100.19.216:17894/asterinas-network-probe.bin'
    fixture_index='http://10.100.19.216:17894/browser-quality/index.html'
    upload_url="http://10.100.19.216:17894/browser-quality/daily-use-evidence/$experiment_id"
    evidence_dir="/run/asterinas-browser-daily-use-$experiment_id"
    gate_status=125
    upload_status=125
    outcome=fail

    browser_identity
    original_pid=$pid
    case "$original_pid" in
        '' | *[!0-9]*) gate_status=124 ;;
        *)
            if [ "$original_pid" != "$expected_pid" ] || [ "$original_pid" -le 1 ]; then
                gate_status=124
            elif [ -e "$evidence_dir" ] || [ -L "$evidence_dir" ]; then
                gate_status=123
            else
                manager_environment=$(systemctl_bounded show-environment 2>/dev/null || true)
                physical_mode=$(printf '%s\n' "$manager_environment" |
                    sed -n 's/^ASTERINAS_PHYSICAL_DAILY_USE=//p')
                configured_fixture=$(printf '%s\n' "$manager_environment" |
                    sed -n 's/^ASTERINAS_DESKTOP_FIXTURE_URL=//p')
                xorg_pids=$(pgrep -x Xorg 2>/dev/null || true)
                set -- $xorg_pids
                if [ "$#" -ne 1 ] || ! is_uint "$1"; then
                    gate_status=122
                elif [ "$physical_mode" != 1 ] || [ "$configured_fixture" != "$fixture_source" ]; then
                    gate_status=121
                else
                    xorg_pid=$1
                    PYTHONDONTWRITEBYTECODE=1 \
                        nsenter -t "$original_pid" -m -n \
                        /run/asterinas-tools/browser-daily-use-gate \
                        --firefox-pid "$original_pid" --xorg-pid "$xorg_pid" \
                        --fixture-index-url "$fixture_index" \
                        --evidence-dir "$evidence_dir" --mode profile --physical \
                        --timeout-seconds "$timeout_seconds"
                    gate_status=$?
                    [ "$gate_status" -ne 0 ] || outcome=pass
                    PYTHONDONTWRITEBYTECODE=1 \
                        nsenter -t "$original_pid" -m -n \
                        /run/asterinas-tools/browser-daily-use-upload \
                        "$evidence_dir" "$experiment_id" "$outcome" "$upload_url" \
                        --timeout 15
                    upload_status=$?
                fi
            fi
            ;;
    esac

    printf '__ASTERINAS_PHYSICAL_DAILY_USE__ experiment_id=%s outcome=%s gate_status=%s upload_status=%s\n' \
        "$experiment_id" "$outcome" "$gate_status" "$upload_status"
    [ "$outcome" = pass ] && [ "$gate_status" -eq 0 ] && [ "$upload_status" -eq 0 ]
}

action=${1-}
[ "$#" -ge 1 ] || die_usage
shift
case "$action" in
    preflight) [ "$#" -eq 0 ] || die_usage; preflight ;;
    start-browser) [ "$#" -eq 0 ] || die_usage; start_browser 1 ;;
    start-web) [ "$#" -eq 0 ] || die_usage; start_browser 0 ;;
    startup-ready) [ "$#" -eq 0 ] || die_usage; startup_ready ;;
    startup-snapshot) [ "$#" -eq 0 ] || die_usage; startup_snapshot ;;
    cycle) cycle "$@" ;;
    final) final "$@" ;;
    daily-use) daily_use "$@" ;;
    *) die_usage ;;
esac
