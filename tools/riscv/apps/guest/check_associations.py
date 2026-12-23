#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Open local GIO fixtures and check the app, window and displayed content."""

import hashlib
import json
import os
import subprocess as sp
import sys
import tempfile
import time
import zipfile
from pathlib import Path

from gi.repository import Gio
from PIL import Image, ImageDraw
from Xlib import X, display, error


def event(**kw):
    print(json.dumps({"t": round(time.monotonic(), 3), **kw}), flush=True)


def wait(check, bound=28):
    end = time.monotonic() + bound
    while time.monotonic() < end:
        if result := check():
            return result
        time.sleep(0.35)
    raise TimeoutError(check)


def data(win, k):
    value = win.get_full_property(x.intern_atom(k), X.AnyPropertyType)
    return value.value if value else None


def active_id():
    # Openbox briefly clears this property during a focus handover.
    active = data(root, "_NET_ACTIVE_WINDOW")
    return int(active[0]) if active is not None and len(active) else None


def ids():
    return set(data(root, "_NET_CLIENT_LIST"))


def owned(win, path, exe):
    pid = data(win, "_NET_WM_PID")
    name = data(win, "_NET_WM_NAME")
    if pid is None or name is None or path.name.encode() not in bytes(name):
        return False
    return (
        Path(f"/proc/{pid[0]}/exe").resolve() == exe
        and "Uid:\t1000\t1000\t" in Path(f"/proc/{pid[0]}/status").read_text()
    )


def accessibility(pid, target, title):
    import pyatspi

    desktop = pyatspi.Registry.getDesktop(0)
    for app in desktop:
        if not app or app.get_process_id() != pid:
            continue
        if title is None:
            queue = [
                item
                for item in app
                if item and item.getRoleName() in ("alert", "dialog")
            ]
        else:
            queue = [item for item in app if item and title in (item.name or "")]
        if queue:
            event(accessible_windows=len(queue), pid=pid)
        limit = 650
        while queue and limit:
            node = queue.pop()
            limit -= 1
            if target in (node.name or ""):
                event(accessible=node.getRoleName(), match=target)
                return True
            if node.childCount < 300:
                queue.extend(child for child in node if child)
    return False


def pixels(win):
    geom = win.get_geometry()
    if geom.depth != 24 or geom.width * geom.height > 5000000:
        return False
    raw = win.get_image(0, 0, geom.width, geom.height, X.ZPixmap, 0xFFFFFFFF)
    img = Image.frombytes("RGB", (geom.width, geom.height), raw.data, "raw", "BGRX")
    # Match four colored regions in their required spatial order.
    small = img.resize((80, 52))
    points = [[] for _ in colors]
    for y in range(52):
        for col in range(80):
            c = small.getpixel((col, y))
            for i, color in enumerate(colors):
                if all(abs(a - b) < 18 for a, b in zip(c, color)):
                    points[i].append((col, y))
    if min(map(len, points)) < 14:
        return False
    centers = [tuple(sum(v) / len(group) for v in zip(*group)) for group in points]
    if not all(
        centers[a][axis] + 3 < centers[b][axis]
        for a, b, axis in [(0, 1, 0), (2, 3, 0), (0, 2, 1), (1, 3, 1)]
    ):
        return False
    event(pattern_counts=list(map(len, points)))
    return True


def open_fixture(path, mime, desktop, exe, target=None):
    app = Gio.AppInfo.get_default_for_type(mime, False)
    assert app and app.get_id() == desktop, (mime, app.get_id() if app else None)
    file = Gio.File.new_for_path(str(path))
    actual = file.query_info(
        "standard::content-type", Gio.FileQueryInfoFlags.NONE, None
    ).get_content_type()
    assert actual == mime, (actual, mime)
    before = ids()

    seen = set()

    def match():
        for ident in ids() - before:
            w = x.create_resource_object("window", ident)
            try:
                if owned(w, path, exe):
                    return w
                if ident not in seen:
                    event(
                        waiting=ident,
                        name_matches=path.name.encode()
                        in bytes(data(w, "_NET_WM_NAME") or b""),
                    )
                    seen.add(ident)
            except error.BadWindow:
                # A startup window can vanish between enumeration and lookup.
                # Once a window is selected, all identity checks are mandatory.
                continue
        return None

    event(launch=desktop, path=path.name, mime=mime)
    context = None
    if isinstance(target, Path):
        # Resolve the association in the actual session. Only the new file
        # manager uses the test runtime and the private GTK observer.
        module = Path(sys.argv[2]).resolve(strict=True)
        assert module.is_file() and module.stat().st_uid in (0, 1000)
        assert not module.stat().st_mode & 0o022
        event(observer=hashlib.sha256(module.read_bytes()).hexdigest())
        old = sp.check_output(["pgrep", "-xu", "1000", "pcmanfm"]).split()
        assert len(old) == 1
        runtime = path.parent / "runtime"
        runtime.mkdir(mode=0o700)
        context = Gio.AppLaunchContext()
        for name, value in {
            "HOME": path.parent,
            "XDG_RUNTIME_DIR": runtime,
            "XDG_CACHE_HOME": path.parent / "cache",
            "XDG_CONFIG_HOME": path.parent / "config",
            "XDG_DATA_HOME": path.parent / "data",
            "GSETTINGS_BACKEND": "memory",
            "GTK_MODULES": module,
            "MEGREZ_TEST_FOLDER": path,
        }.items():
            context.setenv(name, str(value))
    assert Gio.AppInfo.launch_default_for_uri(path.as_uri(), context)
    w = wait(match, 45)
    pid = int(data(w, "_NET_WM_PID")[0])

    def guard():
        assert w.id in ids() - before and owned(w, path, exe)
        assert int(data(w, "_NET_WM_PID")[0]) == pid
        active = active_id()
        if active != w.id or w.get_attributes().map_state != X.IsViewable:
            event(blocked=True, expected=w.id, active=active)
            raise RuntimeError("lost focus")

    def ready():
        active = active_id()
        if not active or active == w.id or mime != "image/png":
            return active == w.id
        # Only dismiss Ristretto's own optional thumbnail-service warning.
        # Keep the checkbox untouched. Refuse other dialogs and focus changes.
        if active not in ids() - before:
            return False
        dialog = x.create_resource_object("window", active)

        def ours():
            parent = dialog.get_wm_transient_for()
            owner = data(dialog, "_NET_WM_PID")
            return (
                parent
                and parent.id == w.id
                and owner is not None
                and int(owner[0]) == pid
                and active_id() == dialog.id
                and owned(w, path, exe)
                and int(data(w, "_NET_WM_PID")[0]) == pid
            )

        if not ours() or not accessibility(
            pid, "thumbnailer-service can not be reached", None
        ):
            return False
        assert ours()
        event(thumbnail_warning=dialog.id, pid=pid)
        sp.run(["wmctrl", "-ic", hex(dialog.id)], check=True, timeout=5)
        wait(lambda: dialog.id not in ids(), 10)
        return False

    try:
        if mime == "image/png":
            time.sleep(2)
        wait(ready, 20)
        guard()
        event(visible=w.id, pid=pid, exe=str(exe))
        if isinstance(target, Path):
            assert str(pid).encode() not in old

            def displayed():
                guard()
                item = data(w, "_MEGREZ_FOLDER_ITEM")
                return bytes(item).decode() if item is not None else None

            item = wait(displayed, 15)
            assert item == str(target) and list(path.iterdir()) == [target]
            event(model_item=item, pid=pid)
        elif target:

            def selection():
                guard()
                return accessibility(pid, target, path.name)

            wait(selection, 22)
        else:

            def rendered():
                guard()
                return pixels(w)

            wait(rendered, 26)
        event(verified=path.name)
    finally:
        guard()
        sp.run(["wmctrl", "-ic", hex(w.id)], check=True, timeout=6)
        wait(lambda: w.id not in ids(), 18)
        event(closed=w.id)
        if isinstance(target, Path):
            wait(
                lambda: (
                    sp.check_output(["pgrep", "-xu", "1000", "pcmanfm"]).split() == old
                ),
                12,
            )
            event(original_desktop=int(old[0]))


def main():
    if not __debug__ or os.getuid() != 1000:
        raise SystemExit("requires an ordinary desktop session with assertions")
    assert (
        sp.check_output(["findmnt", "-nro", "FSTYPE", "-T", "/tmp"]).strip() == b"tmpfs"
    )
    import pyatspi

    pyatspi.Registry.getDesktop(0)
    with tempfile.TemporaryDirectory(prefix="mg-gio-", dir="/tmp") as folder:
        base = Path(folder)
        name = base.name
        marker = "content-" + name + ".txt"
        image = Image.new("RGB", (420, 300))
        draw = ImageDraw.Draw(image)
        for i, color in enumerate(colors):
            a, b = i % 2 * 210, i // 2 * 150
            draw.rectangle((a, b, a + 209, b + 149), fill=color)
        images = base / "images"
        images.mkdir()
        png = (base if sys.argv[1:] == ["png-mixed"] else images) / (name + ".png")
        pdf = base / (name + ".pdf")
        image.save(png)
        image.save(pdf, "PDF", title=pdf.name)
        archive = base / (name + ".zip")
        with zipfile.ZipFile(archive, "x") as z:
            z.writestr(marker, "Only in this archive")
        directory = base / (name + "-folder")
        directory.mkdir()
        child = directory / ("inside-" + name)
        child.mkdir()
        (child / marker).write_text("Only in this folder\n")
        fixtures = {
            "png": (png, "image/png", "org.xfce.ristretto.desktop", "ristretto", None),
            "pdf": (pdf, "application/pdf", "atril.desktop", "atril", None),
            "zip": (
                archive,
                "application/zip",
                "xarchiver.desktop",
                "xarchiver",
                marker,
            ),
            "folder": (
                directory,
                "inode/directory",
                "pcmanfm.desktop",
                "pcmanfm",
                child,
            ),
        }
        fixtures["png-mixed"] = fixtures["png"]
        if len(sys.argv) < 2 or sys.argv[1] not in fixtures:
            raise SystemExit("pick png, png-mixed, pdf, zip or folder <folder_item.so>")
        case = sys.argv[1]
        if len(sys.argv) != (3 if case == "folder" else 2):
            raise SystemExit("only folder takes a GTK module argument")
        path, mime, app, exe, target = fixtures[case]
        open_fixture(path, mime, app, Path("/usr/bin") / exe, target)
    print("GIO_CONTENT_OK", case, flush=True)


if __name__ == "__main__":
    colors = [(224, 32, 82), (50, 201, 59), (43, 78, 222), (241, 201, 43)]
    x = display.Display()
    root = x.screen().root
    main()
