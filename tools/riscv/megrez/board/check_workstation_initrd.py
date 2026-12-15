# SPDX-License-Identifier: MPL-2.0
"""Check the packed Megrez desktop trial before staging it for a real board."""

import argparse
import gzip
import hashlib
from pathlib import Path
import stat

from tools.riscv.debian.rootfs.megrez_installer import parse_newc


def check_workstation(entries):
    """Reject a QEMU-only timer contract or an inaccessible user session."""
    files = {entry.name: entry for entry in entries}
    tools = "usr/lib/asterinas"
    session = tools + "/workstation"

    def require(name, kind, bits):
        entry = files.get(name)
        if entry is None or not kind(entry.mode) or entry.mode & bits != bits:
            raise ValueError(f"missing or inaccessible desktop entry {name}")
        if entry.mode & 0o022:
            raise ValueError(f"unexpected writable desktop entry {name}")
        return entry.data

    for path in ("usr", "usr/lib", tools, session, session + "/user"):
        require(path, stat.S_ISDIR, 0o005)
    require(session + "/desktop-m5-session", stat.S_ISREG, 0o005)
    require(session + "/user/dbus.service", stat.S_ISREG, 0o004)
    require("init", stat.S_ISREG, 0o100)
    require("sbin/e2fsck", stat.S_ISREG, 0o100)
    if b"--move-debian-root\0" not in require("init.real", stat.S_ISREG, 0o100):
        raise ValueError("stage1 is missing the move-root option")
    control = require(tools + "/physical-graphics-control", stat.S_ISREG, 0o100)
    if b"MEGREZ_TRIAL_TIMERS_RETAINED" in control:
        raise ValueError("QEMU timer retention is incompatible with physical handoff")
    for marker in (b"ASTERINAS_DESKTOP_WATCHDOG_DISARMED", b"ASTERINAS_DESKTOP_BOOT_READY"):
        if marker not in control:
            raise ValueError(f"missing readiness marker {marker.decode()}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    args = parser.parse_args()
    data = args.archive.read_bytes()
    check_workstation(parse_newc(gzip.decompress(data)))
    print("MEGREZ_WORKSTATION_STATIC_OK sha256=" + hashlib.sha256(data).hexdigest())


if __name__ == "__main__":
    main()
