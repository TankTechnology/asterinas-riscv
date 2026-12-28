#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
# Status: manual -- QEMU ext4 journal power-cut gate (`rt journal-crash`); documented in the RISC-V README.

"""Replay ext4 JBD2 transactions after simulated hard power cuts at four stages.

Uses the kernel's built-in `asterinas.ext4_fault_stage=1..4` fault injection to
stop at descriptor write, journal publication, before home flush, and before
checkpoint. At each stage QEMU is SIGKILLed immediately when the stop marker
appears, then rebooted so `-t ext4` mount replays the journal. One transaction
both unlinks an existing file and creates/writes a new file so replay atomicity
is verified along with exact payload contents and offline `e2fsck -fn`.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import shutil
import subprocess
import sys
import time
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[3]
INIT_SOURCE = Path(__file__).with_name("ext4_journal_crash_init.c")
KEEP_CONTENT = "KEEP_BASELINE_42\n"
RECOVER_CONTENT = "RECOVER_PAYLOAD_v1\n"
AFTER_REPLAY_CONTENT = "AFTER_REPLAY_OK\n"
STAGES = {
    1: "after_descriptor_before_publish",
    2: "after_journal_commit_publish",
    3: "before_home_block_flush",
    4: "before_journal_checkpoint",
}
FAULT_MARKER_FMT = "ASTERINAS_EXT4_FAULT_STOP stage={}"


class GateError(RuntimeError):
    """A guest stage or its evidence failed validation."""


def build_qemu_command(
    kernel: Path,
    initramfs: Path,
    image: Path,
    fault_stage: int | None = None,
    loglevel: int = 4,
) -> list[str]:
    append = f"console=ttyS0 loglevel={loglevel} init=/init"
    if fault_stage is not None:
        append += f" asterinas.ext4_fault_stage={fault_stage}"
    return [
        "qemu-system-riscv64",
        "-machine", "virt",
        "-cpu", "rv64,sv48=true,svpbmt=true,zkr=true,svadu=false,svade=true",
        "-m", "2G",
        "-smp", "4",
        "-nographic",
        "-monitor", "none",
        "-kernel", str(kernel),
        "-initrd", str(initramfs),
        "-append", append,
        "-drive", f"if=none,format=raw,id=x0,file={image}",
        "-device", "virtio-blk-device,drive=x0",
    ]


def evaluate_recovery(
    stage: int,
    guest_log: str,
    fsck_rc: int,
    after_payload: str,
    recover_payload: str | None,
) -> dict[str, object]:
    if fsck_rc != 0:
        raise GateError(f"stage {stage}: post-recovery e2fsck -fn exited {fsck_rc}")
    if after_payload != AFTER_REPLAY_CONTENT:
        raise GateError(f"stage {stage}: post-replay write mismatch: {after_payload!r}")
    if "JOURNAL_VERIFY_OK" not in guest_log or "JOURNAL_KEEP_OK" not in guest_log:
        raise GateError(f"stage {stage}: guest verification markers missing")
    if stage == 1:
        if recover_payload is not None or "JOURNAL_TXN_UNCOMMITTED_OK" not in guest_log:
            raise GateError("stage 1: unpublished transaction was unexpectedly visible")
    else:
        if recover_payload != RECOVER_CONTENT or "JOURNAL_TXN_COMMITTED_EXACT" not in guest_log:
            raise GateError(f"stage {stage}: committed transaction not recovered exactly")
    return {
        "stage": stage,
        "name": STAGES[stage],
        "committed_txn_replayed": stage != 1,
        "e2fsck_exit": fsck_rc,
    }


def compile_init(work: Path) -> Path:
    out = work / "init"
    subprocess.run(
        [
            "riscv64-linux-gnu-gcc",
            "-nostdlib", "-static", "-fno-builtin", "-fno-pie", "-no-pie",
            "-O2", "-Wall", "-Wextra", "-Werror", "-Wl,-e,_start",
            str(INIT_SOURCE), "-o", str(out),
        ],
        check=True,
        timeout=60,
    )
    return out


def make_initramfs(
    work: Path, init_bin: Path, mode: str, fs_type: str = "ext4"
) -> Path:
    root = work / f"root-{mode}"
    if root.exists():
        shutil.rmtree(root)
    for sub in ("mnt", "dev"):
        (root / sub).mkdir(parents=True, exist_ok=True)
    shutil.copy2(init_bin, root / "init")
    (root / "mode").write_text(mode)
    (root / "fstype").write_text(fs_type)
    names = b"\0".join(
        str(p.relative_to(root)).encode() for p in sorted(root.rglob("*"))
    ) + b"\0"
    cp = work / f"initramfs-{mode}.cpio"
    with cp.open("wb") as stream:
        subprocess.run(
            ["cpio", "--null", "-o", "--format=newc"],
            input=names, cwd=root, stdout=stream, check=True, timeout=30,
        )
    return cp


def boot_guest(
    kernel: Path,
    image: Path,
    initramfs: Path,
    serial_log: Path,
    timeout: int,
    fault_stage: int | None = None,
    loglevel: int = 4,
) -> str | int:
    cmd = build_qemu_command(kernel, initramfs, image, fault_stage, loglevel)
    deadline = time.monotonic() + timeout
    out = bytearray()
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    try:
        while time.monotonic() < deadline:
            chunk = proc.stdout.read1(65536)
            if chunk:
                out += chunk
                serial_log.write_bytes(bytes(out))
                if fault_stage is not None:
                    marker = FAULT_MARKER_FMT.format(fault_stage).encode()
                    if marker in out:
                        proc.kill()
                        proc.wait(timeout=10)
                        serial_log.write_bytes(bytes(out))
                        return "CUT"
            if proc.poll() is not None:
                break
        serial_log.write_bytes(bytes(out))
        if proc.poll() is None:
            raise GateError(f"QEMU timed out after {timeout}s; see {serial_log}")
        return proc.returncode
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=10)


def run_gate(
    kernel: Path,
    output: Path,
    timeout: int,
    loglevel: int,
    fs_type: str = "ext4",
    extents: bool = False,
) -> dict[str, object]:
    kernel = kernel.resolve(strict=True)
    output.mkdir(parents=True, exist_ok=False)
    init_bin = compile_init(output)
    base_img = output / "clean-template.img"
    with base_img.open("wb") as f:
        f.truncate(128 * 1024 * 1024)
    features = "^ext_attr,^resize_inode,^dir_index"
    if extents:
        features = "extent," + features
    subprocess.run(
        [
            "mke2fs", "-q", "-F", "-t", "ext2", "-b", "4096", "-O",
            features, str(base_img),
        ],
        check=True, timeout=30,
    )
    subprocess.run(["tune2fs", "-j", str(base_img)], check=True, timeout=30)
    fsck0 = subprocess.run(
        ["e2fsck", "-fn", str(base_img)], capture_output=True, text=True, timeout=30
    )
    if fsck0.returncode != 0:
        raise GateError(f"fresh tuned journal image failed e2fsck: {fsck0.returncode}")

    base_cpio = make_initramfs(output / "baseline", init_bin, "base", fs_type)
    base_serial = output / "baseline-serial.log"
    base_rc = boot_guest(kernel, base_img, base_cpio, base_serial, timeout, loglevel=loglevel)
    base_log = base_serial.read_text(errors="replace")
    if base_rc != 0 or "JOURNAL_BASELINE_OK" not in base_log:
        raise GateError(f"baseline mount/write/unmount failed (rc={base_rc})")

    stage_results: list[dict[str, object]] = []
    for stage in STAGES:
        case_dir = output / f"stage-{stage}"
        case_dir.mkdir()
        img = case_dir / "disk.img"
        shutil.copy2(base_img, img)
        run_cpio = make_initramfs(case_dir / "run", init_bin, "run", fs_type)
        cut_serial = case_dir / "cut-serial.log"
        cut = boot_guest(kernel, img, run_cpio, cut_serial, timeout, fault_stage=stage, loglevel=loglevel)
        if cut != "CUT":
            raise GateError(f"stage {stage}: fault stage marker never fired (rc={cut})")

        ver_cpio = make_initramfs(case_dir / "verify", init_bin, f"verify{stage}", fs_type)
        ver_serial = case_dir / "verify-serial.log"
        ver_rc = boot_guest(kernel, img, ver_cpio, ver_serial, timeout, loglevel=loglevel)
        ver_log = ver_serial.read_text(errors="replace")
        if ver_rc != 0:
            raise GateError(f"stage {stage}: recovery boot exited {ver_rc}")

        fsck = subprocess.run(
            ["e2fsck", "-fn", str(img)], capture_output=True, text=True, timeout=60
        )
        (case_dir / "e2fsck.log").write_text(fsck.stdout + fsck.stderr)
        after = subprocess.run(
            ["debugfs", "-R", "cat /after_replay", str(img)],
            capture_output=True, text=True, timeout=30,
        )
        rec = subprocess.run(
            ["debugfs", "-R", "cat /recover_me", str(img)],
            capture_output=True, text=True, timeout=30,
        )
        recover_text = rec.stdout if rec.returncode == 0 and rec.stdout else None
        stage_results.append(
            evaluate_recovery(stage, ver_log, fsck.returncode, after.stdout, recover_text)
        )

    result: dict[str, object] = {
        "status": "passed",
        "fs_type": fs_type,
        "extents": extents,
        "kernel_sha256": hashlib.sha256(kernel.read_bytes()).hexdigest(),
        "loglevel": loglevel,
        "stages": stage_results,
    }
    (output / "result.json").write_text(json.dumps(result, indent=2) + "\n")
    return result


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--kernel",
        type=Path,
        default=REPO_ROOT / "target/osdk/aster-kernel/aster-kernel-osdk-bin.Image",
    )
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--timeout", type=int, default=60)
    parser.add_argument("--loglevel", type=int, default=4)
    parser.add_argument("--fs-type", default="ext4")
    parser.add_argument("--extents", action="store_true")
    args = parser.parse_args(argv)
    if args.timeout <= 0:
        parser.error("--timeout must be positive")
    if not 0 <= args.loglevel <= 7:
        parser.error("--loglevel must be between 0 and 7")

    try:
        result = run_gate(
            args.kernel,
            args.output_dir.resolve(),
            args.timeout,
            args.loglevel,
            args.fs_type,
            args.extents,
        )
    except (GateError, OSError, subprocess.SubprocessError) as error:
        print(f"journal-crash: FAIL: {error}", file=sys.stderr)
        return 1
    print(f"journal-crash: PASS ({len(result['stages'])} fault stages)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
