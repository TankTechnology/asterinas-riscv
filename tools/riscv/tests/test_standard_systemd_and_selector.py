# SPDX-License-Identifier: MPL-2.0

import tempfile
import unittest
from pathlib import Path

from tools.riscv.board.systemd_standard_config import apply_standard_systemd

REPO = Path(__file__).resolve().parents[3]


class StandardSystemdConfigTest(unittest.TestCase):
    def make_root(self, root: Path) -> None:
        systemd = root / "etc/systemd/system"
        (systemd / "multi-user.target.wants").mkdir(parents=True)
        (systemd / "basic.target.wants").mkdir(parents=True)
        (systemd / "graphical.target.wants").mkdir(parents=True)
        (systemd / "sysinit.target.wants").mkdir(parents=True)
        (systemd / "asterinas-openssh.service").write_text("[Unit]\n")
        (systemd / "multi-user.target.wants/ssh.service").symlink_to(
            "/usr/lib/systemd/system/ssh.service"
        )
        (
            systemd / "basic.target.wants/asterinas-browser-web-evidence.service"
        ).symlink_to("../asterinas-browser-web-evidence.service")
        (
            systemd / "graphical.target.wants/asterinas-desktop-m5-network.service"
        ).symlink_to("../asterinas-desktop-m5-network.service")
        (systemd / "sysinit.target.wants/asterinas-clock-http.timer").symlink_to(
            "../asterinas-clock-http.timer"
        )

    def test_applies_expected_links_and_is_idempotent(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.make_root(root)
            apply_standard_systemd(root, reload_systemd=False)
            systemd = root / "etc/systemd/system"

            self.assertFalse((systemd / "multi-user.target.wants/ssh.service").exists())
            self.assertFalse(
                (
                    systemd
                    / "basic.target.wants/asterinas-browser-web-evidence.service"
                ).is_symlink()
            )
            self.assertFalse(
                (
                    systemd
                    / "graphical.target.wants/asterinas-desktop-m5-network.service"
                ).is_symlink()
            )
            self.assertEqual(
                (systemd / "serial-getty@ttyS0.service").readlink(),
                Path("/dev/null"),
            )
            self.assertTrue(
                (
                    systemd / "multi-user.target.wants/asterinas-openssh.service"
                ).is_symlink()
            )
            self.assertTrue(
                (
                    systemd
                    / "asterinas-debug-console.target.wants/asterinas-openssh.service"
                ).is_symlink()
            )
            self.assertTrue(
                (
                    systemd / "timers.target.wants/asterinas-clock-http.timer"
                ).is_symlink()
            )
            self.assertFalse(
                (
                    systemd / "sysinit.target.wants/asterinas-clock-http.timer"
                ).is_symlink()
            )
            self.assertTrue(
                (
                    systemd / "multi-user.target.wants/asterinas-boot-confirm.service"
                ).is_symlink()
            )
            confirm = root / "usr/local/libexec/asterinas-boot-confirm"
            self.assertTrue(confirm.stat().st_mode & 0o111)
            self.assertIn("megrez.slot_role=candidate", confirm.read_text())
            self.assertIn("boot-ok", confirm.read_text())

            snapshot = sorted(
                (
                    p.relative_to(root).as_posix(),
                    p.readlink().as_posix() if p.is_symlink() else "",
                )
                for p in root.rglob("*")
            )
            apply_standard_systemd(root, reload_systemd=False)
            snapshot2 = sorted(
                (
                    p.relative_to(root).as_posix(),
                    p.readlink().as_posix() if p.is_symlink() else "",
                )
                for p in root.rglob("*")
            )
            self.assertEqual(snapshot, snapshot2)

    def test_selector_uses_non_overlapping_addresses_and_safe_fallback(self) -> None:
        text = (REPO / "tools/riscv/board/megrez_boot_selector.cmd").read_text()
        self.assertIn("ext4load mmc 1:2 0x87800000 /root/boot-ok", text)
        self.assertIn("itest.l *0x87800000 != 0", text)
        self.assertIn('setenv megrez_s "${megrez_uboot_state}"', text)
        self.assertIn("source 0x87b00000", text)
        code = "\n".join(
            line for line in text.splitlines() if not line.lstrip().startswith("#")
        )
        self.assertNotIn("0x87500000", code)
        self.assertNotIn("0x87000000", code)
        for forbidden in ("ext4write", "format", "mmc erase"):
            self.assertNotIn(forbidden, code)
        # saveenv transitions must happen before sourcing active slot.
        save_pos = code.index("saveenv")
        active_pos = code.index("/root/boot.active.scr")
        self.assertLess(save_pos, active_pos)
        anchor_pos = code.index("/root/boot.anchor.scr")
        legacy_pos = code.index("/root/boot.legacy-chain.scr")
        self.assertLess(active_pos, anchor_pos)
        self.assertLess(anchor_pos, legacy_pos)
        self.assertTrue(text.strip().endswith("exit 1"))


if __name__ == "__main__":
    unittest.main()
