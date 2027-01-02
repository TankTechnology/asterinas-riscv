#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
#
# Build and install the Megrez Firefox 153 zero-copy VC8000D VPU bridge,
# desktop smoothness profile, Weston config, and OpenSSH runtime-dir fix.
set -eu

DIR="$(cd "$(dirname "$0")" && pwd)"
VPU_DIR="${VPU_DIR:-/opt/eswin-vpu}"
FF_LIB="${FF_LIB:-/usr/lib/firefox-esr}"

mkdir -p "$VPU_DIR/usr/lib" /etc/firefox /etc/weston /etc/systemd/system/asterinas-openssh.service.d

# 1. Build VC8000D FFmpeg zero-copy shim and Firefox glxtest/v4l2test helpers
gcc -shared -fPIC -O2 "$DIR/ff_esmpp_shim.c" -o "$VPU_DIR/usr/lib/libff_esmpp_shim.so" -ldl

for helper in glxtest v4l2test; do
    if [ -f "$FF_LIB/$helper" ] && [ ! -f "$FF_LIB/$helper.orig" ]; then
        cp -a "$FF_LIB/$helper" "$FF_LIB/$helper.orig"
    fi
done
gcc -O2 "$DIR/es_glxtest.c" -o "$FF_LIB/glxtest"
gcc -O2 "$DIR/es_v4l2test.c" -o "$FF_LIB/v4l2test"
chmod 755 "$FF_LIB/glxtest" "$FF_LIB/v4l2test"

# 2. Install Firefox/mpv launchers, desktop entry, system prefs, userContent.css, and Weston config
install -m 755 "$DIR/es-firefox" /usr/local/bin/es-firefox
install -m 755 "$DIR/es-mpv" /usr/local/bin/es-mpv
mkdir -p /usr/share/applications
install -m 644 "$DIR/es-mpv.desktop" /usr/share/applications/es-mpv.desktop
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database /usr/share/applications || true
fi
if command -v xdg-mime >/dev/null 2>&1; then
    for mime in video/mp4 video/x-matroska video/webm; do
        xdg-mime default es-mpv.desktop "$mime" || true
        if id asterinas >/dev/null 2>&1; then
            su -s /bin/sh asterinas -c "xdg-mime default es-mpv.desktop $mime" || true
        fi
    done
fi
install -m 755 "$DIR/launch-wayland-firefox.sh" /usr/local/bin/launch-wayland-firefox.sh
install -m 755 "$DIR/sync-asterinas-firefox-profile.sh" /usr/local/bin/sync-asterinas-firefox-profile.sh
install -m 644 "$DIR/90-asterinas-megrez-perf.js" /etc/firefox/90-asterinas-megrez-perf.js
install -m 644 "$DIR/asterinas-megrez-userContent.css" /etc/firefox/asterinas-megrez-userContent.css
install -m 644 "$DIR/weston.ini" /etc/weston/weston.ini

# 3. Install systemd units for persistent /dev/video0 -> /dev/null and /run/sshd
install -m 644 "$DIR/es-vdec-v4l2-node.service" /etc/systemd/system/es-vdec-v4l2-node.service
install -m 644 "$DIR/60-preserve-runtime-dir.conf" /etc/systemd/system/asterinas-openssh.service.d/60-preserve-runtime-dir.conf
systemctl daemon-reload || true
systemctl enable --now es-vdec-v4l2-node.service || true

# 4. Sync desktop profile
/usr/local/bin/sync-asterinas-firefox-profile.sh || true
echo "INSTALLED_MEGREZ_BROWSER_VPU_OK"
