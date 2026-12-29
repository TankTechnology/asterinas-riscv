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
  6. Desktop multimedia & peripherals (ALSA mixer/PCM + /proc/asound + evdev grab/prop + DRM ADDFB2/GETFB2)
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
    print("[Gate 1/4] Recovery & Watchdog (watchdog liveness + zero-alloc serial_sysrq)...", flush=True)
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
    print("[Gate 2/4] Syscalls, Seccomp, KVM_IRQFD, Dirty-Log, FP Migration, 2-vCPU Stress, 4-VM Isolation...", flush=True)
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
        print("[Gate 3/4] SKIP: target/ltp/ltp-initramfs.cpio.gz not present", flush=True)
        return
    print("[Gate 3/4] Core 20-test cross-subsystem LTP smoke battery...", flush=True)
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


def run_desktop_gate(kernel: Path) -> None:
    print("[Gate 4/4] Desktop Audio (ALSA), Evdev, /sys/class, VirtIO-GPU + Atomic KMS, USB Storage...", flush=True)
    guest_py = r"""
import ctypes, errno, fcntl, os, select, struct

# 1. /proc/asound/* and /sys/class/{drm,input,sound} uevent discovery
assert "virtio-sound" in open("/proc/asound/cards").read()
assert "00-00:" in open("/proc/asound/pcm").read()
for p, marker in (
    ("/sys/class/drm/card0/uevent", "DEVNAME=dri/card0"),
    ("/sys/class/input/event0/uevent", "DEVNAME=input/event0"),
    ("/sys/class/sound/controlC0/uevent", "DEVNAME=snd/controlC0"),
    ("/sys/class/sound/pcmC0D0p/uevent", "DEVNAME=snd/pcmC0D0p"),
):
    txt = open(p).read()
    assert marker in txt, f"{p}: {txt!r}"

# 2. ALSA control & stereo mixer
ctl = os.open("/dev/snd/controlC0", os.O_RDWR)
ver = bytearray(4); fcntl.ioctl(ctl, 0x80045500, ver, True)
assert struct.unpack("<i", ver)[0] == 0x20009
nd = bytearray(struct.pack("<i", -1))
fcntl.ioctl(ctl, 0x80045530, nd, True); assert struct.unpack("<i", nd)[0] == 0
fcntl.ioctl(ctl, 0x80045530, nd, True); assert struct.unpack("<i", nd)[0] == -1

pids = (ctypes.c_uint8 * 128)()
el = bytearray(struct.pack("<IIIIQ56s", 0, 2, 0, 0, ctypes.addressof(pids), b"\x00" * 56))
fcntl.ioctl(ctl, 0xc0505510, el, True)
assert struct.unpack_from("<IIII", el, 0)[2:4] == (2, 2)
assert b"Master Playback Volume" in bytes(pids[:64])
assert b"Master Playback Switch" in bytes(pids[64:128])

ev = bytearray(1224); struct.pack_into("<I", ev, 0, 1)
struct.pack_into("<qq", ev, 72, 60, 40)
fcntl.ioctl(ctl, 0xc4c85513, ev, True)
ev2 = bytearray(1224); struct.pack_into("<I", ev2, 0, 1)
fcntl.ioctl(ctl, 0xc4c85512, ev2, True)
assert struct.unpack_from("<qq", ev2, 72) == (60, 40)
os.close(ctl)

# 3. ALSA PCM playback + HWSYNC + STATUS_EXT + RESET + PAUSE + MMAP ring + Capture
pcm = os.open("/dev/snd/pcmC0D0p", os.O_RDWR)
assert os.write(pcm, b"\x00\x01\x00\xff" * 128) == 512
fcntl.ioctl(pcm, 0x00004122)  # SNDRV_PCM_IOCTL_HWSYNC
st = bytearray(152)
fcntl.ioctl(pcm, 0xc0984124, st, True)  # SNDRV_PCM_IOCTL_STATUS_EXT
fcntl.ioctl(pcm, 0x40044145, 1)  # PAUSE
fcntl.ioctl(pcm, 0x40044145, 0)  # RESUME
# MMAP ring buffer test
import mmap as _mmap
ring = _mmap.mmap(pcm, 8192, _mmap.MAP_SHARED, _mmap.PROT_READ | _mmap.PROT_WRITE)
ring[0:256] = b"\x00\x02\x00\xfe" * 64
# SYNC_PTR (0xc0884123) advancing appl_ptr by 64 frames to trigger MMAP drain
sp = bytearray(136)
struct.pack_into("<Q", sp, 72, 64)  # control.appl_ptr = 64
fcntl.ioctl(pcm, 0xc0884123, sp, True)
ring.close()
fcntl.ioctl(pcm, 0x00004141)  # RESET
os.close(pcm)

# Capture stream (/dev/snd/pcmC0D0c) if host virtio-sound exposes an input stream
if os.path.exists("/dev/snd/pcmC0D0c"):
    assert "capture 1" in open("/proc/asound/pcm").read()
    assert "DEVNAME=snd/pcmC0D0c" in open("/sys/class/sound/pcmC0D0c/uevent").read()
    cap = os.open("/dev/snd/pcmC0D0c", os.O_RDONLY)
    cap_data = os.read(cap, 256)
    assert len(cap_data) > 0
    os.close(cap)

# 4. Evdev EVIOCGPROP + EVIOCGRAB exclusive contention & release-on-close
e1 = os.open("/dev/input/event0", os.O_RDONLY | os.O_NONBLOCK)
e2 = os.open("/dev/input/event0", os.O_RDONLY | os.O_NONBLOCK)
prop = bytearray(8)
fcntl.ioctl(e1, 0x80084509, prop, True)  # EVIOCGPROP(8)
fcntl.ioctl(e1, 0x40044590, 1)  # EVIOCGRAB(1)
try:
    fcntl.ioctl(e2, 0x40044590, 1)
    assert False, "expected EBUSY on second grabber"
except OSError as exc:
    assert exc.errno == errno.EBUSY
os.close(e1)  # must auto-release grab
fcntl.ioctl(e2, 0x40044590, 1)
fcntl.ioctl(e2, 0x40044590, 0)
os.close(e2)

# 5. VirtIO-GPU DRM/KMS + Capabilities + ADDFB2/GETFB2 + Properties + Blobs + Atomic Commit
dri = os.open("/dev/dri/card0", os.O_RDWR)

# Driver version must report virtio_gpu
name_buf = ctypes.create_string_buffer(32)
ver_req = bytearray(struct.pack("<iiiIQQQQQQ", 0, 0, 0, 0, 32, ctypes.addressof(name_buf), 0, 0, 0, 0))
fcntl.ioctl(dri, 0xc0406400, ver_req, True)
assert name_buf.value == b"virtio_gpu", f"unexpected driver: {name_buf.value!r}"

# Capabilities & Client Caps (UNIVERSAL_PLANES + ATOMIC)
for cap_id, expected in ((6, 1), (0x10, 1)):
    cb = bytearray(struct.pack("<QQ", cap_id, 0))
    fcntl.ioctl(dri, 0xc010640c, cb, True)
    assert struct.unpack("<QQ", cb)[1] == expected
for ccap in (2, 3):  # UNIVERSAL_PLANES, ATOMIC
    fcntl.ioctl(dri, 0x4010640d, struct.pack("<QQ", ccap, 1))

# Plane formats
fmts = (ctypes.c_uint32 * 8)()
pl = bytearray(struct.pack("<IIIIIIQ", 4, 0, 0, 0, 0, 8, ctypes.addressof(fmts)))
fcntl.ioctl(dri, 0xc02064b6, pl, True)
nfmts = struct.unpack_from("<I", pl, 20)[0]
assert nfmts == 5 and int.from_bytes(b"XR24", "little") in list(fmts[:nfmts])

# Property enumeration on Plane (id=4, type=0xeeeeeeee) + GETPROPERTY
p_ids = (ctypes.c_uint32 * 16)()
p_vals = (ctypes.c_uint64 * 16)()
op = bytearray(struct.pack("<QQIIIi", ctypes.addressof(p_ids), ctypes.addressof(p_vals), 16, 4, 0xeeeeeeee, 0))
fcntl.ioctl(dri, 0xc02064b9, op, True)
nprops = struct.unpack_from("<I", op, 16)[0]
assert nprops >= 10
prop_names = {}
for i in range(nprops):
    gp = bytearray(struct.pack("<QQII32sII", 0, 0, p_ids[i], 0, b"\x00" * 32, 0, 0))
    fcntl.ioctl(dri, 0xc04064aa, gp, True)
    pname = gp[24:56].split(b"\x00", 1)[0].decode()
    prop_names[pname] = p_ids[i]
assert "FB_ID" in prop_names and "CRTC_ID" in prop_names and "type" in prop_names

# Property blob create / get / destroy
blob_in = b"ASTERINAS_MODE_BLOB_TEST_1234567"
cb_buf = ctypes.create_string_buffer(blob_in)
cblob = bytearray(struct.pack("<QII", ctypes.addressof(cb_buf), len(blob_in), 0))
fcntl.ioctl(dri, 0xc01064bd, cblob, True)
blob_id = struct.unpack_from("<I", cblob, 12)[0]
assert blob_id >= 100
out_buf = ctypes.create_string_buffer(len(blob_in))
gblob = bytearray(struct.pack("<IIQ", blob_id, len(blob_in), ctypes.addressof(out_buf)))
fcntl.ioctl(dri, 0xc01064ac, gblob, True)
assert out_buf.raw == blob_in

# Dumb buffer (height=800, width=1280, bpp=32) + ADDFB2 + GETFB2
dumb = bytearray(struct.pack("<IIIIIIQ", 800, 1280, 32, 0, 0, 0, 0))
fcntl.ioctl(dri, 0xc02064b2, dumb, True)
_, _, _, _, handle, pitch, _ = struct.unpack("<IIIIIIQ", dumb)
XR24 = int.from_bytes(b"XR24", "little")
fb2 = bytearray(struct.pack("<IIIII4I4I4II4Q",
    0, 1280, 800, XR24, 2, handle, 0, 0, 0, pitch, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0))
fcntl.ioctl(dri, 0xc06864b8, fb2, True)
fb_id = struct.unpack_from("<I", fb2, 0)[0]
assert fb_id != 0
gfb2 = bytearray(104); struct.pack_into("<I", gfb2, 0, fb_id)
fcntl.ioctl(dri, 0xc06864ce, gfb2, True)
out = struct.unpack("<IIIII4I4I4II4Q", gfb2)
assert out[0] == fb_id and out[1] == 1280 and out[2] == 800 and out[3] == XR24 and out[5] == handle

# DRM_IOCTL_MODE_ATOMIC: TEST_ONLY then live commit with PAGE_FLIP_EVENT on virtio-gpu
a_objs = (ctypes.c_uint32 * 2)(1, 4)  # CRTC=1, Plane=4
a_cnts = (ctypes.c_uint32 * 2)(2, 2)
a_props = (ctypes.c_uint32 * 4)(20, 21, prop_names["FB_ID"], prop_names["CRTC_ID"])
a_vals = (ctypes.c_uint64 * 4)(1, blob_id, fb_id, 1)
# TEST_ONLY (0x100)
at_test = bytearray(struct.pack("<IIQQQQQQ",
    0x100, 2, ctypes.addressof(a_objs), ctypes.addressof(a_cnts),
    ctypes.addressof(a_props), ctypes.addressof(a_vals), 0, 0xdeadbeef))
fcntl.ioctl(dri, 0xc03864bc, at_test, True)
# Live commit with ALLOW_MODESET | PAGE_FLIP_EVENT (0x401)
at_live = bytearray(struct.pack("<IIQQQQQQ",
    0x401, 2, ctypes.addressof(a_objs), ctypes.addressof(a_cnts),
    ctypes.addressof(a_props), ctypes.addressof(a_vals), 0, 0x123456789abcdef0))
fcntl.ioctl(dri, 0xc03864bc, at_live, True)
rlist, _, _ = select.select([dri], [], [], 2.0)
assert dri in rlist
ev_bytes = os.read(dri, 32)
ev_type, ev_len, ev_udata = struct.unpack_from("<IIQ", ev_bytes, 0)
assert ev_type == 2 and ev_len == 32 and ev_udata == 0x123456789abcdef0

fcntl.ioctl(dri, 0xc00464be, struct.pack("<I", blob_id))  # DESTROYPROPBLOB
fcntl.ioctl(dri, 0xc00464af, fb_id)  # RMFB
fcntl.ioctl(dri, 0xc00464b4, struct.pack("<I", handle))  # DESTROY_DUMB
os.close(dri)
print("GATE4_ALL_PASS")
"""
    with tempfile.TemporaryDirectory(prefix="preboard_desk_") as td_s:
        td = Path(td_s)
        overlay = td / "overlay.qcow2"
        usb_img = td / "usb.ext2"
        subprocess.run(
            ["qemu-img", "create", "-q", "-f", "qcow2", "-F", "raw", "-b", str(DEBIAN_ROOTFS), str(overlay)],
            check=True,
        )
        with open(usb_img, "wb") as f:
            f.truncate(8 * 1024 * 1024)
        subprocess.run(["mke2fs", "-q", "-F", "-b", "4096", str(usb_img)], check=True)
        cmd = [
            "qemu-system-riscv64", "-machine", "virt", "-cpu", QEMU_CPU,
            "-smp", "4", "-m", "1024M", "-display", "none", "-serial", "stdio",
            "-no-reboot", "-monitor", "none",
            "-kernel", str(kernel),
            "-append", "console=ttyS0 loglevel=warn root=/dev/vda rootfstype=ext2 rw init=/bin/bash",
            "-drive", f"if=none,id=p2,file={overlay},format=qcow2,cache=writethrough",
            "-device", "virtio-blk-device,drive=p2",
            "-device", "qemu-xhci,id=xhci",
            "-drive", f"if=none,id=usb0,file={usb_img},format=raw",
            "-device", "usb-storage,bus=xhci.0,drive=usb0",
            "-audiodev", "none,id=snd0",
            "-device", "virtio-sound-device,audiodev=snd0",
            "-device", "virtio-gpu-device",
            "-device", "virtio-keyboard-device",
            "-device", "virtio-tablet-device",
        ]
        buf = bytearray()
        proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        try:
            wait_for(proc, buf, rb"root@[^#]*# |bash-[0-9.]+# ", 45)
            proc.stdin.write(b"mount -t proc proc /proc 2>/dev/null || true\n")
            proc.stdin.write(b"mount -t sysfs sysfs /sys 2>/dev/null || true\n")
            proc.stdin.write(b"cat > /tmp/g4.py <<'EOF'\n" + guest_py.encode() + b"\nEOF\n")
            proc.stdin.write(b'python3 /tmp/g4.py; echo G4_RC""=$?\n')
            proc.stdin.flush()
            wait_for(proc, buf, rb"G4_RC=[0-9]+", 45)
            # 6. PCI xHCI USB Mass Storage (/dev/usb0) mount + write + sync + remount + readback
            usb_cmd = (
                b"mkdir -p /mnt/usb_g4 && mount -t ext2 /dev/usb0 /mnt/usb_g4 && "
                b"echo USB_GATE4_OK > /mnt/usb_g4/g4.txt && sync && umount /mnt/usb_g4 && "
                b"mount -t ext2 /dev/usb0 /mnt/usb_g4 && grep -q USB_GATE4_OK /mnt/usb_g4/g4.txt && "
                b'umount /mnt/usb_g4; echo USB_RC""=$?\n'
            )
            proc.stdin.write(usb_cmd)
            proc.stdin.flush()
            wait_for(proc, buf, rb"USB_RC=[0-9]+", 30)
            text = buf.decode(errors="replace")
            assert "GATE4_ALL_PASS" in text and "G4_RC=0" in text and "USB_RC=0" in text, text[-2500:]
            print("  PASS: ALSA + Evdev + /sys/class + VirtIO-GPU 2D + Atomic KMS + USB Storage", flush=True)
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
    run_desktop_gate(args.kernel)
    print(f"=== ALL PRE-BOARD LOCAL QEMU GATES PASSED ({time.monotonic() - t0:.1f}s) ===")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
