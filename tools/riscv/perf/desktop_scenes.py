#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Measure application mapping and acknowledged window moves on an idle X11 screen.

Run as the desktop user. The optional drag uses XTEST on the new terminal. Never close
a window without matching both its new XID and unique fixture title.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time

from Xlib import X, display, protocol


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--drag", action="store_true", help="use XTEST on an idle, supervised display")
    scenes = parser.add_mutually_exclusive_group()
    scenes.add_argument("--workstation", action="store_true",
                        help="measure drag, switching and directory navigation on an idle desktop")
    scenes.add_argument("--windows-only", action="store_true",
                        help="run S02, S04 and S05 without touching the desktop file manager")
    scenes.add_argument("--interleave", choices=("drag", "directory"),
                        help="one checked desktop action during S10")
    scenes.add_argument("--directory-pid", type=int,
                        help="only test directory navigation using this private PCManFM daemon")
    parser.add_argument("--rounds", type=int, choices=range(1, 6), default=4,
                        help="workstation rounds including warmup")
    args = parser.parse_args()
    if args.interleave:
        args.windows_only = args.interleave == "drag"
        args.rounds = 1
    if args.windows_only or args.interleave:
        args.workstation = True
    if args.directory_pid is not None:
        if args.directory_pid <= 1:
            parser.error("expected a private PCManFM process ID")
        cmd = Path(f"/proc/{args.directory_pid}/cmdline").read_bytes().split(b"\0")
        if Path(os.fsdecode(cmd[0])).name != "pcmanfm" or b"--daemon-mode" not in cmd:
            parser.error("expected pcmanfm --daemon-mode")
    if args.workstation or args.directory_pid:
        from workstation import boot_id, emit, snapshot

        args.drag = args.workstation
    if not os.getuid():
        raise SystemExit("run as desktop user")
    d = display.Display()
    root = d.screen().root
    atom = d.intern_atom
    clients = atom("_NET_CLIENT_LIST")
    title = atom("_NET_WM_NAME")
    active = atom("_NET_ACTIVE_WINDOW")

    def windows():
        return set(root.get_full_property(clients, X.AnyPropertyType).value)

    def checked_windows():
        current = windows()
        if not initial.issubset(current):
            raise RuntimeError("an original desktop window disappeared")
        return current

    def window(xid):
        return d.create_resource_object("window", int(xid))

    def wm(w, action, fields):
        event = protocol.event.ClientMessage(
            window=w, client_type=atom(action), data=(32, fields))
        root.send_event(event, event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask)
        d.flush()

    initial = windows()
    focus = root.get_full_property(active, X.AnyPropertyType).value[0]
    print(json.dumps(dict(display=[d.screen().width_in_pixels, d.screen().height_in_pixels],
                          entries=0 if args.windows_only else 1024, drag=args.drag,
                          moves=40 if args.drag else 0, pid=os.getpid())), flush=True)

    def launch(argv, tag, expected, known=frozenset()):
        if windows() != initial | known:
            raise RuntimeError("desktop changed")
        start = time.monotonic_ns()
        proc = subprocess.Popen(argv, stdout=subprocess.DEVNULL, stderr=None)
        try:
            while time.monotonic_ns() - start < 8_000_000_000:
                for xid in checked_windows() - initial - known:
                    w = window(xid)
                    name = w.get_full_property(title, X.AnyPropertyType)
                    if ((name and tag.encode() in name.value) or tag in (w.get_wm_name() or "")) and w.get_attributes().map_state == X.IsViewable:
                        if (w.get_wm_class() or ('', ''))[-1].lower() == expected:
                            return w, proc, (time.monotonic_ns() - start) / 1e6
                time.sleep(.005)
            raise TimeoutError((expected,proc.poll(),[window(i).get_wm_class() for i in windows()-initial]))
        except Exception:
            if expected == "xterm" and proc.poll() is None:
                proc.terminate()
            raise

    def close(w, proc):
        wm(w, "_NET_CLOSE_WINDOW", [X.CurrentTime, 2, 0, 0, 0])
        for _ in range(150):
            if w.id not in windows():
                proc.wait(timeout=3)
                return
            time.sleep(.02)
        raise TimeoutError("close")

    def move(w):
        frame = w.query_tree().parent
        x, y = frame.get_geometry().x, frame.get_geometry().y
        span = 4 if x < d.screen().width_in_pixels // 2 else -4
        # Request frame positions in both directions. Measure X11 geometry
        # acknowledgements, not physical scanout or pointer-to-photon time.
        samples = []
        for i in [*range(1, 21), *range(19, -1, -1)]:
            target = x + span * i
            start = time.monotonic_ns()
            wm(w, "_NET_MOVERESIZE_WINDOW", [1 | (3 << 8) | (2 << 12), target, y, 0, 0])
            while frame.get_geometry().x != target:
                if time.monotonic_ns() - start > 500_000_000:
                    raise TimeoutError("window manager did not acknowledge move")
                time.sleep(.001)
            samples.append((time.monotonic_ns() - start) / 1e6)
        return samples

    def drag(w):
        from Xlib.ext import xtest

        if not d.has_extension("XTEST"):
            raise RuntimeError("XTEST required for title-bar drag")
        frame = w.query_tree().parent
        g = frame.get_geometry()
        client = w.get_geometry()
        pointer = root.query_pointer()
        if frame.id == root.id or client.y < 10 or pointer.mask or windows() != initial | {w.id}:
            raise RuntimeError("no idle, decorated test window")
        start_x = g.x + g.width // 2
        start_y = g.y + client.y // 2
        if start_x + 200 >= d.screen().width_in_pixels:
            raise RuntimeError("insufficient space for drag")
        pressed = False
        samples, commits = [], []
        try:
            xtest.fake_input(d, X.MotionNotify, x=start_x, y=start_y)
            d.sync()
            if getattr(root.query_pointer().child, 'id', None) != frame.id:
                raise RuntimeError("drag would target a different frame")
            xtest.fake_input(d, X.ButtonPress, 1)
            pressed = True
            d.sync()
            # Openbox consumes the first motion to enter the move mode.
            # Establish the actual frame offset after crossing that threshold.
            for delta in (8, 16, 24):
                xtest.fake_input(d, X.MotionNotify, x=start_x + delta, y=start_y)
                d.sync()
                time.sleep(.05)
            start_x += 24
            base = frame.get_geometry().x
            if not g.x < base <= g.x + 24:
                raise RuntimeError(f"no live frame movement ({g.x}, {base})")
            prev = base
            for i in [*range(1, 21), *range(19, -1, -1)]:
                cursor = root.query_pointer()
                if cursor.root_y != start_y or cursor.root_x != start_x + prev - base:
                    raise RuntimeError("pointer moved outside drag")
                target = base + 8 * i
                if args.workstation:
                    count = submitted()
                start = time.monotonic_ns()
                xtest.fake_input(d, X.MotionNotify, x=start_x + 8 * i, y=start_y)
                d.flush()
                while frame.get_geometry().x != target:
                    if time.monotonic_ns() - start > 500_000_000:
                        raise TimeoutError((i, target, frame.get_geometry().x))
                    time.sleep(.001)
                samples.append((time.monotonic_ns() - start) / 1e6)
                if args.workstation:
                    wait_submit(count)
                    commits.append((time.monotonic_ns() - start) / 1e6)
                prev = target
        finally:
            if pressed:
                xtest.fake_input(d, X.ButtonRelease, 1)
            xtest.fake_input(d, X.MotionNotify, x=pointer.root_x, y=pointer.root_y)
            d.sync()
        return (samples, commits) if args.workstation else samples

    def submitted():
        line = Path("/proc/asterinas_drm_scanout").read_text()
        return int(dict(item.split("=") for item in line.split())["successes"])

    def wait_submit(previous):
        deadline = time.monotonic() + 1
        while submitted() <= previous:
            if time.monotonic() > deadline:
                raise TimeoutError("no DRM submission")
            time.sleep(.001)

    def switch(first, second):
        # Sample an interior pixel, away from the prompt and text cursor.
        def pixel():
            return root.get_image(370, 320, 1, 1, X.ZPixmap, 0xffffffff).data[:3]

        targets = [(first, bytes(3)), (second, bytes([255]) * 3)]
        samples = []
        for w, color in targets * 20:
            if windows() != initial | {first.id, second.id}:
                raise RuntimeError("desktop changed")
            count = submitted()
            start = time.monotonic_ns()
            wm(w, "_NET_ACTIVE_WINDOW", [2, X.CurrentTime, 0, 0, 0])
            while root.get_full_property(active, X.AnyPropertyType).value[0] != w.id or pixel() != color:
                if time.monotonic_ns() - start > 1_000_000_000:
                    raise TimeoutError("focus or pixel")
                time.sleep(.001)
            wait_submit(count)
            samples.append((time.monotonic_ns() - start) / 1e6)
        return samples

    def directory_owner(w):
        if args.directory_pid:
            pid = w.get_full_property(atom("_NET_WM_PID"), X.AnyPropertyType)
            if not pid or list(pid.value) != [args.directory_pid]:
                raise RuntimeError("unexpected file manager window owner")

    def listing(folder):
        start = time.monotonic_ns()
        w, p, mapped = launch(["pcmanfm", "--new-win", str(folder)],
                              folder.name, "pcmanfm")
        try:
            def key(*keys):
                directory_owner(w)
                if windows() != initial | {w.id} or root.get_full_property(
                        active, X.AnyPropertyType).value[0] != w.id:
                    raise RuntimeError("focus changed")
                subprocess.run(["xdotool", "key", "--delay", "12", *keys], check=True, timeout=3)

            def wait_for(name, limit):
                for _ in range(limit):
                    prop = w.get_full_property(title, X.AnyPropertyType)
                    if prop and name.encode() in prop.value:
                        return True
                    time.sleep(.01)
                return False

            attempts = 0
            for _ in range(8):
                if wait_for("000-inside", 5):
                    break
                key("Home", "Return")
                attempts += 1
                if wait_for("000-inside", 35):
                    break
            else:
                raise TimeoutError("directory navigation")
            opened = (time.monotonic_ns() - start) / 1e6
            back = time.monotonic_ns()
            key("alt+Left")
            if not wait_for(folder.name, 200):
                raise TimeoutError("back to fixture directory")
            return dict(mapped_ms=mapped, open_enter_ms=opened, retries=max(0, attempts - 1),
                        back_ms=(time.monotonic_ns() - back) / 1e6)
        finally:
            directory_owner(w)
            close(w, p)

    if args.workstation or args.directory_pid:
        with tempfile.TemporaryDirectory(dir="/dev/shm", prefix="scene-") as tmp:
            folder = Path(tmp)
            if not args.windows_only:
                for i in range(1023):
                    (folder / f"sample-{i:04d}.txt").touch()
                (folder / "000-inside").mkdir()
            try:
                for r in range(args.rounds):
                    if args.interleave == "directory":
                        start = snapshot()
                        emit("S03", start, **listing(folder))
                        if windows() != initial:
                            raise RuntimeError("directory window not restored")
                        break
                    if args.directory_pid:
                        start = snapshot()
                        emit("S03-private", start, **listing(folder))
                        time.sleep(.5)
                        if windows() != initial:
                            raise RuntimeError("desktop was not restored after navigation")
                        os.kill(args.directory_pid, 0)
                        continue
                    first, p, mapped = launch(["xterm", "-bg", "black", "-title", folder.name,
                                               "-geometry", "80x24+250+200", "-e", "sh", "-c",
                                               'printf "ready"; touch "$1"; sleep 30', "sh",
                                               str(folder / ".ready")], folder.name, "xterm")
                    try:
                        marker = folder / ".ready"
                        for _ in range(150):
                            if marker.exists():
                                break
                            time.sleep(.01)
                        marker.unlink()
                        print(json.dumps(dict(case="S02", boot_id=boot_id(), mapped_ms=mapped)),
                              flush=True)
                        time.sleep(.3)
                        start = snapshot()
                        moves, commits = drag(first)
                        emit("S04", start, ack_ms=moves, submit_ms=commits)
                        if args.interleave == "drag":
                            break
                        time.sleep(.3)
                        second, q, _ = launch(["xterm", "-bg", "white", "-title", folder.name + "2",
                                               "-geometry", "80x24+250+200", "-e", "sleep", "30"],
                                              folder.name + "2", "xterm", {first.id})
                        try:
                            time.sleep(.35)
                            start = snapshot()
                            emit("S05", start, switch_ms=switch(first, second))
                        finally:
                            close(second, q)
                    finally:
                        close(first, p)
                    time.sleep(.4)
                    if not args.windows_only:
                        start = snapshot()
                        emit("S03", start, **listing(folder))
                        time.sleep(.5)
                    if windows() != initial:
                        raise RuntimeError("desktop was not restored after navigation")
            finally:
                if focus in initial and windows() == initial:
                    wm(window(focus), "_NET_ACTIVE_WINDOW", [2, X.CurrentTime, 0, 0, 0])
            if args.interleave and windows() != initial:
                raise RuntimeError("unexpected windows after S10 action")
        d.close()
        return

    with tempfile.TemporaryDirectory(dir="/dev/shm", prefix="scene-") as tmp:
        folder = Path(tmp)
        for i in range(1024):
            (folder / f"sample-{i:04d}.txt").touch()
        try:
            for r in (1, 2, 3):
                for mode in (("on", "off") if r == 2 else ("off", "on")):
                    done = threading.Event()
                    ticks = []

                    def observe():
                        while not done.is_set():
                            with open("/proc/stat", "rb", buffering=0) as stats:
                                ticks.append(len(stats.read(4096)))
                            done.wait(.1)

                    thread = threading.Thread(target=observe)
                    if mode == "on":
                        thread.start()
                    try:
                        w, p, term = launch(["xterm", "-title", folder.name, "-geometry",
                                             "80x24+250+200", "-e", "sleep", "20"], folder.name, "xterm")
                        try:
                            time.sleep(.1)
                            times = drag(w) if args.drag else move(w)
                        finally:
                            close(w, p)
                        w, p, files = launch(["pcmanfm", "--no-desktop", "-n", tmp], folder.name, "pcmanfm")
                        time.sleep(.7)
                        close(w, p)
                    finally:
                        done.set()
                        if mode == "on":
                            thread.join()
                    if mode == "on" and (not ticks or not all(ticks)):
                        raise RuntimeError("sampling failed")
                    print(json.dumps(dict(round=r, mode=mode, xterm=term, pcmanfm=files,
                                          moves=times, samples=len(ticks))), flush=True)
                    time.sleep(.25)
        finally:
            if focus in initial and windows() == initial:
                wm(window(focus), "_NET_ACTIVE_WINDOW", [2, X.CurrentTime, 0, 0, 0])
    d.close()


if __name__ == "__main__":
    main()
