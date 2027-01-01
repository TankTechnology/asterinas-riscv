#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
#
# On-board verification script for ESWIN EIC7700X Vision DSP bring-up on Megrez.
# Run inside Asterinas guest booted with: asterinas.npu=1 asterinas.dsp=1

set -eu

echo "=== 1. Kernel cmdline & device nodes ==="
cat /proc/cmdline
ls -la /dev/es-dsp* /dev/npu0 /dev/dma_heap/ 2>&1 || true

echo "=== 2. Firmware & Xtensa operator packages ==="
ls -lh /lib/firmware/eic7700_dsp_fw 2>&1 || true
ls -1 /lib/firmware/dsp_kernels/es_*.pkg.lib 2>/dev/null | head -n 20 || echo "No .pkg.lib found in /lib/firmware/dsp_kernels"

echo "=== 3. Build & run dsp_probe (with rms_norm_f16s8 hardware compute check) ==="
PROBE_SRC="${PROBE_SRC:-/root/dsp_probe.c}"
PROBE_BIN="/tmp/dsp_probe"
FIRST_OP="$(ls -1 /lib/firmware/dsp_kernels/es_*.pkg.lib 2>/dev/null | head -n 1 | sed 's|.*/es_||; s|\.pkg\.lib$||' || true)"

if [ -f "$PROBE_SRC" ] && command -v gcc >/dev/null 2>&1; then
    gcc -O2 -Wall -Wextra -o "$PROBE_BIN" "$PROBE_SRC" -lm
    if [ -f /lib/firmware/dsp_kernels/es_rms_norm_f16s8.pkg.lib ]; then
        echo "Probing all 4 DSP cores with real rms_norm_f16s8 hardware execution + CPU parity check"
        "$PROBE_BIN" --op rms_norm_f16s8 --compute
    elif [ -n "$FIRST_OP" ]; then
        echo "Probing all 4 DSP cores with operator: $FIRST_OP"
        "$PROBE_BIN" --op "$FIRST_OP"
    else
        echo "Probing all 4 DSP cores (no .pkg.lib found for LOAD_OP)"
        "$PROBE_BIN"
    fi
else
    echo "Skipping dsp_probe (place dsp_probe.c at $PROBE_SRC or install gcc)"
fi

echo "=== 4. Kernel SMMU0 / DSP / NPU telemetry ==="
dmesg | grep -E "ASTERINAS_SMMU0|ASTERINAS_DSP|ASTERINAS_NPU" | tail -n 60 || true
