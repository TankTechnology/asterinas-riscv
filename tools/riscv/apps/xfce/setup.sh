#!/bin/bash
# SPDX-License-Identifier: MPL-2.0
# Install a user profile without replacing the system login session.
set -euo pipefail
(( EUID != 0 ))
umask 077
src=$(cd -- "$(dirname -- "$0")" && pwd)
cfg=${XDG_CONFIG_HOME:-$HOME/.config}
data=${XDG_DATA_HOME:-$HOME/.local/share}
tools=(
    xdotool flock lxpanel lxpanelctl notify-send python3 update-desktop-database
    thunar xfce4-panel xfce4-terminal xfce4-settings-manager xfce4-taskmanager
    xfsettingsd xfce4-popup-whiskermenu
)
for exe in "${tools[@]}"; do
    command -v "$exe" >/dev/null || { echo "缺少运行程序 $exe" >&2; exit 1; }
done
xml=$cfg/xfce4/xfconf/xfce-perchannel-xml
mkdir -p "$xml" "$data/applications" "$HOME/.local/bin"
# Respect local defaults, including desktop-specific overrides.
python3 -IB - "$cfg" "$data" <<'PY'
import configparser
import sys
from pathlib import Path
try:
    from gi.repository import GioUnix
except ImportError:
    from gi.repository import Gio as GioUnix

config, data = map(Path, sys.argv[1:])
local = set()
for base in (config, data / "applications"):
    for path in base.glob("*mimeapps.list"):
        prefs = configparser.ConfigParser(strict=False, interpolation=None)
        prefs.read(path)
        local.update(prefs["Default Applications"] if prefs.has_section("Default Applications") else ())
apps = {
    "firefox-esr": ["text/html", "application/xhtml+xml", "x-scheme-handler/http", "x-scheme-handler/https"],
    "atril": ["application/pdf"],
    "xarchiver": ["application/zip"],
    "org.xfce.ristretto": ["image/png", "image/jpeg"],
    "org.xfce.mousepad": ["text/plain"],
    "libreoffice-writer": ["application/vnd.oasis.opendocument.text", "application/vnd.openxmlformats-officedocument.wordprocessingml.document"],
    "libreoffice-calc": ["application/vnd.oasis.opendocument.spreadsheet", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"],
    "libreoffice-impress": ["application/vnd.oasis.opendocument.presentation", "application/vnd.openxmlformats-officedocument.presentationml.presentation"],
    "thunar": ["inode/directory"],
}
handlers = {name: GioUnix.DesktopAppInfo.new(name + ".desktop") for name in apps}
missing = [name for name, app in handlers.items() if not app]
if missing:
    raise SystemExit("缺少桌面应用 " + ", ".join(missing))
for name, types in apps.items():
    app = handlers[name]
    for mime in types:
        if mime not in local and not app.set_as_default_for_type(mime):
            raise SystemExit("无法设置默认程序 " + mime)
PY
if [[ ! -e "$xml/xfce4-panel.xml" && ! -L "$xml/xfce4-panel.xml" ]]; then
    install -m 600 "$src/panel.xml" "$xml/xfce4-panel.xml"
fi
for tool in megrez-panel megrez-status megrez-open; do
    install -m 700 "$src/$tool" "$HOME/.local/bin/$tool"
done
for entry in panel status open; do
    name='星绽 · 系统状态'
    icon=utilities-system-monitor
    if [[ "$entry" == panel ]]; then
        name='星绽 · 切换 XFCE 面板'
        icon=preferences-desktop
    elif [[ "$entry" == open ]]; then
        name="星绽 · 打开文件"
        icon=document-open
    fi
    file=$(mktemp "$data/applications/.megrez-$entry.XXXXXXXX")
    cat >"$file" <<EOF
[Desktop Entry]
Type=Application
Name=$name
Icon=$icon
Exec="$HOME/.local/bin/megrez-$entry"
Terminal=false
Categories=System;
EOF
    mv -fT "$file" "$data/applications/megrez-$entry.desktop"
done
update-desktop-database "$data/applications"
