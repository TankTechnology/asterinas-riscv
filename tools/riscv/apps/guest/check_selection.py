#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Exercise PCManFM navigation with an isolated runtime and libfm selection observer."""

import hashlib
import json
import os
import select
import subprocess as sp
import sys
import tempfile
import time
from pathlib import Path

from Xlib import X, display


def output(**kw):
    print(
        json.dumps(dict(at=round(time.monotonic(), 4), **kw), ensure_ascii=False),
        flush=True,
    )


def wait(predicate, timeout):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if result := predicate():
            return result
        time.sleep(0.06)
    raise TimeoutError(predicate)


def desktop():
    return sp.check_output(["pgrep", "-xu", "1000", "pcmanfm"], text=True).split()


def run(base, extension, view, pause, candidate):
    src = base / ("case-" + base.name)
    src.mkdir()
    removed = src / "00 remove"
    removed.mkdir()
    dest = src / "01 中文 folder"
    dest.mkdir()
    (dest / "marker.txt").write_text(src.name)
    (src / "02 neighbour").mkdir()
    (src / "plain file.txt").write_text("regular")
    (src / "普通文件").write_text("sample")
    for i in range(20):
        (src / f"sample {i:02}.txt").touch()
    run = base / "run"
    run.mkdir(mode=0o700)
    cfg = base / "config/pcmanfm/Night"
    cfg.mkdir(parents=True)
    (cfg / "pcmanfm.conf").write_text(
        "[ui]\nwin_width=720\nwin_height=490\nview_mode=icon\nsort=name;ascending;\n"
    )
    env = dict(
        os.environ,
        HOME=str(base),
        TMPDIR=str(base),
        XDG_RUNTIME_DIR=str(run),
        XDG_CONFIG_HOME=str(base / "config"),
        XDG_CACHE_HOME=str(base / "cache"),
        XDG_DATA_HOME=str(base / "data"),
        LC_ALL="C.UTF-8",
        GSETTINGS_BACKEND="memory",
    )
    env.pop("DBUS_SESSION_BUS_ADDRESS", None)
    old = desktop()
    assert len(old) == 1
    x = display.Display()
    root = x.screen().root

    def prop(win, k):
        v = win.get_full_property(x.intern_atom(k), X.AnyPropertyType)
        return v.value if v else None

    def title(win):
        return bytes(prop(win, "_NET_WM_NAME") or b"").decode("utf8", "replace")

    command = [
        "dbus-run-session",
        "--",
        "env",
        "GTK_MODULES=" + str(extension),
        "MEGREZ_TEST_TREE=" + str(src),
        *(["LD_LIBRARY_PATH=" + str(candidate.parent)] if candidate else []),
        "pcmanfm",
        "--profile",
        "Night",
        str(src),
    ]
    with (base / "err").open("wb") as errors:
        process = sp.Popen(command, env=env, cwd=base, stdout=sp.PIPE, stderr=errors)
    fd = process.stdout.fileno()
    pid = None
    win = None
    partial = b""
    current = None
    details = None

    def poll(timeout):
        nonlocal partial, current, pid, details
        if not select.select([fd], [], [], timeout)[0]:
            return None
        data = os.read(fd, 65536)
        if not data:
            raise RuntimeError("PCManFM terminated")
        rows = (partial + data).split(b"\n")
        partial = rows.pop()
        for line in rows:
            if not line.startswith(b"VIEW\t"):
                continue
            (
                _,
                owner,
                ts,
                mode,
                focus,
                folder,
                count,
                selected,
                rows,
                cached,
                focused,
                source,
            ) = line.decode().split("\t")
            if pid is None:
                pid = int(owner)
                assert str(pid) not in old and Path(
                    f"/proc/{pid}/exe"
                ).resolve() == Path("/usr/bin/pcmanfm")
                assert ("XDG_RUNTIME_DIR=" + str(run)).encode() in Path(
                    f"/proc/{pid}/environ"
                ).read_bytes().split(b"\0")
                libs = {
                    row.split()[-1]
                    for row in Path(f"/proc/{pid}/maps").read_text().splitlines()
                    if "libfm-gtk3.so" in row
                }
                assert len(libs) == 1
                lib = Path(libs.pop())
                digest = hashlib.sha256(lib.read_bytes()).hexdigest()
                output(pid=pid, library=str(lib), sha256=digest)
                if candidate:
                    assert (
                        lib == candidate
                        and digest
                        == "2d16a76d210b9569694b11feecb7a5203b6d280215910b96a690cdc4b1a419e4"
                    )
                else:
                    assert (
                        digest
                        == "787df1c295ef3c235dc9ee432dda97d9dbff1325ad9eeb2bca2cdcfd81e8bc71"
                    )
            assert owner == str(pid) and Path(folder).is_relative_to(src)
            state = (mode, focus, folder, int(count), selected)
            observation = {
                "rows": int(rows),
                "cached": cached,
                "focused": int(focused),
                "source": source,
            }
            if not current or state != current[1] or details != observation:
                output(observed_us=ts, state=state, **observation)
            details = observation
            current = (int(ts), state)
        return current

    def active():
        return x.create_resource_object(
            "window", int(prop(root, "_NET_ACTIVE_WINDOW")[0])
        )

    def owned(w):
        owner = prop(w, "_NET_WM_PID")
        return owner is not None and int(owner[0]) == pid

    def verify():
        assert process.poll() is None
        w = active()
        if w.id != win.id or not owned(w) or src.name not in title(w):
            output(
                unexpected_window=w.id,
                ours=owned(w),
                dialog=bool(owned(w) and "Open With" in title(w)),
            )
            raise RuntimeError("unexpected active window")
        assert current[1][2] == str(src) and details["focused"] == 1
        return w

    def snapshot(stage):
        instant = time.monotonic()
        while time.monotonic() - instant < 2.5:
            data = poll(0.25)
            if data and data[0] >= int(instant * 1000000):
                output(
                    stage=stage, window=win.id, selection=data[1][-1], focus=data[1][1]
                )
                return data[1]
        raise TimeoutError(stage)

    def key(combo):
        verify()
        output(key=combo, pid=pid, wid=win.id)
        sp.run(["xdotool", "key", combo], check=True, timeout=5)

    try:
        wait(lambda: poll(0.2), 45)
        win = active()
        verify()
        output(start=str(src), view=view, delay=pause, wid=win.id)
        first = "ctrl+4" if view == "icon" else "ctrl+1"
        key(first)
        other = "list" if view == "icon" else "icon"
        wait(lambda: poll(0.1) and current[1][0] == other, 8)
        time.sleep(1)
        key("Down")
        snapshot("prime-cursor")
        key("Home")
        wait(lambda: poll(0.1) and current[1][-2:] == (1, str(removed)), 8)
        before = snapshot("before-view-change")
        assert before[-2:] == (1, str(removed))
        key("ctrl+1" if view == "icon" else "ctrl+4")
        if pause:
            time.sleep(pause)
        wait(lambda: poll(0.12) and current[1][0] == view, 8)
        after = snapshot("before-delete")
        assert after[0] == view and after[2] == str(src)
        verify()
        removed.rmdir()
        output(deleted=str(removed))
        if pause:
            time.sleep(pause)
        snapshot("before-home")
        key("Home")
        if pause:
            time.sleep(pause)
        # Send Home without waiting for a filesystem event in the fast case.
        # Do not activate a row while the model still shows the deleted item.
        selected = snapshot("home-result")
        if details["rows"] == 25:
            output(pending_removal=True)
            wait(lambda: poll(0.1) and details["rows"] == 24, 8)
            selected = current[1]
        output(
            stage="before-return",
            window=win.id,
            selection=selected[-1],
            focus=selected[1],
            cached=details["cached"],
            rows=details["rows"],
        )
        assert details["rows"] == 24 and selected[-2:] == (1, str(dest)), selected
        assert details["cached"] == str(dest), details
        assert dest.is_dir() and not dest.is_symlink()
        key("Return")

        def arrived():
            poll(0.15)
            w = active()
            if w.id != win.id:
                output(unexpected=w.id, ours=owned(w))
                raise RuntimeError("unexpected dialog")
            return current[1][2] == str(dest) and dest.name in title(w)

        wait(arrived, 10)
        final = snapshot("after-return")
        assert (Path(final[2]) / "marker.txt").read_text() == src.name
        output(arrived=final[2])
    finally:
        if not win and process.poll() is None:
            output(startup_failure=True)
        if (
            win
            and process.poll() is None
            and owned(win)
            and (src.name in title(win) or dest.name in title(win))
        ):
            sp.run(["wmctrl", "-ic", hex(win.id)], timeout=5, check=True)
        try:
            rc = process.wait(timeout=9)
        except sp.TimeoutExpired:
            output(clean_exit=False, instance=process.pid)
            raise
        finally:
            x.close()
        output(exit=rc)
        assert rc == 0 and desktop() == old


if __name__ == "__main__":
    if not __debug__ or os.getuid() != 1000 or len(sys.argv) not in (2, 3):
        raise SystemExit("run as desktop user with selection.so [libfm-gtk3.so.4]")
    candidate = None
    if len(sys.argv) == 3:
        candidate = Path(sys.argv[2]).resolve(strict=True)
        assert candidate.name == "libfm-gtk3.so.4" and candidate.is_file()
        for path in (candidate, candidate.parent):
            assert path.stat().st_uid in (0, 1000) and not path.stat().st_mode & 0o022
    plugin = Path(sys.argv[1]).resolve(strict=True)
    assert (
        plugin.is_file()
        and plugin.stat().st_uid in (0, 1000)
        and not plugin.stat().st_mode & 0o022
    )
    assert (
        sp.check_output(["findmnt", "-nro", "FSTYPE", "-T", "/tmp"]).strip() == b"tmpfs"
    )
    for delay in (0, 0.65):
        for i in range(4):
            view = ("icon", "list")[i % 2]
            with tempfile.TemporaryDirectory(prefix="mg-fm-", dir="/tmp") as folder:
                output(trial=i + 1, view=view, delay=delay)
                run(Path(folder), plugin, view, delay, candidate)
    print("PCMANFM_SELECTION_PASS", flush=True)
