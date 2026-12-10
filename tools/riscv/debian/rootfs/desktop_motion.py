#!/usr/bin/python3
# SPDX-License-Identifier: MPL-2.0

"""Choose the per-user GTK 3 animation preference on the Megrez desktop."""

from pathlib import Path
import subprocess
import sys

from gi.repository import Gio, GLib


def choose_motion():
    path = Path(GLib.get_user_config_dir()) / "gtk-3.0/settings.ini"
    file = Gio.File.new_for_path(str(path))
    settings = GLib.KeyFile()
    etag = None
    try:
        _, data, etag = file.load_contents(None)
    except GLib.Error as error:
        if not error.matches(Gio.io_error_quark(), Gio.IOErrorEnum.NOT_FOUND):
            raise
    else:
        flags = GLib.KeyFileFlags.KEEP_COMMENTS | GLib.KeyFileFlags.KEEP_TRANSLATIONS
        settings.load_from_bytes(GLib.Bytes.new(data), flags)

    current = "System default"
    group, key = "Settings", "gtk-enable-animations"
    has_key = group in settings.get_groups()[0] and key in settings.get_keys(group)[0]
    if has_key:
        current = "Smooth" if settings.get_boolean(group, key) else "Reduced"
    choice = subprocess.run([
        "xmessage", "-center", "-title", "Desktop motion",
        "-buttons", "Smooth:10,Reduced:11,System default:12,Cancel:0", "-default", "Cancel",
        f"Current setting: {current}\n\nSmooth animates scrolling. Reduced scrolls in steps.\n"
        "The setting applies when you next open a GTK 3 application.",
    ]).returncode
    if choice not in (10, 11, 12):
        return

    if choice == 12:
        if not has_key:
            return
        settings.remove_key(group, key)
    else:
        settings.set_boolean(group, key, choice == 10)
    contents = settings.to_data()[0].encode()
    if etag is None:
        path.parent.mkdir(parents=True, exist_ok=True)
        # An application can create its own preferences while the dialog is open.
        with path.open("xb") as stream:
            stream.write(contents)
    else:
        file.replace_contents(contents, etag, False, Gio.FileCreateFlags.NONE, None)


if __name__ == "__main__":
    try:
        choose_motion()
    except (GLib.Error, OSError) as error:
        print(error, file=sys.stderr)
        subprocess.run(["xmessage", "-center", "-title", "Desktop motion", str(error)])
        sys.exit(1)
