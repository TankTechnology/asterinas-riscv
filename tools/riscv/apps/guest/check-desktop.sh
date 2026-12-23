#!/bin/bash
# SPDX-License-Identifier: MPL-2.0
# Run in the ordinary desktop session. An optional reference file allows
# comparison against the defaults from the image builder.
set -euo pipefail
export LC_ALL=C
test "$(id -u)" -ne 0
reference=${1:-/etc/xdg/mimeapps.list}

for dir in "$HOME/.config" "$HOME/.local" "$HOME/.local/share"; do
    if [[ ! -d "$dir" || ! -w "$dir" ]]; then
        echo "Desktop user cannot write $dir" >&2
        exit 1
    fi
done

group=$(busctl --user call org.fcitx.Fcitx5 /controller \
    org.fcitx.Fcitx.Controller1 FullInputMethodGroupInfo s Default)
[[ "$group" == *' "Default" "pinyin" "us" '* ]]
grep -qx 'DefaultIM=pinyin' "$HOME/.config/fcitx5/profile"
grep -qx 'ActiveByDefault=True' "$HOME/.config/fcitx5/config"
echo "Pinyin is the saved and running default"

# Query system defaults without masking real user preferences on disk.
umask 077
work=$(mktemp -d /tmp/megrez-mime.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
export XDG_CONFIG_HOME="$work/config" XDG_DATA_HOME="$work/data" XDG_CACHE_HOME="$work/cache"
mkdir "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_CACHE_HOME"
default_app() {
    local output
    output=$(gio mime "$1")
    output=${output%%$'\n'*}
    if [[ "${output##* }" != "$2" ]]; then
        echo "Expected $1 to open with $2, got $output" >&2
        return 1
    fi
}

count=0
while IFS='=' read -r mime app; do
    [[ -n "$app" ]] || continue
    default_app "$mime" "${app%;}"
    count=$((count + 1))
done < "$reference"
test "$count" -gt 0
echo "Verified $count system MIME defaults"

default_app image/png org.xfce.ristretto.desktop
printf '[Default Applications]\nimage/png=firefox-esr.desktop;\n' > "$XDG_CONFIG_HOME/mimeapps.list"
default_app image/png firefox-esr.desktop
echo "Verified temporary per-user PNG override"
