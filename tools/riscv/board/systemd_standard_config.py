#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Apply the idempotent standard-target systemd configuration on a Megrez rootfs."""

from __future__ import annotations

import argparse
import subprocess
from pathlib import Path

DROP_INS = {
    "asterinas-openssh.service.d/50-multi-user.conf": (
        "[Install]\nWantedBy=multi-user.target asterinas-debug-console.target\n"
    ),
    "multi-user.target.d/50-time-sync-target.conf": (
        "[Unit]\nWants=time-sync.target\n"
    ),
    "asterinas-clock-http.service.d/50-non-remain-after-exit.conf": (
        "[Service]\nRemainAfterExit=no\n"
    ),
}

DISABLED_EVIDENCE = (
    "asterinas-browser-web-evidence.service",
    "asterinas-desktop-m5-evidence.service",
    "asterinas-desktop-m5-network.service",
)

EVIDENCE_WANTS_DIRS = ("basic.target.wants", "graphical.target.wants")

TIMER_UNITS = ("asterinas-clock-http.timer", "asterinas-clock-persist.timer")


def _write_text(path: Path, content: str, mode: int = 0o644) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content)
    path.chmod(mode)


def _ensure_symlink(link: Path, target: str) -> None:
    link.parent.mkdir(parents=True, exist_ok=True)
    if link.is_symlink() or link.exists():
        link.unlink()
    link.symlink_to(target)


def _remove_symlink(path: Path) -> None:
    if path.is_symlink():
        path.unlink()


def apply_standard_systemd(root: Path, *, reload_systemd: bool = True) -> None:
    etc_systemd = root / "etc/systemd/system"

    for suffix, content in DROP_INS.items():
        _write_text(etc_systemd / suffix, content)

    old_getty_dropin = (
        etc_systemd / "serial-getty@ttyS0.service.d/10-debug-console-priority.conf"
    )
    if old_getty_dropin.exists():
        old_getty_dropin.unlink()
    getty_dropin_dir = etc_systemd / "serial-getty@ttyS0.service.d"
    if getty_dropin_dir.is_dir() and not any(getty_dropin_dir.iterdir()):
        getty_dropin_dir.rmdir()

    # ttyS0 is owned by asterinas-debug-console.service. Stock serial-getty pulls
    # dev-ttyS0.device (BindsTo) which never activates and stalls multi-user.target.
    _ensure_symlink(etc_systemd / "serial-getty@ttyS0.service", "/dev/null")

    for directory in EVIDENCE_WANTS_DIRS:
        for unit in DISABLED_EVIDENCE:
            _remove_symlink(etc_systemd / directory / unit)
    for link_name in ("ssh.service", "sshd.service"):
        _remove_symlink(etc_systemd / "multi-user.target.wants" / link_name)
    _remove_symlink(etc_systemd / "sshd.service")

    # OpenSSH runs under both the standard targets and the fallback debug target.
    for wants_dir in (
        "multi-user.target.wants",
        "asterinas-debug-console.target.wants",
    ):
        _ensure_symlink(
            etc_systemd / wants_dir / "asterinas-openssh.service",
            "../asterinas-openssh.service",
        )

    # Clock timers belong to timers.target; clock-http service itself may stay on
    # sysinit.target so its boot-time one-shot correction still runs early.
    for timer in TIMER_UNITS:
        _ensure_symlink(etc_systemd / "timers.target.wants" / timer, f"../{timer}")
        _remove_symlink(etc_systemd / "sysinit.target.wants" / timer)

    # Confirm healthy candidate boots so U-Boot's pending flag is cleared; anchor
    # boots do not carry megrez.slot_role=candidate and never clear it.
    _write_text(
        root / "usr/local/libexec/asterinas-boot-confirm",
        "#!/bin/sh\n"
        "if tr ' ' '\\n' < /proc/cmdline | grep -Fxq 'megrez.slot_role=candidate'; then\n"
        "    printf '\\000\\000\\000\\000' > /root/boot-pending.new\n"
        "    mv -f /root/boot-pending.new /root/boot-pending\n"
        "    sync\n"
        "    touch /run/asterinas-boot-confirmed\n"
        "fi\n",
        mode=0o755,
    )
    _write_text(
        etc_systemd / "asterinas-boot-confirm.service",
        "[Unit]\n"
        "Description=Confirm healthy candidate boot by clearing boot-pending flag\n"
        "After=local-fs.target asterinas-openssh.service\n"
        "Wants=asterinas-openssh.service\n"
        "ConditionPathExists=/root/boot-pending\n\n"
        "[Service]\n"
        "Type=oneshot\n"
        "ExecStart=/usr/local/libexec/asterinas-boot-confirm\n"
        "RemainAfterExit=yes\n\n"
        "[Install]\n"
        "WantedBy=multi-user.target\n",
    )
    _ensure_symlink(
        etc_systemd / "multi-user.target.wants/asterinas-boot-confirm.service",
        "../asterinas-boot-confirm.service",
    )

    if reload_systemd and root == Path("/"):
        subprocess.run(["systemctl", "daemon-reload"], check=True)
        subprocess.run(["systemctl", "reset-failed"], check=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path("/"))
    parser.add_argument("--no-reload", action="store_true")
    args = parser.parse_args()
    apply_standard_systemd(args.root, reload_systemd=not args.no_reload)
    print(f"Applied standard systemd configuration under {args.root}")


if __name__ == "__main__":
    main()
