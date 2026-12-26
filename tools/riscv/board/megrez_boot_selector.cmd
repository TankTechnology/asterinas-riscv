# SPDX-License-Identifier: MPL-2.0
# U-Boot default boot selector for Megrez (installed as p2 /root/boot.scr).
# State variable: megrez_uboot_state (persisted via U-Boot saveenv only):
#   0 = steady default: boot active slot A.
#   1 = armed trial: persist state=2 BEFORE booting A so a failed trial cannot loop.
#   2 = post-attempt check: read 4-byte /root/boot-ok; nonzero means confirmed
#       -> persist state=0 and boot A; otherwise persist state=9 and boot anchor.
#   9 = fallback lock: boot known-good anchor until next promotion arms state=1.
# Sub-scripts load at 0x87b00000 so they never overwrite this script's own buffer
# (0x87000000 or 0x87500000) while it is executing. Flag word test only checks
# zero vs nonzero, which is independent of CPU endianness.
echo MEGREZ_SELECTOR_START
setenv megrez_s "${megrez_uboot_state}"
setenv megrez_sel_boot_a 0
if test "${megrez_s}" = "1"; then
    echo MEGREZ_SELECTOR_ARM_TRY_ACTIVE
    setenv megrez_uboot_state 2
    saveenv
    setenv megrez_sel_boot_a 1
fi
if test "${megrez_s}" = "0"; then
    echo MEGREZ_SELECTOR_STEADY_ACTIVE
    setenv megrez_sel_boot_a 1
fi
if test "${megrez_s}" = "2"; then
    echo MEGREZ_SELECTOR_VERIFY_CONFIRM
    if ext4load mmc 1:2 0x87800000 /root/boot-ok; then
        if itest.l *0x87800000 != 0; then
            echo MEGREZ_SELECTOR_CONFIRMED_TO_STEADY
            setenv megrez_uboot_state 0
            saveenv
            setenv megrez_sel_boot_a 1
        fi
    fi
    if test "${megrez_uboot_state}" = "2"; then
        echo MEGREZ_SELECTOR_UNCONFIRMED_TO_ANCHOR
        setenv megrez_uboot_state 9
        saveenv
    fi
fi
if test "${megrez_sel_boot_a}" = "1"; then
    if ext4load mmc 1:2 0x87b00000 /root/boot.active.scr; then
        source 0x87b00000
        echo MEGREZ_SELECTOR_ACTIVE_RETURNED
    fi
fi
echo MEGREZ_SELECTOR_ANCHOR
if ext4load mmc 1:2 0x87b00000 /root/boot.anchor.scr; then
    source 0x87b00000
    echo MEGREZ_SELECTOR_ANCHOR_RETURNED
fi
echo MEGREZ_SELECTOR_LEGACY_CHAIN
if ext4load mmc 1:2 0x87b00000 /root/boot.legacy-chain.scr; then
    source 0x87b00000
fi
echo MEGREZ_SELECTOR_NO_KERNEL_HANDOFF
exit 1
