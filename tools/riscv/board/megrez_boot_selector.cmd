# SPDX-License-Identifier: MPL-2.0
# U-Boot default boot selector for Megrez (loaded from p2 /root/boot.scr).
# Sub-scripts load at 0x87b00000 so they never overwrite this script's own buffer
# (0x87000000 or 0x87500000) while it is executing. Pending flag uses four bytes
# whose all-zero vs non-all-zero value is independent of CPU endianness.
echo MEGREZ_SELECTOR_START
if ext4load mmc 1:2 0x87800000 /root/boot-pending; then
    if itest.l *0x87800000 == 0; then
        echo MEGREZ_SELECTOR_ACTIVE
        if ext4load mmc 1:2 0x87b00000 /root/boot.active.scr; then
            source 0x87b00000
            echo MEGREZ_SELECTOR_ACTIVE_RETURNED
        fi
    else
        echo MEGREZ_SELECTOR_PENDING_NONZERO_BOOT_ANCHOR
    fi
else
    echo MEGREZ_SELECTOR_PENDING_UNREADABLE_BOOT_ANCHOR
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
