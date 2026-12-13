#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
#
# Keep the serial console usable.
#
# The console is the last channel that still works when the portal has blocked
# the network and everything else is running fine. It has wedged twice, both
# times in the same way: a binary pushed through `cat` on a canonical-mode tty
# left the shell stopped (SIGTTIN) or without a reader, while the port went on
# echoing. The board looked alive on the wire and nobody could type at it, and
# by then both the kernel deadline and the userspace timer had been disarmed.
#
# `Restart=always` cannot help with that: the process is alive, it is just not
# reading. So this checks the console's main process directly -- gone, stopped
# (T) or a zombie means the channel is unusable regardless of what systemd
# thinks. After repeated failures an unattended board can opt in to a
# synchronized reboot. Interactive sessions only restart the console.
# Markers go to the console as well as the journal, so the wire shows what
# happened even when nobody can log in to read the journal.
set -u

unit="${ASTERINAS_CONSOLE_UNIT:-asterinas-debug-console.service}"
interval="${ASTERINAS_CONSOLE_WATCHDOG_INTERVAL:-60}"
failures_before_restart="${ASTERINAS_CONSOLE_WATCHDOG_FAILURES:-2}"
max_restarts="${ASTERINAS_CONSOLE_WATCHDOG_MAX_RESTARTS:-3}"
# Overridden by the host-side test, which has no board to inspect.
proc_root="${ASTERINAS_CONSOLE_PROC_ROOT:-/proc}"

# One of: ok, stopped, zombie, gone, unknown.
console_state() {
    pid=$(timeout 5 systemctl show -p MainPID --value "$unit" 2>/dev/null) ||
        { echo unknown; return; }
    case "$pid" in
        ''|*[!0-9]*) echo gone; return ;;
    esac
    [ "$pid" -gt 0 ] || { echo gone; return; }
    [ -r "$proc_root/$pid/stat" ] || { echo gone; return; }
    # Field 3 of /proc/<pid>/stat, found after the last ')': the command name
    # may itself contain spaces and parentheses.
    state=$(sed -n 's/^.*) \(.\).*$/\1/p' "$proc_root/$pid/stat" 2>/dev/null)
    case "$state" in
        T|t) echo stopped ;;
        Z) echo zombie ;;
        R|S|D|I) echo ok ;;
        '') echo gone ;;
        *) echo unknown ;;
    esac
}

announce() {
    printf 'ASTERINAS_CONSOLE_WATCHDOG %s\n' "$*"
}

failures=0
restarts=0
reported=0

while :; do
    state=$(console_state)
    if [ "$state" = unknown ]; then
        # A failed status query is not evidence that the shell is stopped.
        failures=0
        sleep "$interval"
        continue
    fi
    if [ "$state" = ok ]; then
        if [ "$reported" -eq 1 ]; then
            announce "state=recovered restarts=$restarts"
        fi
        failures=0
        restarts=0
        reported=0
        sleep "$interval"
        continue
    fi

    failures=$((failures + 1))
    if [ "$reported" -eq 0 ]; then
        announce "state=unusable detail=$state failures=$failures"
        reported=1
    fi

    if [ "$failures" -ge "$failures_before_restart" ]; then
        restarts=$((restarts + 1))
        if [ "$restarts" -gt "$max_restarts" ]; then
            announce "state=restart-limit restarts=$restarts"
            # Only opt in to a disruptive recovery on an unattended board.
            # The normal shutdown helper refuses to reboot on sync failure.
            if [ "${ASTERINAS_CONSOLE_WATCHDOG_REBOOT:-0}" = 1 ]; then
                ASTERINAS_SAFE_REBOOT_MANUAL=1 /usr/lib/asterinas/megrez-safe-reboot ||
                    announce "state=reboot-refused"
            fi
            restarts=0
        else
            announce "state=restart attempt=$restarts detail=$state"
            timeout 15 systemctl restart "$unit" 2>&1
        fi
        failures=0
    fi
    sleep "$interval"
done
