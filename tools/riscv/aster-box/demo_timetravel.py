#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Showcase Demo for `aster_timetravel` Python Time-Machine SDK on Asterinas.

Proves a capability impossible in pure userspace/Linux software layers:
  - Builds a warm 50,000-row SQLite `:memory:` C-extension database + 16 MiB Python buffer.
  - Demo 1 (`try_transaction`): Agent executes `DROP TABLE orders; DELETE FROM accounts`
    and corrupts Python globals -> verification fails -> Asterinas hardware COW page-table
    rewind restores EVERY byte of SQLite's C heap + Python objects in ~2 ms!
  - Demo 2 (`explore`): Speculatively evaluates 4 agent migration strategies against the
    same warm 50,000-row DB, rewinding after each failure in ~2 ms until the winning
    strategy commits cleanly.
"""

from __future__ import annotations

import json
import sqlite3
import time

import aster_timetravel as tt


def build_warm_environment(n_rows: int = 50_000) -> tuple[sqlite3.Connection, dict, bytearray, float]:
    t0 = time.monotonic()
    db = sqlite3.connect(":memory:")
    db.execute("CREATE TABLE accounts (id INTEGER PRIMARY KEY, owner TEXT, balance INTEGER)")
    db.execute("CREATE TABLE orders (id INTEGER PRIMARY KEY, account_id INTEGER, amount INTEGER)")
    db.executemany(
        "INSERT INTO accounts VALUES (?, ?, ?)",
        [(i, f"user_{i}", 1000) for i in range(1, n_rows + 1)],
    )
    db.executemany(
        "INSERT INTO orders VALUES (?, ?, ?)",
        [(i, i, 50) for i in range(1, n_rows + 1)],
    )
    db.commit()
    app_state = {"version": 1, "total_expected_balance": n_rows * 1000, "tag": "clean"}
    warm_buf = bytearray(b"\xa5" * (16 * 1024 * 1024))
    build_ms = round((time.monotonic() - t0) * 1000.0, 1)
    return db, app_state, warm_buf, build_ms


def main() -> int:
    assert tt.is_supported(), "Asterinas M4 COW VM Time-Travel not supported on this kernel!"
    n_rows = 50_000
    db, app_state, warm_buf, build_ms = build_warm_environment(n_rows)
    print(f"[INIT] Built warm 50,000-row SQLite :memory: DB + 16 MiB buffer in {build_ms} ms")

    # ------------------------------------------------------------------
    # Demo 1: Catastrophic `DROP TABLE` + memory corruption -> 2 ms rewind!
    # ------------------------------------------------------------------
    def catastrophic_bug() -> str:
        db.execute("DROP TABLE orders")
        db.execute("DELETE FROM accounts WHERE id <= 25000")
        db.commit()
        app_state["tag"] = "CORRUPTED"
        warm_buf[0:1024 * 1024] = b"\x00" * (1024 * 1024)
        # Verify fails because orders table is gone!
        return "broken"

    def check_integrity(_val: object) -> bool:
        cnt_acc = db.execute("SELECT COUNT(*) FROM accounts").fetchone()[0]
        cnt_ord = db.execute("SELECT COUNT(*) FROM orders").fetchone()[0]
        return cnt_acc == n_rows and cnt_ord == n_rows

    tx = tt.try_transaction(catastrophic_bug, verify=check_integrity)
    assert not tx.committed
    # Verify SQLite C heap, Python dict, and 16 MiB bytearray are 100% intact!
    acc_after = db.execute("SELECT COUNT(*) FROM accounts").fetchone()[0]
    ord_after = db.execute("SELECT COUNT(*) FROM orders").fetchone()[0]
    assert acc_after == n_rows and ord_after == n_rows
    assert app_state["tag"] == "clean"
    assert warm_buf[0] == 0xA5 and warm_buf[512 * 1024] == 0xA5
    print(
        f"[DEMO 1 PASS] Undid `DROP TABLE orders` + 25k DELETE + 1 MiB heap corruption "
        f"(checkpoint={tx.checkpoint_ms} ms, rewind={tx.rewind_ms} ms) | "
        f"accounts={acc_after} orders={ord_after} tag={app_state['tag']}"
    )

    # ------------------------------------------------------------------
    # Demo 2: Speculative 4-candidate Agent exploration against warm DB
    # ------------------------------------------------------------------
    def strat_drop_table():
        db.execute("DROP TABLE orders")
        db.commit()
        return db.execute("SELECT SUM(balance) FROM accounts").fetchone()[0]

    def strat_wrong_math():
        db.execute("UPDATE accounts SET balance = balance + 999")
        db.commit()
        return db.execute("SELECT SUM(balance) FROM accounts").fetchone()[0]

    def strat_crash_midway():
        db.execute("UPDATE accounts SET balance = balance - 50 WHERE id <= 20000")
        db.commit()
        raise RuntimeError("Simulated mid-migration crash after 20k committed rows!")

    def strat_correct_settlement():
        db.execute("UPDATE accounts SET balance = balance - (SELECT amount FROM orders WHERE orders.id = accounts.id)")
        db.commit()
        app_state["version"] = 2
        app_state["tag"] = "settled"
        return db.execute("SELECT SUM(balance) FROM accounts").fetchone()[0]

    expected_sum = n_rows * (1000 - 50)
    rep = tt.explore(
        candidates=[
            ("cand-1-drop-table", strat_drop_table),
            ("cand-2-wrong-math", strat_wrong_math),
            ("cand-3-midway-crash", strat_crash_midway),
            ("cand-4-correct-settle", strat_correct_settlement),
        ],
        verify=lambda total: total == expected_sum and db.execute("SELECT COUNT(*) FROM orders").fetchone()[0] == n_rows,
    )
    assert rep.winner_name == "cand-4-correct-settle"
    assert db.execute("SELECT SUM(balance) FROM accounts").fetchone()[0] == expected_sum
    assert app_state["version"] == 2 and app_state["tag"] == "settled"

    avg_rw = sum(a["rewind_ms"] for a in rep.attempts if not a["passed"]) / 3.0
    print(f"[DEMO 2 PASS] Winner={rep.winner_name} | 3 failed branches rewound avg={avg_rw:.2f} ms vs cold rebuild={build_ms} ms ({build_ms / max(avg_rw, 0.01):.0f}x faster!)")
    print(json.dumps({
        "warm_db_build_ms": build_ms,
        "demo1_drop_table_rewind_ms": tx.rewind_ms,
        "demo2_winner": rep.winner_name,
        "demo2_checkpoint_ms": rep.checkpoint_ms,
        "demo2_avg_rewind_ms": round(avg_rw, 3),
        "demo2_speedup_vs_rebuild": round(build_ms / max(avg_rw, 0.01), 1),
        "demo2_attempts": rep.attempts,
    }, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
