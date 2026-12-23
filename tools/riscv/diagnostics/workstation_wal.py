#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""One small Megrez WAL fixture, with separate creation and read-only verification."""

import argparse
import hashlib
import json
import os
import re
import resource
import shutil
import sqlite3
import stat
import subprocess
import time
from contextlib import closing
from pathlib import Path

ROOT = Path("/data/asterinas-development/users/1000")
BUDGET = 64 << 20
FILE = "snapshot.db"
ROWS = 4096


def require(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def record(**item):
    print(
        json.dumps({"pid": os.getpid(), "time": time.monotonic(), **item}), flush=True
    )


def expected():
    return hashlib.sha256(
        "".join(f"{i}:{17 * i + 3}\n" for i in range(ROWS)).encode()
    ).hexdigest()


def readback(db):
    rows = db.execute("SELECT id, value FROM sample ORDER BY id").fetchall()
    digest = hashlib.sha256()
    for key, value in rows:
        digest.update(b"%d:%d\n" % (key, value))
    check = db.execute("PRAGMA integrity_check").fetchall()
    record(count=len(rows), sha256=digest.hexdigest(), integrity=check)
    require(
        len(rows) == ROWS and digest.hexdigest() == expected(), "logical data mismatch"
    )
    require(check == [("ok",)], "integrity_check failed")
    require(
        not db.execute("SELECT count(*) FROM sample WHERE id < 0").fetchone()[0],
        "rollback leaked",
    )


def connect():
    return sqlite3.connect(
        "file:snapshot.db?mode=rw", uri=True, isolation_level=None, timeout=6
    )


def account():
    entries = list(Path(".").iterdir())
    allowed = {FILE, FILE + "-wal", FILE + "-shm"}
    total = 0
    for path in entries:
        st = path.lstat()
        require(
            path.name in allowed
            and stat.S_ISREG(st.st_mode)
            and st.st_nlink == 1
            and st.st_uid == os.getuid(),
            "unexpected directory entry",
        )
        total += max(st.st_blocks * 512, st.st_size)
    require(total < BUDGET - (1 << 20), "fixture exceeds budget")
    return total


def verify():
    require(
        {p.name for p in Path(".").iterdir()} == {FILE},
        "expected a checkpointed database without sidecars",
    )
    size = account()
    with closing(
        sqlite3.connect("file:snapshot.db?mode=ro&immutable=1", uri=True)
    ) as db:
        db.execute("PRAGMA query_only=ON")
        readback(db)
    require(size == account(), "size changed during readback")
    record(closed=True, bytes=size, mode="readonly")


def writer(cmd, ack):
    require(os.read(cmd, 1) == b"s", "reader did not start")
    with closing(connect()) as db:
        db.execute("PRAGMA synchronous=FULL")
        db.execute("PRAGMA wal_autocheckpoint=0")
        require(
            db.execute("PRAGMA max_page_count=1024").fetchone() == (1024,), "page limit"
        )
        require(
            db.execute("PRAGMA journal_mode").fetchone() == ("wal",), "writer needs WAL"
        )
        for start in range(0, ROWS, 256):
            db.execute("BEGIN IMMEDIATE")
            db.executemany(
                "INSERT INTO sample VALUES (?,?)",
                ((i, 3 + i * 17) for i in range(start, start + 256)),
            )
            db.execute("COMMIT")
            account()
        db.execute("BEGIN IMMEDIATE")
        db.executemany(
            "INSERT INTO sample VALUES (?,?)", ((-i, -1) for i in range(1, 65))
        )
        require(
            db.execute("SELECT count(*) FROM sample").fetchone() == (ROWS + 64,),
            "marker insert",
        )
        db.execute("ROLLBACK")
        require(Path(FILE + "-wal").stat().st_size > 0, "no WAL")
        record(commits=16, rolled_back=64, bytes=account())
        os.write(ack, b"c")
        require(os.read(cmd, 1) == b"r", "reader did not release")
        result = db.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()
        record(checkpoint=result)
        require(result == (0, 0, 0), "incomplete checkpoint")


def create():
    fd = os.open(FILE, os.O_RDWR | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    os.close(fd)
    with closing(connect()) as db:
        db.execute("PRAGMA page_size=4096")
        mode = db.execute("PRAGMA journal_mode=WAL").fetchone()
        record(journal=mode)
        require(mode == ("wal",), "WAL unavailable")
        db.execute(
            "CREATE TABLE sample(id INTEGER PRIMARY KEY, value INTEGER NOT NULL)"
        )
    r, w = os.pipe()
    a, b = os.pipe()
    child = os.fork()
    if not child:
        os.close(w)
        os.close(a)
        try:
            writer(r, b)
        except BaseException:  # noqa: BLE001 - report every child failure before _exit
            import traceback

            traceback.print_exc()
            os._exit(1)
        os._exit(0)
    os.close(r)
    os.close(b)
    try:
        with closing(connect()) as reader:
            reader.execute("PRAGMA query_only=ON")
            reader.execute("BEGIN")
            count = "SELECT count(*) FROM sample"
            require(
                reader.execute(count).fetchone() == (0,), "unclean initial snapshot"
            )
            os.write(w, b"s")
            require(os.read(a, 1) == b"c", "writer did not commit")
            require(reader.execute(count).fetchone() == (0,), "snapshot changed")
            record(snapshot_before=0, snapshot_after=0)
            with closing(connect()) as fresh:
                fresh.execute("PRAGMA query_only=ON")
                readback(fresh)
            reader.execute("COMMIT")
        os.write(w, b"r")
    finally:
        os.close(w)
        os.close(a)
        status = os.waitpid(child, 0)
    require(status == (child, 0), "writer failed")
    for path in [FILE, "."]:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)
    record(synced=True, writer_closed=True)
    verify()


def enter(root, name, new):
    require(root.is_absolute() and ".." not in root.parts, "invalid root")
    require(re.fullmatch("mg-wal-[a-f0-9]{24}", name), "invalid test run")
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_DIRECTORY
    fd = os.open("/", flags)
    try:
        for part in root.parts[1:]:
            nxt = os.open(part, flags, dir_fd=fd)
            os.close(fd)
            fd = nxt
        require(os.fstat(fd).st_uid == os.getuid(), "wrong test root owner")
        if new:
            require(shutil.disk_usage(root).free >= 2 * BUDGET, "insufficient space")
            os.mkdir(name, 0o700, dir_fd=fd)
            os.fsync(fd)
        target = os.open(name, flags, dir_fd=fd)
        try:
            st = os.fstat(target)
            require(
                st.st_dev == os.fstat(fd).st_dev
                and st.st_uid == os.getuid()
                and stat.S_IMODE(st.st_mode) == 0o700,
                "unexpected directory",
            )
            os.fchdir(target)
        finally:
            os.close(target)
    finally:
        os.close(fd)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["create", "verify"])
    parser.add_argument("run")
    args = parser.parse_args()
    require(os.getuid() == os.geteuid() == 1000, "requires desktop user")
    new = args.action == "create"
    mount = subprocess.check_output(
        ["findmnt", "-nr", "-T", ROOT, "-o", "TARGET,SOURCE,FSTYPE,OPTIONS"], text=True
    ).split()
    require(mount[:3] == ["/data", "/dev/mmcblk0p3", "ext2"], "unexpected data volume")
    if new:
        require(
            "rw" in mount[3].split(",") and os.access(ROOT, os.W_OK),
            "data not writable",
        )
        require(
            any(
                k.startswith("megrez.one_time_trial=")
                for k in Path("/proc/cmdline").read_text().split()
            ),
            "only create during a trial",
        )
    record(
        action=args.action,
        mount=mount,
        free=shutil.disk_usage(ROOT).free,
        run=args.run,
        expected=expected(),
    )
    os.umask(0o077)
    resource.setrlimit(resource.RLIMIT_FSIZE, (8 << 20, 8 << 20))
    enter(ROOT, args.run, new)
    if new:
        create()
    else:
        verify()
    print("WAL_OK", args.action, flush=True)


if __name__ == "__main__":
    main()
