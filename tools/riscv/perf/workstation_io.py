#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Bounded Debian Git, Python and SQLite workflow on scratch storage."""

import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess as sp
import tempfile
import time


def trial(folder):
    def git(*args):
        return sp.check_output(["git", *args], cwd=folder, timeout=15).strip()

    git("init", "-q")
    probe = folder / "answer.py"
    probe.write_text("print(6 * 7)\n")
    git("add", "answer.py")
    git("-c", "user.name=Test", "-c", "user.email=test@example.invalid",
        "commit", "-qm", "Save fixture")
    probe.write_text("print(0)\n")
    if git("diff", "--name-only") != b"answer.py":
        raise RuntimeError("missing edit")
    git("restore", "answer.py")
    if git("status", "--porcelain") or sp.check_output(["python3", "-I", probe]) != b"42\n":
        raise RuntimeError("restore failed")

    db = folder / "fixture.db"
    with sqlite3.connect(db) as conn:
        conn.execute("CREATE TABLE t(i INTEGER PRIMARY KEY, v INTEGER)")
        conn.executemany("INSERT INTO t VALUES(?,?)", ((i, i * 3) for i in range(4096)))
    conn.close()
    conn = sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)
    try:
        start = time.monotonic_ns()
        values = [conn.execute("SELECT v FROM t WHERE i=?", (i,)).fetchone()[0]
                  for i in range(0, 4096, 4)]
        elapsed = time.monotonic_ns() - start
        if values != list(range(0, 12288, 12)) or conn.execute(
                "PRAGMA integrity_check").fetchall() != [("ok",)]:
            raise RuntimeError("SQLite verification failed")
    finally:
        conn.close()
    return dict(select_ns=elapsed, sha256=hashlib.sha256(db.read_bytes()).hexdigest())


def main():
    if not os.getuid():
        raise SystemExit("requires unprivileged user")
    root = Path("/tmp")
    if "megrez.repaired_qemu=1" in Path("/proc/cmdline").read_text().split():
        root = Path("/var/tmp")
        expected = "/dev/vda ext2"
    else:
        expected = "tmpfs tmpfs"
    fs = sp.check_output(["findmnt", "-rn", "-o", "SOURCE,FSTYPE", "-T", root], text=True).strip()
    if fs != expected:
        raise SystemExit(f"unexpected scratch device {fs}")
    os.environ.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL="/dev/null",
                      GIT_TERMINAL_PROMPT="0")
    for rep in range(4):
        with tempfile.TemporaryDirectory(dir=root) as path:
            print(json.dumps(dict(rep=rep, fs=fs, **trial(Path(path)))), flush=True)


if __name__ == "__main__":
    main()
