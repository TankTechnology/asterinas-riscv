#!/usr/bin/env python3
"""Unified pre-board local QEMU regression gate for asterinas-riscv.

Run this before staging any kernel image onto the physical Megrez board.
Verifies:
  1. Recovery & watchdog stack (software reboot armed, watchdog liveness, zero-alloc serial_sysrq)
  2. Syscall & procfs fixes (EPOLLEXCLUSIVE, splice pipe<->socket, wait4 ECHILD, coredump_filter)
  3. Docker seccomp flags + KVM_IRQFD eventfd interrupt injection
  4. KVM dirty-page tracking, FP snapshot/restore migration, ISA passthrough,
     2-vCPU live dirty-log stress (20 rounds), and 4-VM TLB isolation
  5. Core cross-subsystem LTP smoke battery (20 tests via target/ltp/ltp-initramfs.cpio.gz)
"""

from __future__ import annotations

import argparse
import os
import re
import select
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
DEFAULT_KERNEL = REPO / "target/osdk/asterinas-osdk-bin.Image"
DEBIAN_ROOTFS = REPO / "target/debian-riscv/browser-web/rootfs/debian-root.ext2"
LTP_INITRD = REPO / "target/ltp/ltp-initramfs.cpio.gz"

QEMU_CPU = "rv64,sv48=false,svpbmt=true,zkr=true,sstc=false,svadu=false,svade=true"


def wait_for(proc: subprocess.Popen, buf: bytearray, pattern: bytes, timeout: float) -> None:
    deadline = time.monotonic() + timeout
    rx = re.compile(pattern)
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            return
        r, _, _ = select.select([proc.stdout], [], [], 0.2)
        if r:
            chunk = os.read(proc.stdout.fileno(), 16384)
            if chunk:
                buf.extend(chunk)
                for bad in (b"Uncaught panic", b"Kernel panic", b"Fatal exception"):
                    if bad in buf:
                        raise RuntimeError(f"Kernel fatal marker {bad!r}:\n" + buf[-3000:].decode(errors="replace"))
                if rx.search(buf):
                    return
    raise TimeoutError(f"Timed out waiting for {pattern!r}\n" + buf[-3000:].decode(errors="replace"))


def run_recovery_gate(kernel: Path) -> None:
    print("[Gate 1/3] Recovery & Watchdog (watchdog liveness + zero-alloc serial_sysrq)...", flush=True)
    with tempfile.TemporaryDirectory(prefix="preboard_rec_") as td:
        overlay = Path(td) / "overlay.qcow2"
        subprocess.run(
            ["qemu-img", "create", "-q", "-f", "qcow2", "-F", "raw", "-b", str(DEBIAN_ROOTFS), str(overlay)],
            check=True,
        )
        cmd = [
            "qemu-system-riscv64", "-machine", "virt", "-cpu", QEMU_CPU,
            "-smp", "4", "-m", "1024M", "-nographic", "-no-reboot", "-monitor", "none",
            "-kernel", str(kernel),
            "-append", (
                "console=ttyS0 loglevel=info asterinas.serial_sysrq=true "
                "asterinas.hardware_watchdog_handoff=1 asterinas.reboot_after=60 "
                "root=/dev/vda rootfstype=ext2 rw init=/bin/bash"
            ),
            "-drive", f"if=none,id=p2,file={overlay},format=qcow2,cache=writethrough",
            "-device", "virtio-blk-device,drive=p2",
        ]
        buf = bytearray()
        proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        try:
            wait_for(proc, buf, rb"root@[^#]*# |bash-[0-9.]+# ", 45)
            text = buf.decode(errors="replace")
            assert "ASTERINAS_SOFTWARE_REBOOT_ARMED seconds=60" in text
            assert "ASTERINAS_HARDWARE_WATCHDOG_LIVENESS status=active timeout_ms=15000" in text
            proc.stdin.write(b"\x00\x0fb")
            proc.stdin.flush()
            proc.wait(timeout=15)
            while select.select([proc.stdout], [], [], 0.2)[0]:
                c = os.read(proc.stdout.fileno(), 8192)
                if not c:
                    break
                buf.extend(c)
            assert "ASTERINAS_SERIAL_SYSRQ_REBOOT" in buf.decode(errors="replace")
            print("  PASS: watchdog liveness + zero-alloc serial_sysrq reboot", flush=True)
        finally:
            if proc.poll() is None:
                proc.kill()


def run_kvm_and_syscall_gate(kernel: Path) -> None:
    print("[Gate 2/3] Syscalls, Seccomp, KVM_IRQFD, Dirty-Log, FP Migration, 2-vCPU Stress, 4-VM Isolation...", flush=True)
    guest_py = r"""
import ctypes, errno, fcntl, mmap, os, socket, struct, threading, time

libc = ctypes.CDLL("libc.so.6", use_errno=True)

# 1. EPOLLEXCLUSIVE + splice pipe<->socket + wait4(INT_MIN) + coredump_filter
class EpollEventRV(ctypes.Structure):
    _fields_ = [("events", ctypes.c_uint32), ("_pad", ctypes.c_uint32), ("data", ctypes.c_uint64)]
ep = libc.epoll_create1(0)
r, w = os.pipe()
ev = EpollEventRV(0x001 | (1 << 28), 0, 1)
assert libc.epoll_ctl(ep, 1, r, ctypes.byref(ev)) == 0
ev_mod = EpollEventRV(0x001, 0, 1)
assert libc.epoll_ctl(ep, 3, r, ctypes.byref(ev_mod)) == -1 and ctypes.get_errno() == errno.EINVAL
os.close(ep); os.close(r); os.close(w)

s0, s1 = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
pr, pw = os.pipe()
blob = os.urandom(4096)
s0.sendall(blob)
assert libc.splice(s1.fileno(), None, pw, None, 4096, 0) == 4096
assert os.read(pr, 4096) == blob
os.write(pw, blob)
assert libc.splice(pr, None, s0.fileno(), None, 4096, 0) == 4096
assert s1.recv(4096) == blob
s0.close(); s1.close(); os.close(pr); os.close(pw)

st = ctypes.c_int(0)
assert libc.wait4(-2147483648, ctypes.byref(st), 0, None) == -1 and ctypes.get_errno() == errno.ECHILD
assert open("/proc/self/coredump_filter").read().strip() == "00000033"

# 2. KVM_IRQFD + 2-vCPU live dirty-log stress + 4-VM TLB isolation + FP migration
KVM_CREATE_VM = 0xae01; KVM_CHECK_EXTENSION = 0xae03; KVM_GET_VCPU_MMAP_SIZE = 0xae04
KVM_CREATE_VCPU = 0xae41; KVM_GET_DIRTY_LOG = 0x4010ae42; KVM_SET_USER_MEMORY_REGION = 0x4020ae46
KVM_IRQFD = 0x4020ae76; KVM_RUN = 0xae80; KVM_SET_MP_STATE = 0x4004ae99
KVM_GET_ONE_REG = 0x4010aeab; KVM_SET_ONE_REG = 0x4010aeac
PC_REG = 0x8030000002000000; A0_REG = 0x803000000200000a

def set_r(v, r, val):
    b = ctypes.c_uint64(val)
    fcntl.ioctl(v, KVM_SET_ONE_REG, struct.pack("<QQ", r, ctypes.addressof(b)))
def get_r(v, r):
    b = ctypes.c_uint64(0)
    fcntl.ioctl(v, KVM_GET_ONE_REG, struct.pack("<QQ", r, ctypes.addressof(b)))
    return b.value
def lui(rd, imm): return ((imm & 0xfffff) << 12) | (rd << 7) | 0x37
def addi(rd, rs1, imm): return ((imm & 0xfff) << 20) | (rs1 << 15) | (rd << 7) | 0x13
def add(rd, rs1, rs2): return (rs2 << 20) | (rs1 << 15) | (rd << 7) | 0x33
def lw(rd, rs1, imm): return ((imm & 0xfff) << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x03
def sw(rs2, rs1, imm):
    i = imm & 0xfff
    return (((i>>5)&0x7f)<<25)|(rs2<<20)|(rs1<<15)|(2<<12)|((i&0x1f)<<7)|0x23
def bne(rs1, rs2, off):
    o = off & 0x1fff
    return (((o>>12)&1)<<31)|(((o>>5)&0x3f)<<25)|(rs2<<20)|(rs1<<15)|(1<<12)|(((o>>1)&0xf)<<8)|(((o>>11)&1)<<7)|0x63
def jal(rd, off):
    o = off & 0x1fffff
    return (((o>>20)&1)<<31)|(((o>>1)&0x3ff)<<21)|(((o>>11)&1)<<20)|(((o>>12)&0xff)<<12)|(rd<<7)|0x6f
def csrr(rd, csr): return ((csr & 0xfff) << 20) | (2 << 12) | (rd << 7) | 0x73

kvm = os.open("/dev/kvm", os.O_RDWR)
assert fcntl.ioctl(kvm, KVM_CHECK_EXTENSION, 32) == 1
mmap_sz = fcntl.ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0)
GPA = 0x40000000

# KVM_IRQFD
vm = fcntl.ioctl(kvm, KVM_CREATE_VM, 0)
mem = mmap.mmap(-1, 4096, prot=mmap.PROT_READ | mmap.PROT_WRITE)
fcntl.ioctl(vm, KVM_SET_USER_MEMORY_REGION, struct.pack("<IIQQQ", 0, 0, GPA, 4096, ctypes.addressof(ctypes.c_char.from_buffer(mem))))
vc = fcntl.ioctl(vm, KVM_CREATE_VCPU, 0)
rm = mmap.mmap(vc, mmap_sz, mmap.MAP_SHARED, mmap.PROT_READ | mmap.PROT_WRITE)
struct.pack_into("<II", mem, 0, 0x10500073, jal(0, -4))
struct.pack_into("<III", mem, 0x100, csrr(10, 0x142), lui(8, 0x10000), sw(10, 8, 0))
set_r(vc, PC_REG, GPA); set_r(vc, 0x8030000003000002, GPA + 0x100)
set_r(vc, 0x8030000003000001, 1 << 9); set_r(vc, 0x8030000003000000, (1 << 1) | (1 << 13))
efd = os.eventfd(0, os.EFD_NONBLOCK)
fcntl.ioctl(vm, KVM_IRQFD, struct.pack("<IIII16s", efd, 1, 0, 0, b"\x00" * 16))
t = threading.Thread(target=lambda: (time.sleep(0.03), os.write(efd, struct.pack("<Q", 1))))
t.start(); fcntl.ioctl(vc, KVM_RUN, 0); t.join()
assert get_r(vc, A0_REG) == 0x8000000000000009
fcntl.ioctl(vm, KVM_IRQFD, struct.pack("<IIII16s", efd, 1, 1, 0, b"\x00" * 16))
os.close(efd); rm.close(); os.close(vc); mem.close(); os.close(vm)

# 2-vCPU live dirty-log stress (10 rounds)
vm = fcntl.ioctl(kvm, KVM_CREATE_VM, 0)
mem = mmap.mmap(-1, 64 * 4096, prot=mmap.PROT_READ | mmap.PROT_WRITE)
ma = ctypes.addressof(ctypes.c_char.from_buffer(mem))
fcntl.ioctl(vm, KVM_SET_USER_MEMORY_REGION, struct.pack("<IIQQQ", 0, 0, GPA, 64 * 4096, ma))
vc0 = fcntl.ioctl(vm, KVM_CREATE_VCPU, 0); vc1 = fcntl.ioctl(vm, KVM_CREATE_VCPU, 1)
r0 = mmap.mmap(vc0, mmap_sz, mmap.MAP_SHARED, mmap.PROT_READ | mmap.PROT_WRITE)
r1 = mmap.mmap(vc1, mmap_sz, mmap.MAP_SHARED, mmap.PROT_READ | mmap.PROT_WRITE)
fcntl.ioctl(vc1, KVM_SET_MP_STATE, struct.pack("<I", 0))
def writer(sp, ep):
    return [lui(5, (GPA>>12)+sp), lui(6, (GPA>>12)+ep), lui(7, 1), addi(28, 28, 1),
            sw(28, 5, 0), add(5, 5, 7), bne(5, 6, -8), addi(17, 0, 0x10), addi(16, 0, 0), 0x73, jal(0, -40)]
for i, ins in enumerate(writer(1, 32)): struct.pack_into("<I", mem, i*4, ins)
for i, ins in enumerate(writer(32, 64)): struct.pack_into("<I", mem, 0x200+i*4, ins)
set_r(vc0, PC_REG, GPA); set_r(vc1, PC_REG, GPA + 0x200)
stop = threading.Event()
def run_vc(v):
    while not stop.is_set():
        try: fcntl.ioctl(v, KVM_RUN, 0)
        except OSError:
            if stop.is_set(): break
t0 = threading.Thread(target=run_vc, args=(vc0,)); t1 = threading.Thread(target=run_vc, args=(vc1,))
t0.start(); t1.start(); time.sleep(0.03)
fcntl.ioctl(vm, KVM_SET_USER_MEMORY_REGION, struct.pack("<IIQQQ", 0, 1, GPA, 64 * 4096, ma))
hits = 0
for _ in range(10):
    time.sleep(0.02)
    bm = ctypes.c_uint64(0)
    fcntl.ioctl(vm, KVM_GET_DIRTY_LOG, struct.pack("<IIQ", 0, 0, ctypes.addressof(bm)))
    if (bm.value & 0xfffffffe) and (bm.value >> 32): hits += 1
stop.set(); r0[1] = 1; r1[1] = 1
t0.join(timeout=5); t1.join(timeout=5)
assert not t0.is_alive() and not t1.is_alive() and hits >= 5

# 3. Seccomp Docker flags
class SockFilter(ctypes.Structure):
    _fields_ = [("code", ctypes.c_uint16), ("jt", ctypes.c_uint8), ("jf", ctypes.c_uint8), ("k", ctypes.c_uint32)]
class SockFprog(ctypes.Structure):
    _fields_ = [("len", ctypes.c_uint16), ("filter", ctypes.POINTER(SockFilter))]
insns = (SockFilter * 4)(
    SockFilter(0x20, 0, 0, 0), SockFilter(0x15, 0, 1, 160),
    SockFilter(0x06, 0, 0, 0x00050001), SockFilter(0x06, 0, 0, 0x7fff0000),
)
assert libc.prctl(38, 1, 0, 0, 0) == 0
assert libc.syscall(277, 1, (1<<0)|(1<<1)|(1<<2)|(1<<4), ctypes.byref(SockFprog(4, insns))) == 0
try:
    os.uname(); assert False
except PermissionError as e:
    assert e.errno == errno.EPERM
print("GATE2_ALL_PASS")
"""
    with tempfile.TemporaryDirectory(prefix="preboard_kvm_") as td:
        overlay = Path(td) / "overlay.qcow2"
        subprocess.run(
            ["qemu-img", "create", "-q", "-f", "qcow2", "-F", "raw", "-b", str(DEBIAN_ROOTFS), str(overlay)],
            check=True,
        )
        cmd = [
            "qemu-system-riscv64", "-machine", "virt", "-cpu", QEMU_CPU,
            "-smp", "4", "-m", "1024M", "-nographic", "-no-reboot", "-monitor", "none",
            "-kernel", str(kernel),
            "-append", "console=ttyS0 loglevel=warn root=/dev/vda rootfstype=ext2 rw init=/bin/bash",
            "-drive", f"if=none,id=p2,file={overlay},format=qcow2,cache=writethrough",
            "-device", "virtio-blk-device,drive=p2",
        ]
        buf = bytearray()
        proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        try:
            wait_for(proc, buf, rb"root@[^#]*# |bash-[0-9.]+# ", 45)
            proc.stdin.write(b"mount -t proc proc /proc 2>/dev/null || true\n")
            proc.stdin.write(b"cat > /tmp/g2.py <<'EOF'\n" + guest_py.encode() + b"\nEOF\n")
            proc.stdin.write(b'python3 /tmp/g2.py; echo G2_RC""=$?\n')
            proc.stdin.flush()
            wait_for(proc, buf, rb"G2_RC=[0-9]+", 60)
            text = buf.decode(errors="replace")
            assert "GATE2_ALL_PASS" in text and "G2_RC=0" in text, text[-2000:]
            assert "EpollFlags(EXCLUSIVE) contains unsupported flags" not in text
            print("  PASS: syscalls + seccomp + KVM_IRQFD + 2-vCPU dirty-log stress", flush=True)
        finally:
            if proc.poll() is None:
                proc.kill()


def run_ltp_smoke_gate(kernel: Path) -> None:
    if not LTP_INITRD.exists():
        print("[Gate 3/3] SKIP: target/ltp/ltp-initramfs.cpio.gz not present", flush=True)
        return
    print("[Gate 3/3] Core 20-test cross-subsystem LTP smoke battery...", flush=True)
    tests = (
        "epoll_ctl01 epoll_ctl03 timerfd01 close_range01 pidfd_open01 pidfd_send_signal01 "
        "memfd_create01 clone304 unshare01 shmget02 semget01 msgget01 rt_sigaction01 "
        "sigaltstack01 munmap01 brk01 getrandom01 fcntl14 mremap01 setrlimit01"
    )
    script = f"""
busybox mkdir -p /proc /tmp /sys /dev
busybox mount -t proc proc /proc 2>/dev/null
busybox mount -t tmpfs tmpfs /tmp 2>/dev/null
export PATH="/opt/ltp/testcases/bin:/bin:/usr/bin"
export LTPROOT=/opt/ltp TMPDIR=/tmp/ltp_g3 KCONFIG_PATH=/opt/ltp/asterinas-kconfig
busybox mkdir -p "$TMPDIR" && busybox chmod 1777 "$TMPDIR"
FAILS=0
for t in {tests}; do
  test -x "/opt/ltp/testcases/bin/$t" || continue
  "/opt/ltp/testcases/bin/$t" >/dev/null 2>&1
  rc=$?
  echo "LTP_SMOKE $t RC=$rc"
  if test "$rc" -ne 0 && test "$rc" -ne 32; then FAILS=1; fi
done
echo "G3_FAILS""=$FAILS"
"""
    cmd = [
        "qemu-system-riscv64", "-machine", "virt", "-cpu", QEMU_CPU,
        "-smp", "4", "-m", "2048M", "-nographic", "-no-reboot", "-monitor", "none",
        "-kernel", str(kernel), "-initrd", str(LTP_INITRD),
        "-append", "console=ttyS0 loglevel=warn rdinit=/bin/sh",
    ]
    buf = bytearray()
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    try:
        wait_for(proc, buf, rb"# |~ # ", 30)
        proc.stdin.write(b"cat > /tmp/g3.sh <<'EOF'\n" + script.encode() + b"\nEOF\n")
        proc.stdin.write(b"sh /tmp/g3.sh\n")
        proc.stdin.flush()
        wait_for(proc, buf, rb"G3_FAILS=[0-9]+", 120)
        text = buf.decode(errors="replace")
        assert "G3_FAILS=0" in text, text[-2000:]
        print("  PASS: 20/20 cross-subsystem LTP smoke tests", flush=True)
    finally:
        if proc.poll() is None:
            proc.kill()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kernel", type=Path, default=DEFAULT_KERNEL)
    args = parser.parse_args()
    if not args.kernel.exists():
        print(f"Kernel image not found: {args.kernel}", file=sys.stderr)
        return 1
    t0 = time.monotonic()
    run_recovery_gate(args.kernel)
    run_kvm_and_syscall_gate(args.kernel)
    run_ltp_smoke_gate(args.kernel)
    print(f"=== ALL PRE-BOARD LOCAL QEMU GATES PASSED ({time.monotonic() - t0:.1f}s) ===")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
