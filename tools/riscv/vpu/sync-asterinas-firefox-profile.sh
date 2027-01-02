#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
#
# Sync Asterinas Weston Firefox profile prefs and userContent.css before
# launching es-firefox, preventing boot-time Xorg helpers from reverting
# gfx.webrender.software back to true while preserving existing proxy prefs.
set -eu

PROF="${1:-/home/asterinas/.mozilla/asterinas-browser-web}"
mkdir -p "$PROF/chrome"

PROXY_PREFS=""
if [ -f "$PROF/user.js" ]; then
    PROXY_PREFS=$(grep -E '^user_pref\("network\.proxy\.' "$PROF/user.js" || true)
fi

cat > "$PROF/user.js" << "UEOF"
// Auto-synced by Asterinas Weston desktop launcher (HW WebRender + VC8000D Zero-Copy)
user_pref("focusmanager.testmode", false);
user_pref("browser.pagethumbnails.capturing_disabled", true);
user_pref("browser.region.network.url", "");
user_pref("browser.topsites.contile.enabled", false);
user_pref("dom.ipc.processPrelaunch.enabled", false);
user_pref("media.rdd-process.enabled", true);
user_pref("network.captive-portal-service.enabled", false);
user_pref("network.connectivity-service.enabled", false);
user_pref("browser.download.folderList", 2);
user_pref("browser.download.dir", "/home/asterinas/Downloads");
user_pref("browser.download.useDownloadDir", true);
user_pref("browser.helperApps.neverAsk.saveToDisk", "application/octet-stream");
user_pref("remote.prefs.recommended", false);
UEOF

if [ -n "$PROXY_PREFS" ]; then
    printf '%s\n' "$PROXY_PREFS" >> "$PROF/user.js"
fi

if [ -f /etc/firefox/90-asterinas-megrez-perf.js ]; then
    sed 's/^pref(/user_pref(/' /etc/firefox/90-asterinas-megrez-perf.js >> "$PROF/user.js"
fi
if [ -f /etc/firefox/asterinas-megrez-userContent.css ]; then
    cp -f /etc/firefox/asterinas-megrez-userContent.css "$PROF/chrome/userContent.css"
fi
if [ -f "$PROF/prefs.js" ]; then
    sed -i '/gfx\.webrender\.software/d; /browser\.cache\.disk\.enable/d' "$PROF/prefs.js" || true
fi
chown asterinas:asterinas "$PROF/user.js" "$PROF/chrome" "$PROF/chrome/userContent.css" 2>/dev/null || true
