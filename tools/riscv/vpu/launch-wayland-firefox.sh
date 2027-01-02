#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
if [ -f /etc/megrez-desktop.env ]; then
    set -a
    . /etc/megrez-desktop.env
    set +a
fi
export GTK_IM_MODULE="${GTK_IM_MODULE:-fcitx}"
export QT_IM_MODULE="${QT_IM_MODULE:-fcitx}"
export XMODIFIERS="${XMODIFIERS:-@im=fcitx}"
export DBUS_SESSION_BUS_ADDRESS="${DBUS_SESSION_BUS_ADDRESS:-unix:path=/run/user/1000/bus}"
exec /usr/local/bin/es-firefox --profile /home/asterinas/.mozilla/asterinas-browser-web https://www.baidu.com/
