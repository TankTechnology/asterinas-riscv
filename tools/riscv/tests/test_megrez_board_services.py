# SPDX-License-Identifier: MPL-2.0

"""Exercise the board-only image configuration without touching a live lease."""

from ipaddress import IPv4Address
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from tools.riscv.debian.rootfs import asterinas_dhcp_lease as dhcp

ROOTFS = Path(__file__).resolve().parents[1] / "debian/rootfs"
UUID = "12345678-1234-4123-8123-123456789abc"


class BoardImageTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.units = self.root / "etc/systemd/system"

    def build(self, *args):
        return subprocess.run(
            [
                "bash", "-ec",
                'source "$1"; directory=$(dirname "$1"); stage=$2; shift 2; parse_arguments "$@"; '
                'if ((MEGREZ_BOARD)); then configure_megrez_services "$stage"; fi; '
                'browser_web_runtime_digest "$directory"',
                "test-board-services", str(ROOTFS / "build_rootfs.sh"),
                str(self.root), *args,
            ],
            capture_output=True, text=True,
        )

    def test_board_units_and_runtime_digest(self):
        plain = self.build("--profile", "browser-web")
        self.assertEqual(plain.returncode, 0, plain.stderr)
        self.assertFalse(self.units.exists())
        board = self.build("--profile", "browser-web", "--megrez")
        self.assertEqual(board.returncode, 0, board.stderr)
        self.assertNotEqual(plain.stdout, board.stdout)
        self.assertFalse((self.units / "asterinas-data.service").exists())
        for name in ("dhcp-lease", "console-watchdog", "asterinas-clock-http",
                     "srun-portal-login.py", "srun-portal-watch"):
            self.assertEqual((self.root / "usr/lib/asterinas" / name).stat().st_mode & 0o777, 0o755)
        self.assertTrue((self.root / "usr/lib/asterinas/srun_board.py").is_file())
        self.assertFalse((self.root / "etc/asterinas/srun-portal.env").exists())
        for name in ("asterinas-clock-http", "asterinas-clock-persist"):
            timer = self.units / f"sysinit.target.wants/{name}.timer"
            self.assertTrue(timer.is_symlink())
            self.assertIn("OnUnitActiveSec=", timer.read_text())
            service = (self.units / f"{name}.service").read_text()
            self.assertIn("Type=oneshot", service)
            self.assertNotIn("RemainAfterExit=yes", service)
        self.assertIn("ConditionKernelCommandLine=megrez.clock_http=1",
                      (self.units / "asterinas-clock-http.service").read_text())
        debug = self.units / "asterinas-debug-console.target.wants"
        self.assertTrue((debug / "asterinas-console-watchdog.service").is_file())
        self.assertTrue((debug / "asterinas-desktop-m5.service").is_symlink())
        data = self.build("--profile", "browser-web", "--megrez", "--megrez-data-uuid", UUID)
        self.assertEqual(data.returncode, 0, data.stderr)
        self.assertNotEqual(board.stdout, data.stdout)
        for target in ("asterinas-debug-console", "multi-user"):
            wants = self.units / f"{target}.target.wants"
            self.assertIn("ConditionKernelCommandLine=megrez.dhcp_handoff=1",
                          (wants / "asterinas-dhcp-lease.service").read_text())
            self.assertTrue((wants / "asterinas-srun-portal.service").is_symlink())
            service = (wants / "asterinas-data.service").read_text()
            self.assertIn(UUID, service)
            self.assertIn("ConditionKernelCommandLine=asterinas.mmc_write_partition3", service)
            self.assertIn("rw,nosuid,nodev", service)
            self.assertIn("ExecStartPre=", service)
            self.assertIn("/usr/sbin/e2fsck -p /dev/mmcblk0p3", service)
            self.assertIn("/usr/sbin/e2fsck -y /dev/mmcblk0p3", service)
            self.assertIn("TimeoutStartSec=600", service)
            self.assertFalse((wants / "p3-data.service").is_symlink())

    def test_reject_invalid_combinations_before_install(self):
        for args in [
            ["--megrez"],
            ["--profile", "browser-web", "--megrez-data-uuid", UUID],
            ["--profile", "browser-web", "--megrez", "--megrez-data-uuid", UUID + "/"],
            ["--profile", "browser-web", "--megrez", "--megrez"],
        ]:
            with self.subTest(args=args):
                self.assertNotEqual(self.build(*args).returncode, 0)
                self.assertFalse(self.units.exists())


class LeaseTests(unittest.TestCase):
    config = dhcp.Configuration(
        IPv4Address("192.0.2.10"), IPv4Address("255.255.255.0"),
        IPv4Address("192.0.2.1"), bytes.fromhex("020000000001"),
    )
    server = IPv4Address("192.0.2.2")

    def reply(self, kind=5):
        data = bytearray(dhcp.make_request(self.config, b"test", True)[:240])
        data[0] = 2
        data[16:20] = self.config.address.packed
        data.extend([53, 1, kind, 54, 4, *self.server.packed, 51, 4, 0, 0, 0, 80, 255])
        return data

    def parse(self, reply):
        return dhcp.parse_reply(bytes(reply), self.config, b"test", self.server, 100)

    def test_ack_matches_handoff_and_bounds_renewal(self):
        self.assertEqual(self.parse(self.reply()), dhcp.Lease(self.server, 80, 140, 170, 180))
        for i in (4, 28, 236, 246):
            reply = self.reply()
            reply[i] ^= 1
            self.assertIsNone(self.parse(reply))
        self.assertIsNone(self.parse(self.reply()[:-1]))
        with self.assertRaises(dhcp.LeaseError):
            self.parse(self.reply(6))
        changed = self.reply()
        changed[19] += 1
        with self.assertRaises(dhcp.LeaseError):
            self.parse(changed)

    def test_renew_and_rebind_before_expiry(self):
        infinite = dhcp.Lease(self.server, dhcp.INFINITE_LEASE, 0, 0, 0)
        client = object()
        with (
            patch.object(dhcp.time, "sleep"),
            patch.object(dhcp.time, "monotonic", side_effect=[100, 140, 145, 145, 170]),
            patch.object(dhcp, "exchange", side_effect=[None, infinite]) as exchange,
            patch.object(dhcp, "report_lease") as report,
        ):
            dhcp.maintain(client, self.config, self.parse(self.reply()))
        self.assertEqual([call.args[2:] for call in exchange.call_args_list],
                         [(self.server, 145), (None, 175)])
        report.assert_called_once_with(self.config, infinite, "rebind")

class SrunPortalAutoLoginTests(unittest.TestCase):
    def load_helper(self):
        import importlib.util

        path = ROOTFS / "asterinas_srun_portal_login.py"
        spec = importlib.util.spec_from_file_location("srun_portal_login", path)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module

    def test_credential_file_must_have_both_fields_and_service_never_bakes_secrets(self):
        module = self.load_helper()
        with tempfile.TemporaryDirectory() as directory:
            env_file = Path(directory) / "srun-portal.env"
            with patch.object(module, "ENV_FILE", env_file):
                env_file.write_text('# comment\nSRUN_USER=campususer\nSRUN_PASS=pw#123\n')
                self.assertEqual(module.load_creds(), ("campususer", "pw#123"))
                env_file.write_text('SRUN_USER="campus user"\nSRUN_PASS=\'pw # 123\'\n')
                self.assertEqual(module.load_creds(), ("campus user", "pw # 123"))
                env_file.write_text('SRUN_USER=campususer\n')
                with self.assertRaises(RuntimeError):
                    module.load_creds()

        unit = (ROOTFS / "asterinas-srun-portal.service").read_text()
        self.assertIn("ConditionPathExists=/etc/asterinas/srun-portal.env", unit)
        self.assertNotIn("SRUN_PASS=", unit)
