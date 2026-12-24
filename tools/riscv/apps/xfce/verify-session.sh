#!/bin/bash
# SPDX-License-Identifier: MPL-2.0
# Start two test sessions on virtual displays on the board. Never send keys to :0.
set -euo pipefail
(( EUID != 0 ))
umask 077
src=$(cd -- "$(dirname -- "$0")" && pwd)
home=$(mktemp -d /tmp/megrez-xfce.XXXXXXXX)
echo "Session logs in $home"
cd "$home"
unset DISPLAY XAUTHORITY DBUS_SESSION_BUS_ADDRESS
export HOME="$home" XDG_CONFIG_HOME="$home/config" XDG_DATA_HOME="$home/data"
export XDG_RUNTIME_DIR="$home/run" XDG_CACHE_HOME="$home/cache"
export XDG_MENU_PREFIX=xfce- XDG_CURRENT_DESKTOP=XFCE LC_ALL=C.UTF-8
export GTK_USE_PORTAL=0 NO_AT_BRIDGE=1 GSETTINGS_BACKEND=memory
mkdir config data run cache
for pass in 1 2; do
    timeout -k 8 160 xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp' \
        dbus-run-session -- bash -euo pipefail -s -- "$src" "$pass" <<'SESSION'
[[ $DISPLAY =~ ^:[1-9][0-9]+$ ]]
"$1/setup.sh"
xfwm4 --compositor=off >"wm-$2.log" 2>&1 &
wm=$!
trap 'kill "$wm" 2>/dev/null || true' EXIT
sleep 2
"$HOME/.local/bin/megrez-panel" xfce
xfce4-popup-whiskermenu
sleep 2
scrot -o "menu-$2.png"
xdotool key Escape
font=/Gtk/FontName
binding='/commands/custom/<Primary><Alt>u'
if [[ "$2" == 1 ]]; then
    xfconf-query -c xsettings -p "$font" -n -t string -s 'Sans 12'
    xfconf-query -c xfce4-keyboard-shortcuts -p "$binding" -n -t string -s "touch $HOME/keyok"
    xdg-mime default org.gnome.Evince.desktop application/pdf
fi
[[ $(xfconf-query -c xsettings -p "$font") == 'Sans 12' ]]
[[ $(xfconf-query -c xfce4-keyboard-shortcuts -p "$binding") == "touch $HOME/keyok" ]]
[[ $(xdg-mime query default application/pdf) == org.gnome.Evince.desktop ]]
"$HOME/.local/bin/megrez-status" >"status-$2.log" 2>&1 &
status=$!
timeout 30 xdotool search --sync --onlyvisible --pid "$status" >/dev/null
focus=$(xdotool getactivewindow)
timeout 12 notify-send '星绽' '工作站测试'
sleep 2
[[ $(xdotool getactivewindow) == "$focus" ]]
xdotool key ctrl+alt+u
sleep 2
mv keyok "keyok-$2"
scrot -o "dashboard-$2.png"
kill "$status"
"$HOME/.local/bin/megrez-panel" classic
sleep 2
xdotool search --onlyvisible --class '^lxpanel$' >/dev/null
if xdotool search --onlyvisible --class '^xfce4-panel$'; then exit 1; fi
lxpanelctl exit
echo "XFCE_SESSION_OK $2"
SESSION
done
