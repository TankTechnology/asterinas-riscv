#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
#
# Build and install the PowerVR AXM-8-256 GLES 3.2 WebRender shader shim
# into /opt/powervr-userspace/ on Milk-V Megrez.
set -eu

PVR_DIR="${PVR_DIR:-/opt/powervr-userspace}"
SRC="${1:-$(dirname "$0")/pvr_gles_shader_shim.c}"
ORIG="$PVR_DIR/libGLESv2_PVR_MESA.so"
BACKUP="$PVR_DIR/libGLESv2_PVR_MESA_real.so"
REAL="$PVR_DIR/libGLESv2_PVR_REAL.so"

if [ ! -f "$BACKUP" ]; then
    cp -a "$ORIG" "$BACKUP"
fi

python3 - "$BACKUP" "$REAL" << 'PY'
import sys
src, dst = sys.argv[1], sys.argv[2]
data = open(src, "rb").read()
needle = b"libGLESv2_PVR_MESA.so\x00"
repl = b"libGLESv2_PVR_REAL.so\x00"
if needle not in data:
    raise SystemExit("ERROR: expected DT_SONAME libGLESv2_PVR_MESA.so not found")
open(dst, "wb").write(data.replace(needle, repl, 1))
PY
chmod 755 "$REAL"

gcc -shared -fPIC -O2 \
    -Wl,-soname,libGLESv2_PVR_MESA.so \
    "$SRC" \
    -Wl,--no-as-needed "$REAL" \
    -Wl,-rpath,"$PVR_DIR" \
    -o "$ORIG.new" -ldl

mv -f "$ORIG.new" "$ORIG"
echo "INSTALLED_PVR_GLES_SHADER_SHIM_OK: $ORIG -> $REAL"
