#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0

set -euo pipefail

# Host-side checks for the Firefox/Asterinas workflow.  This intentionally does
# not build the kernel, start QEMU, touch binfmt, or access external websites.
# shellcheck source=../../../lib/shell.sh
_shell_self_dir=${BASH_SOURCE[0]%/*}
if [[ ${_shell_self_dir} == "${BASH_SOURCE[0]}" ]]; then _shell_self_dir=.; fi
source "${_shell_self_dir}/../../../lib/shell.sh"
unset _shell_self_dir
REPO_ROOT="$(repo_root)"
cd "${REPO_ROOT}"

python3 -m unittest \
  tools.riscv.tests.test_browser_interaction_perf \
  tools.riscv.tests.test_browser_workload_contract \
  tools.riscv.tests.test_browser_composite_capture \
  tools.riscv.tests.test_browser_composite_manifest \
  tools.riscv.tests.test_browser_system_time \
  tools.riscv.tests.test_browser_performance_provenance \
  tools.riscv.tests.test_browser_daily_use_contract \
  tools.riscv.tests.test_browser_daily_use_gate \
  tools.riscv.tests.test_browser_daily_use_upload \
  tools.riscv.tests.test_debian_browser_web \
  tools.riscv.tests.test_debian_browser_m5_runtime_gate \
  tools.riscv.tests.test_debian_dev_overlay \
  tools.riscv.tests.test_megrez_network_fixture \
  tools.riscv.tests.test_megrez_physical_graphics \
  tools.riscv.tests.test_megrez_firefox_daily_use \
  tools.riscv.tests.test_megrez_firefox_daily_use_report \
  tools.riscv.tests.test_physical_graphics_gate \
  tools.riscv.tests.test_firefox_debug_tool \
  -q

python3 -m py_compile \
  tools/riscv/debian/rootfs/firefox_debug_tool.py \
  tools/riscv/debian/rootfs/browser_composite_manifest.py \
  tools/riscv/debian/rootfs/browser_interaction_perf.py \
  tools/riscv/debian/rootfs/browser_workload_contract.py \
  tools/riscv/debian/rootfs/browser_composite_capture.py \
  tools/riscv/debian/rootfs/browser_system_time.py \
  tools/riscv/debian/rootfs/browser_daily_use_contract.py \
  tools/riscv/debian/rootfs/browser_daily_use_gate.py \
  tools/riscv/debian/rootfs/browser_daily_use_upload.py \
  tools/riscv/debian/rootfs/browser_perf_capture.py \
  tools/riscv/debian/rootfs/browser_performance_provenance.py \
  tools/riscv/debian/rootfs/browser_web_contract.py \
  tools/riscv/debian/rootfs/browser_web_marionette_gate.py \
  tools/riscv/debian/rootfs/browser_m5_marionette_gate.py \
  tools/riscv/debian/rootfs/browser_web_qemu_gate.py \
  tools/riscv/debian/rootfs/browser_web_trust_check.py \
  tools/riscv/debian/rootfs/firefox_jit_overlay.py \
  tools/riscv/megrez/desktop/megrez_physical_graphics.py \
  tools/riscv/megrez/desktop/megrez_firefox_daily_use.py \
  tools/riscv/megrez/desktop/megrez_firefox_daily_use_report.py

bash -n \
  tools/qemu_args.sh \
  tools/riscv/qemu/qemu_live_pc_sampler.sh \
  tools/riscv/qemu/qemu_system_gdb_probe.sh \
  tools/riscv/debian/rootfs/firefox_kernel_static_check.sh \
  tools/riscv/ktest/kernel_ktest.sh \
  tools/riscv/debian/rootfs/build_rootfs.sh \
  tools/riscv/debian/rootfs/browser_web_evidence.sh \
  tools/riscv/debian/rootfs/browser_web_firefox.sh \
  tools/riscv/debian/rootfs/desktop_display_provider.sh \
  tools/riscv/debian/rootfs/desktop_m3_device_access.sh \
  tools/riscv/debian/rootfs/desktop_m5_session.sh \
  tools/riscv/debian/rootfs/physical_external_services_quiesce.sh \
  tools/riscv/debian/rootfs/physical_graphics_control.sh \
  tools/riscv/debian/rootfs/firefox_gdb_probe.sh \
  tools/riscv/debian/rootfs/browser_web_timeline.sh

git diff --check

echo "FIREFOX_FAST_CHECK_PASS"
