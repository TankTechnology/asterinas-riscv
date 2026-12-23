# Checking SQLite persistence on Megrez

Run this test as the desktop user (UID 1000).
Keep the existing tmpfs-only workstation benchmark separate.
Use an idle, healthy RAM trial with a verified recovery path.
Check the root and data UUIDs against the board inventory before starting.
The probe requires the ext2 data mount on mmcblk0p3.
It creates one private directory under
`/data/asterinas-development/users/1000` and refuses existing names.
Save the run name and output on the controller.

```sh
run=mg-wal-$(python3 -c 'import secrets; print(secrets.token_hex(12))')
printf '%s\n' "$run"
timeout 70 python3 -IB tools/riscv/diagnostics/workstation_wal.py create "$run"
```

An independent reader keeps the original empty snapshot while the writer commits
16 batches and rolls back 64 marker rows.
A new connection must see the 4096 committed rows in primary key order.
The logical SHA-256 is
`7fe514b853022686a465461c68afd7d8be469dc3710117f12fd2e50852def2d2`.
The test checks integrity, releases the reader, truncates the WAL through
a checkpoint, closes both processes' connections and syncs the file and directory.
The last check reopens the database read-only without creating sidecars.
Expect `WAL_OK create`. This result is provisional until the second boot.

Return through the normal safe shutdown and rescue checks.
If shutdown or either read-only filesystem check fails, preserve the fixture
and stop further writes. After confirming the original default entry and a new
boot ID, use the recorded run name for the independent readback.

```sh
timeout 70 python3 -IB tools/riscv/diagnostics/workstation_wal.py verify "$run"
```

Require the same row count, digest, integrity result and `WAL_OK verify`.
Retain the evidence. Only after successful readback may the operator remove
the verified run's sole regular file `snapshot.db` and its empty parent.
Never remove a directory recursively or retry a failed write in place.
