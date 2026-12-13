#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0

"""Check Linux inotify rename cookies and an editor-style save in a Git worktree."""

import ctypes
import errno
import os
from pathlib import Path
import struct
import subprocess
import tempfile


IN_MOVED_FROM = 0x40
IN_MOVED_TO = 0x80
AT_FDCWD = -100
RENAME_NOREPLACE = 1
RENAME_EXCHANGE = 2
EVENT = struct.Struct("=iIII")

libc = ctypes.CDLL(None, use_errno=True)
libc.inotify_init1.argtypes = [ctypes.c_int]
libc.inotify_add_watch.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_uint32]
libc.renameat2.argtypes = [
    ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint
]


def checked(result):
    if result == -1:
        error = ctypes.get_errno()
        raise OSError(error, os.strerror(error))
    return result


def watch(fd, path):
    return checked(libc.inotify_add_watch(fd, os.fsencode(path), IN_MOVED_FROM | IN_MOVED_TO))


def rename_with_flags(source, target, flags):
    checked(libc.renameat2(AT_FDCWD, os.fsencode(source), AT_FDCWD, os.fsencode(target), flags))


def read_events(fd):
    events = []
    while True:
        try:
            batch = os.read(fd, 4096)
        except BlockingIOError:
            return events
        assert batch, "inotify returned end of file"
        offset = 0
        while offset < len(batch):
            wd, mask, cookie, length = EVENT.unpack_from(batch, offset)
            offset += EVENT.size
            assert offset + length <= len(batch)
            name = batch[offset:offset + length].split(b"\0", 1)[0]
            events.append((wd, mask, cookie, name))
            offset += length


def assert_move_pair(events, old_watch, old_name, new_watch, new_name):
    assert len(events) == 2, events
    cookie = events[0][2]
    assert cookie != 0, events
    assert events == [
        (old_watch, IN_MOVED_FROM, cookie, old_name),
        (new_watch, IN_MOVED_TO, cookie, new_name),
    ], events
    return cookie


def git(repo, *args):
    return subprocess.run(
        ["git", "-C", repo, *args], check=True, capture_output=True, text=True, timeout=12
    ).stdout


def main():
    with tempfile.TemporaryDirectory(prefix="inotify-rename-") as temp:
        worktree = Path(temp)
        subdir = worktree / "subdir"
        subdir.mkdir()
        tracked = worktree / "tracked"
        replacement = worktree / ".editor-save"
        destination = subdir / "destination"
        tracked.write_text("before\n")
        replacement.write_text("after\n")
        destination.write_text("other\n")
        git(worktree, "init", "-q")
        git(worktree, "add", "tracked")

        fd = checked(libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC))
        try:
            root_watch = watch(fd, worktree)
            subdir_watch = watch(fd, subdir)

            os.replace(replacement, tracked)
            assert_move_pair(read_events(fd), root_watch, b".editor-save", root_watch, b"tracked")
            assert git(worktree, "diff", "--name-only") == "tracked\n"
            assert tracked.read_text() == "after\n"

            try:
                rename_with_flags(tracked, destination, RENAME_NOREPLACE)
            except OSError as error:
                assert error.errno == errno.EEXIST
            else:
                raise AssertionError("RENAME_NOREPLACE replaced an existing file")
            assert not read_events(fd)

            rename_with_flags(tracked, destination, RENAME_EXCHANGE)
            events = read_events(fd)
            first = assert_move_pair(events[:2], root_watch, b"tracked", subdir_watch, b"destination")
            second = assert_move_pair(events[2:], subdir_watch, b"destination", root_watch, b"tracked")
            assert first != second
            assert tracked.read_text() == "other\n" and destination.read_text() == "after\n"

            moved = subdir / "moved"
            os.rename(tracked, moved)
            assert_move_pair(read_events(fd), root_watch, b"tracked", subdir_watch, b"moved")
        finally:
            os.close(fd)
    print("INOTIFY_RENAME_COMPAT_PASS cases=4")


if __name__ == "__main__":
    main()
