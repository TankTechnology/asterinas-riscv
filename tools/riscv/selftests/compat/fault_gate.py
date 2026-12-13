#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0

"""Exercise the four historical filesystem fixtures on disposable QEMU disks."""

import argparse
import hashlib
import json
from pathlib import Path
import signal
import subprocess as sp
import tempfile
import time

CUTS = {
    "nested": ("nested", "/new/sub/payload"),
    "retry": ("nested", "/new/sub/payload"),
    "file": ("file_fsync", "/asterinas_durability_cut.tmp"),
    "directory": ("directory_fsync", "/asterinas_durability_cut"),
    "after_sync": ("after_sync", "/asterinas_after_sync_cut/payload"),
}
ERRORS = {
    "retry": "EXT2_RETRY",
    "flush": "EXT2_FLUSH",
    "msync": "EXT2_MSYNC",
    "exfat-fsync": "EXFAT_FSYNC",
    "exfat-syncfs": "EXFAT_SYNCFS",
}


def run(*args):
    return sp.run(args, stdout=sp.PIPE, stderr=sp.PIPE, timeout=30)


def boot(case, root, disk, args):
    drive = disk.name
    if case in ERRORS:
        config = root / "fault.conf"
        config.write_text('[inject-error]\nevent = "flush_to_disk"\nerrno = "5"\nonce = "on"\n')
        drive = f"blkdebug:{config.name}:{drive}"
    cmd = [
        "qemu-system-riscv64", "-machine", "virt", "-smp", "4", "-m", "768M",
        "-cpu", "rv64,svpbmt=true,zkr=true,sstc=false,svadu=false,svade=true",
        "-nographic", "-nic", "none", "-monitor", "none", "-no-reboot",
        "-kernel", args.kernel, "-initrd", args.initrd,
        "-drive", f"if=none,id=test,file={drive},format=raw,cache=writethrough",
        "-device", "virtio-blk-device,drive=test",
        "-append", f"console=ttyS0 loglevel=warn init=/init storage_case={case}",
    ]
    log = args.out / f"{case}.log"
    cut = case in CUTS
    marker = "STORAGE_GATE_PASS"
    if cut:
        marker = "ASTERINAS_EXT2_CUT_READY stage=" + CUTS[case][0]
    with log.open("xb") as output, sp.Popen(
        cmd, cwd=root, stdin=sp.DEVNULL, stdout=output, stderr=sp.STDOUT
    ) as vm:
        try:
            deadline = time.monotonic() + 90
            while vm.poll() is None:
                text = log.read_text(errors="replace")
                if cut and marker in text.splitlines():
                    vm.kill()
                    break
                if "Uncaught panic" in text or time.monotonic() > deadline:
                    raise RuntimeError(f"{case}: guest stopped making progress")
                time.sleep(0.05)
            code = vm.wait(timeout=10)
        finally:
            if vm.poll() is None:
                vm.kill()
    text = log.read_text(errors="replace")
    lines = text.splitlines()
    passed = (
        code == (-signal.SIGKILL if cut else 0)
        and lines.count(marker) == 1
        and lines.count("STORAGE_GATE_START " + case) == 1
        and "STORAGE_GATE_FAIL" not in text
        and "Uncaught panic" not in text
    )
    if not cut:
        passed &= lines.count("STORAGE_GATE_STATUS 0") == 1
    if case in ERRORS:
        passed &= lines.count(f"ASTERINAS_{ERRORS[case]}_EIO_OK errno=5") == 1
    result = {"case": case, "exit": code, "guest_ok": passed}
    check = run("fsck.exfat", "-n", disk) if case.startswith("exfat-") else run("e2fsck", "-fn", disk)
    (args.out / f"{case}.fsck").write_bytes(check.stdout + check.stderr)
    result["fsck"] = check.returncode
    passed &= check.returncode == 0
    if cut:
        expected = (b"renamed file survived sync\n" if case == "after_sync"
                    else b"asterinas-durability-cut-v1\n")
        payload = run("debugfs", "-R", "cat " + CUTS[case][1], disk)
        result["payload_ok"] = payload.returncode == 0 and payload.stdout == expected
        passed &= result["payload_ok"]
    result["passed"] = passed
    print(json.dumps(result), flush=True)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("kernel", "initrd", "out"):
        parser.add_argument("--" + name, required=True, type=lambda p: Path(p).resolve())
    args = parser.parse_args()
    args.out.mkdir()
    results = []
    manifest = {k: hashlib.sha256(getattr(args, k).read_bytes()).hexdigest()
                for k in ("kernel", "initrd")}
    for case in [*(CUTS | ERRORS), "unlinked", "exfat-alias", "exfat-clean"]:
        with tempfile.TemporaryDirectory(dir=args.out) as folder:
            root = Path(folder)
            disk = root / "disk.img"
            exfat = case.startswith("exfat-")
            with disk.open("xb") as f:
                f.truncate((64 if exfat else 128) << 20)
            if exfat:
                run("mkfs.exfat", disk).check_returncode()
            else:
                run("mke2fs", "-q", "-t", "ext2", "-b", "4096", "-F",
                    "-O", "^resize_inode,^dir_index", disk).check_returncode()
            results.append(boot(case, root, disk, args))
            if case == "exfat-clean":
                results.append(boot("exfat-verify", root, disk, args))
    manifest["results"] = results
    (args.out / "summary.json").write_text(json.dumps(manifest, indent=2) + "\n")
    return int(not all(r["passed"] for r in results))


if __name__ == "__main__":
    raise SystemExit(main())
