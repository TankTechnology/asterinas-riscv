#!/bin/bash
# SPDX-License-Identifier: MPL-2.0
# Install on an expanded Debian desktop, outside the signed base image.
set -euo pipefail
packages=(libreoffice-{writer,calc,impress,draw,math,gtk3,l10n-zh-cn})
if [[ $EUID == 0 ]]; then
    apt-get --no-remove --no-install-recommends install "${packages[@]}"
    exit
fi

# On this desktop a generic ZIP handler can claim OOXML files.
# Keep defaults explicitly set by the user.
for package in "${packages[@]}"; do
    test "$(dpkg-query -W -f='${Status}' "$package")" = 'install ok installed'
done
associate() {
    local app="libreoffice-$1.desktop" mime current
    shift
    test -r "/usr/share/applications/$app"
    for mime in "$@"; do
        if grep -qF "$mime=" "${XDG_CONFIG_HOME:-$HOME/.config}/mimeapps.list" \
            "${XDG_DATA_HOME:-$HOME/.local/share}/applications/mimeapps.list" 2>/dev/null; then
            continue
        fi
        current=$(xdg-mime query default "$mime")
        case "$current" in
            ""|xarchiver.desktop|org.xfce.mousepad.desktop)
                xdg-mime default "$app" "$mime" ;;
            "$app") ;;
            *) echo "Keeping $current for $mime" ;;
        esac
    done
}

odf=application/vnd.oasis.opendocument
ooxml=application/vnd.openxmlformats-officedocument
associate writer "$odf.text" "$ooxml.wordprocessingml.document" application/msword
associate calc "$odf.spreadsheet" "$ooxml.spreadsheetml.sheet" application/vnd.ms-excel
associate impress "$odf.presentation" "$ooxml.presentationml.presentation" application/vnd.ms-powerpoint
associate draw "$odf.graphics"
associate math "$odf.formula"

# Set the initial UI language for documents opened directly from PCManFM.
# Never replace an existing LibreOffice profile.
profile="${XDG_CONFIG_HOME:-$HOME/.config}/libreoffice/4/user"
if [[ ! -e $profile ]]; then
    version=$(libreoffice --version | cut -d" " -f2 | cut -d. -f1-2)
    [[ $version =~ ^[0-9]+[.][0-9]+$ ]]
    mkdir -p -m 700 "$profile"
    (
        set -o noclobber
        cat >"$profile/registrymodifications.xcu" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<oor:items xmlns:oor="http://openoffice.org/2001/registry">
  <item oor:path="/org.openoffice.Office.Linguistic/General">
    <prop oor:name="UILocale" oor:op="fuse"><value>zh-CN</value></prop>
  </item>
  <item oor:path="/org.openoffice.Office.Common/Misc">
    <prop oor:name="FirstRun" oor:op="fuse"><value>false</value></prop>
    <prop oor:name="ShowTipOfTheDay" oor:op="fuse"><value>false</value></prop>
  </item>
  <item oor:path="/org.openoffice.Setup/Product">
    <prop oor:name="ooSetupLastVersion" oor:op="fuse"><value>$version</value></prop>
  </item>
</oor:items>
EOF
    )
fi

# PCManFM requires an executable launcher on the desktop.
shortcut="$HOME/Desktop/asterinas-office.desktop"
if [[ -d $HOME/Desktop && ! -e $shortcut && ! -L $shortcut ]]; then
    set -o noclobber
    cat >"$shortcut" <<'EOF'
[Desktop Entry]
Type=Application
Name=LibreOffice 办公
Exec=libreoffice --language=zh-CN
Icon=libreoffice-startcenter
Terminal=false
Categories=Office;
EOF
    chmod u+x "$shortcut"
fi
