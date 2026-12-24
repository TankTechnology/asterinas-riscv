#!/bin/bash
# SPDX-License-Identifier: MPL-2.0
# Exercise the document portal in a private unprivileged session.
set -euo pipefail
(( EUID != 0 ))
umask 077
unset DISPLAY XAUTHORITY WAYLAND_DISPLAY DBUS_SESSION_BUS_ADDRESS
home=$(mktemp -d /tmp/docs.XXXXXXXX)
cd "$home"
export HOME=$home XDG_DATA_HOME=$home/data XDG_RUNTIME_DIR=$home/run
export XDG_CONFIG_HOME=$home/config XDG_CACHE_HOME=$home/cache LC_ALL=C.UTF-8
mkdir data run config cache
echo 测试文档 >中文.txt
echo 单独文件 >相邻.txt
for step in 1 2; do
    timeout 65 dbus-run-session -- /usr/bin/python3 -IBu - "$step" <<'PY'
from pathlib import Path
import errno
import os
import sys
import time
from gi.repository import Gio, GLib

bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
service = "org.freedesktop.portal.Documents"
obj = "/org/freedesktop/portal/documents"


def call(name, param=None):
    return bus.call_sync(service, obj, service, name, param, None, 0, 10000).unpack()


def missing(path):
    try:
        path.read_bytes()
    except OSError as exc:
        if exc.errno in (errno.EACCES, errno.EPERM, errno.ENOENT):
            return
        raise
    raise RuntimeError("Unexpectedly accessible: " + str(path))


mount = Path("run/doc").resolve()
location = bytes(call("GetMountPoint")[0]).rstrip(b"\0")
assert os.fsdecode(location) == str(mount), location
for _ in range(60):
    if os.path.ismount(mount):
        break
    time.sleep(.1)
assert os.path.ismount(mount)
print("MOUNT", mount, sys.argv[1])
source = Path("中文.txt")
app = "org.asterinas.Daily"
neighbor = "org.asterinas.Other"
if sys.argv[1] == "2":
    previous = Path("persistent").read_text()
    assert (mount / "by-app" / app / previous / source).read_bytes() == source.read_bytes()
    call("Delete", GLib.Variant("(s)", (previous,)))
    missing(mount / previous / source)
    print("PERSISTENCE_OK")
    sys.exit(0)
fds = Gio.UnixFDList.new()
fd = os.open(source, os.O_PATH)
idx = fds.append(fd)
os.close(fd)
result, _ = bus.call_with_unix_fd_list_sync(
    service, obj, service, "Add", GLib.Variant("(hbb)", (idx, True, True)),
    GLib.VariantType("(s)"), 0, 10000, fds, None,
)
doc = result.unpack()[0]
assert doc and doc.isalnum()
assert (mount / doc / source).read_bytes() == source.read_bytes()
granted = mount / "by-app" / app / doc / source
other = mount / "by-app" / neighbor / doc / source
missing(granted)
print("ADD_READ_OK")
for command in ("GrantPermissions", "RevokePermissions", "GrantPermissions"):
    call(command, GLib.Variant("(ssas)", (doc, app, ["read"])))
    _, permissions = call("Info", GLib.Variant("(s)", (doc,)))
    missing(other)
    missing(granted.with_name("相邻.txt"))
    assert neighbor not in permissions
    if command == "RevokePermissions":
        assert "read" not in permissions.get(app, [])
        missing(granted)
    else:
        assert permissions[app] == ["read"]
        assert granted.read_bytes() == source.read_bytes()
    print(command, "OK")
Path("persistent").write_text(doc)
time.sleep(1)
PY
    for _ in {1..40}; do
        if ! mountpoint -q run/doc; then break; fi
        sleep .1
    done
    if mountpoint -q run/doc; then fusermount3 -u "$home/run/doc"; fi
    ! grep -Fq " $home/run/doc " /proc/self/mounts || exit 1
done
cd /
rm -r --one-file-system -- "$home"
echo DOCUMENT_PORTAL_OK
