#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Disposable Debian QEMU guest only. Run as the idle desktop user under timeout.
set -euo pipefail

[[ $(id -u) == 1000 ]]
grep -Fqw megrez.repaired_qemu=1 /proc/cmdline
[[ $(findmnt -rn -o SOURCE /) == /dev/vda ]]
export DISPLAY=:0 XDG_RUNTIME_DIR=/run/user/1000
export DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus

unique_pid() {
    local pid
    pid=$(pgrep -u 1000 -x "$1") && [[ "$pid" =~ ^[1-9][0-9]*$ ]] && echo "$pid"
}

peers() {
    unique_pid openbox && unique_pid lxpanel && unique_pid firefox-esr
}

before=$(peers)
old=$(unique_pid pcmanfm)
[[ $(readlink "/proc/$old/exe") == /usr/bin/pcmanfm ]]
tr '\0' ' ' <"/proc/$old/cmdline" | grep -Fq -- '--desktop --profile Asterinas'
[[ $(unique_pid pcmanfm) == "$old" ]]
echo "RECOVERY_INJECT pid=$old"
kill -SEGV "$old"
for _ in {1..80}; do
    if new=$(unique_pid pcmanfm) && [[ "$old" != "$new" ]]; then
        break
    fi
    sleep .25
done
[[ -n "$new" && "$old" != "$new" ]]
sleep 3
[[ $(unique_pid pcmanfm) == "$new" && $(peers) == "$before" ]]
echo "RECOVERY_REPLACEMENT pid=$new"

folder=$(mktemp -d /tmp/fixture-XXXXXXXX)
trap 'rm -rf -- "$folder"' EXIT
mkdir "$folder/000-inside"
touch "$folder"/sample-{0001..1023}.txt
check_window() {
    [[ $(xdotool getactivewindow) == "$window" ]]
    xdotool getwindowname "$window" | grep -Fq -- "$1"
}
for i in 1 2 3; do
    pcmanfm --new-win "$folder" &
    sleep 3
    window=$(xdotool getactivewindow)
    check_window "${folder##*/}"
    xdotool key Home Return
    sleep 2
    check_window 000-inside
    xdotool key alt+Left
    sleep 2
    check_window "${folder##*/}"
    xdotool key alt+F4
    sleep 2
    [[ $(unique_pid pcmanfm) == "$new" && $(peers) == "$before" ]]
    echo "PC_OK=$i"
done
echo RECOVERY_PEERS_UNCHANGED
