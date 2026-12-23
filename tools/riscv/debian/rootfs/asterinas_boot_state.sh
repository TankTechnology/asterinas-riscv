#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
#
# Notice a boot that followed an unclean shutdown.
#
# The root filesystem is ext2: a crash while it is being written can leave
# directory entries whose inodes are gone, and those names cannot even be
# removed until an offline fsck runs. The kernel gives no warning at the next
# boot, so the evidence has to be kept on disk: this unit writes `running` when
# the system comes up and `clean` when it goes down. Finding `running` at boot
# means the previous boot did not record a clean shutdown, and that is what the console line
# below is for -- the smoke test and anyone reading the log can see it.
#
# The check itself cannot repair the filesystem: fsck only works on an
# unmounted root. An unclean marker alone does not prove filesystem damage.

set -u

state_dir="${ASTERINAS_BOOT_STATE_DIR:-/var/lib/asterinas}"
state_file="$state_dir/boot-state"
details_file="$state_dir/boot-details"
boot_id_file="${ASTERINAS_BOOT_STATE_BOOT_ID_FILE:-/proc/sys/kernel/random/boot_id}"
uptime_file="${ASTERINAS_BOOT_STATE_UPTIME_FILE:-/proc/uptime}"
console="${ASTERINAS_BOOT_STATE_CONSOLE:-/dev/console}"

valid_boot_id() {
    printf '%s\n' "$1" | grep -Eq '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
}

record_details() {
    boot_id="$(cat "$boot_id_file" 2>/dev/null)" || return 0
    valid_boot_id "$boot_id" || return 0
    read -r uptime _ <"$uptime_file" || return 0
    case "$uptime" in
    '' | *[!0-9.]*) return 0 ;;
    esac
    temporary="$(mktemp "$state_dir/.boot-details.XXXXXXXX")" || return 0
    if printf '%s %s %s\n' "$boot_id" "$1" "$uptime" >"$temporary"; then
        mv -f "$temporary" "$details_file" || true
    fi
    rm -f "$temporary"
}

report_previous_boot() {
    [ -r "$details_file" ] || return 0
    read -r previous_id previous_action previous_uptime <"$details_file" || return 0
    valid_boot_id "$previous_id" || return 0
    case "$previous_action" in
    running | clean | reboot-requested) ;;
    *) return 0 ;;
    esac
    case "$previous_uptime" in
    '' | *[!0-9.]*) return 0 ;;
    esac
    printf 'ASTERINAS_PREVIOUS_BOOT boot_id=%s state=%s uptime=%s\n' \
        "$previous_id" "$previous_action" "$previous_uptime"
}

awkward() {
    printf '%s\n' "$1" >"$state_file" 2>/dev/null || true
}

case "${1:-start}" in
start)
    report_previous_boot
    previous=""
    [ -r "$state_file" ] && previous="$(tr -d '[:space:]' <"$state_file")"
    case "$previous" in
    clean | "")
        ;;
    *)
        # Keep the warning visible even when journald cannot start.
        printf 'ASTERINAS_UNCLEAN_SHUTDOWN previous_state=%s\n' "$previous" 2>/dev/null >"$console" ||
            printf 'ASTERINAS_UNCLEAN_SHUTDOWN previous_state=%s\n' "$previous"
        ;;
    esac
    mkdir -p "$state_dir" 2>/dev/null || true
    awkward running
    record_details running
    ;;
stop)
    awkward clean
    record_details clean
    ;;
prepare-reboot)
    # An intent is not proof that sync completed or that a reset was orderly.
    # Preserve `running` so an interrupted shutdown is still reported.
    record_details reboot-requested
    ;;
*)
    echo "usage: $0 [start|stop|prepare-reboot]" >&2
    exit 2
    ;;
esac
