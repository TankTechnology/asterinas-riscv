#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""aster_timetravel: Python Time-Machine SDK powered by Asterinas Kernel COW VM Checkpoints.

Allows any single-threaded Python + C-extension process (including in-memory SQLite,
large buffers, parsed ASTs, or AI Agent state machines) to:
  1. Take a zero-copy hardware page-table snapshot in ~3 ms (`checkpoint()`).
  2. Mutate arbitrary Python objects, globals, and C heap memory freely.
  3. Instantly rewind EVERY byte of MAP_PRIVATE memory + CPU state back to the
     checkpoint in ~1.8 ms (`rewind()` / `try_transaction()` / `explore()`).

Uses a tiny MAP_SHARED mailbox page to pass outcomes/attempt indices across the
time-travel boundary while the kernel rewinds all private process memory.
"""

from __future__ import annotations

import ctypes
import json
import os
import struct
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable

_LIB_CANDIDATES = [
    Path(os.environ.get("ASTER_TIMETRAVEL_LIB", "")),
    Path("/usr/local/lib/libaster_timetravel.so"),
    Path(__file__).resolve().parent / "libaster_timetravel.so",
]


def _load_lib() -> ctypes.CDLL:
    for p in _LIB_CANDIDATES:
        if p and str(p) and p.is_file():
            lib = ctypes.CDLL(str(p), use_errno=True)
            lib.aster_vm_checkpoint.argtypes = []
            lib.aster_vm_checkpoint.restype = ctypes.c_long
            lib.aster_vm_restore.argtypes = [ctypes.c_uint64]
            lib.aster_vm_restore.restype = ctypes.c_int
            lib.aster_vm_drop.argtypes = [ctypes.c_uint64]
            lib.aster_vm_drop.restype = ctypes.c_int
            lib.aster_shared_mailbox_alloc.argtypes = [ctypes.c_size_t]
            lib.aster_shared_mailbox_alloc.restype = ctypes.c_void_p
            lib.aster_shared_mailbox_free.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
            lib.aster_shared_mailbox_free.restype = ctypes.c_int
            lib.aster_monotonic_us.argtypes = []
            lib.aster_monotonic_us.restype = ctypes.c_uint64
            return lib
    raise RuntimeError(
        "libaster_timetravel.so not found. Build with: "
        "gcc -O2 -shared -fPIC aster_timetravel_native.c -o /usr/local/lib/libaster_timetravel.so"
    )


_LIB = _load_lib()
_MAILBOX_SIZE = 65536  # 64 KiB shared mailbox surviving COW rewind


class _SharedMailbox:
    """A MAP_SHARED memory page that persists across kernel COW VM rewinds."""

    def __init__(self, size: int = _MAILBOX_SIZE) -> None:
        self.size = size
        self.ptr = _LIB.aster_shared_mailbox_alloc(size)
        if not self.ptr:
            raise OSError("Failed to allocate MAP_SHARED mailbox")
        self.write_json({})

    def write_json(self, obj: dict[str, Any]) -> None:
        raw = json.dumps(obj).encode("utf-8")
        if len(raw) + 4 > self.size:
            raise ValueError("Mailbox payload too large")
        hdr = struct.pack("<I", len(raw))
        ctypes.memmove(self.ptr, hdr, 4)
        ctypes.memmove(self.ptr + 4, raw, len(raw))

    def read_json(self) -> dict[str, Any]:
        hdr = ctypes.string_at(self.ptr, 4)
        n = struct.unpack("<I", hdr)[0]
        if n == 0 or n + 4 > self.size:
            return {}
        return json.loads(ctypes.string_at(self.ptr + 4, n).decode("utf-8"))

    def close(self) -> None:
        if self.ptr:
            _LIB.aster_shared_mailbox_free(self.ptr, self.size)
            self.ptr = 0


def is_supported() -> bool:
    """Returns True if running on an Asterinas kernel supporting COW VM Time-Travel."""
    snap = _LIB.aster_vm_checkpoint()
    if snap < 0:
        return False
    if snap > 0:
        _LIB.aster_vm_drop(snap)
    return True


def checkpoint() -> int:
    """Capture a COW memory+register checkpoint.

    Returns:
        > 0 : snap_id on initial capture.
          0 : immediately after returning from `rewind(snap_id)`.
    """
    rc = _LIB.aster_vm_checkpoint()
    if rc < 0:
        err = ctypes.get_errno()
        raise OSError(err, f"PR_ASTER_VM_CHECKPOINT failed: {os.strerror(err)}")
    return int(rc)


def rewind(snap_id: int) -> None:
    """Rewind entire process memory & registers back to `snap_id` (~1.8 ms). Does not return here."""
    rc = _LIB.aster_vm_restore(snap_id)
    err = ctypes.get_errno()
    raise OSError(err, f"PR_ASTER_VM_RESTORE({snap_id}) failed (rc={rc}): {os.strerror(err)}")


def drop(snap_id: int) -> None:
    """Release a checkpoint (or 0 to drop all)."""
    _LIB.aster_vm_drop(snap_id)


@dataclass
class TransactionResult:
    committed: bool
    value: Any = None
    error: str | None = None
    checkpoint_ms: float = 0.0
    rewind_ms: float = 0.0


def try_transaction(
    action: Callable[[], Any],
    verify: Callable[[Any], bool] | None = None,
) -> TransactionResult:
    """Execute `action()` speculatively inside a hardware COW memory transaction.

    If `action()` raises an exception OR `verify(result)` returns False, ALL
    in-process mutations (Python objects, globals, C extensions, in-memory SQLite DBs)
    are atomically rewound in ~2 ms via Asterinas hardware page tables!
    """
    mb = _SharedMailbox()
    try:
        t0 = _LIB.aster_monotonic_us()
        snap = checkpoint()
        if snap > 0:
            ckpt_ms = (_LIB.aster_monotonic_us() - t0) / 1000.0
            mb.write_json({"snap": snap, "ckpt_ms": ckpt_ms, "rolled_back": False})
            try:
                val = action()
                ok = True if verify is None else bool(verify(val))
                if ok:
                    drop(snap)
                    return TransactionResult(committed=True, value=val, checkpoint_ms=round(ckpt_ms, 3))
                err_msg = "verification returned False"
            except Exception as exc:
                err_msg = f"{type(exc).__name__}: {exc}"

            mb.write_json({
                "snap": snap,
                "ckpt_ms": ckpt_ms,
                "rolled_back": True,
                "error": err_msg,
                "t_rw_start": int(_LIB.aster_monotonic_us()),
            })
            rewind(snap)
            raise AssertionError("unreachable")
        else:
            # Returned 0: entire process memory was just rewound cleanly!
            t_after = _LIB.aster_monotonic_us()
            state = mb.read_json()
            rw_ms = (t_after - state["t_rw_start"]) / 1000.0
            drop(state["snap"])
            return TransactionResult(
                committed=False,
                value=None,
                error=state.get("error"),
                checkpoint_ms=round(state.get("ckpt_ms", 0.0), 3),
                rewind_ms=round(rw_ms, 3),
            )
    finally:
        mb.close()


@dataclass
class ExploreReport:
    winner_name: str | None
    winner_value: Any
    checkpoint_ms: float
    attempts: list[dict[str, Any]]
    total_ms: float


def explore(
    candidates: list[tuple[str, Callable[[], Any]]],
    verify: Callable[[Any], bool],
) -> ExploreReport:
    """Speculatively try a list of candidate strategies against the EXACT SAME warm
    in-memory state, rewinding all private memory (~2 ms) after each failed candidate
    until one passes `verify(val)` (which stays committed in memory!).
    """
    mb = _SharedMailbox()
    t_total_start = _LIB.aster_monotonic_us()
    try:
        t0 = _LIB.aster_monotonic_us()
        snap = checkpoint()
        if snap > 0:
            ckpt_ms = (_LIB.aster_monotonic_us() - t0) / 1000.0
            mb.write_json({
                "snap": snap,
                "ckpt_ms": ckpt_ms,
                "idx": 0,
                "attempts": [],
                "t_total_start": int(t_total_start),
                "t_rw_start": 0,
            })
        else:
            t_after = _LIB.aster_monotonic_us()
            st = mb.read_json()
            if st["attempts"] and st["t_rw_start"]:
                st["attempts"][-1]["rewind_ms"] = round((t_after - st["t_rw_start"]) / 1000.0, 3)
            mb.write_json(st)

        st = mb.read_json()
        idx = st["idx"]
        snap_id = st["snap"]

        if idx >= len(candidates):
            drop(snap_id)
            total_ms = (_LIB.aster_monotonic_us() - st["t_total_start"]) / 1000.0
            return ExploreReport(
                winner_name=None,
                winner_value=None,
                checkpoint_ms=round(st["ckpt_ms"], 3),
                attempts=st["attempts"],
                total_ms=round(total_ms, 2),
            )

        name, fn = candidates[idx]
        t_step = _LIB.aster_monotonic_us()
        try:
            val = fn()
            ok = bool(verify(val))
            err = None if ok else "verify() returned False"
        except Exception as exc:
            val = None
            ok = False
            err = f"{type(exc).__name__}: {exc}"
        step_ms = (_LIB.aster_monotonic_us() - t_step) / 1000.0

        st["attempts"].append({
            "name": name,
            "passed": ok,
            "error": err,
            "step_ms": round(step_ms, 3),
            "rewind_ms": 0.0,
        })

        if ok:
            drop(snap_id)
            total_ms = (_LIB.aster_monotonic_us() - st["t_total_start"]) / 1000.0
            return ExploreReport(
                winner_name=name,
                winner_value=val,
                checkpoint_ms=round(st["ckpt_ms"], 3),
                attempts=st["attempts"],
                total_ms=round(total_ms, 2),
            )

        st["idx"] = idx + 1
        st["t_rw_start"] = int(_LIB.aster_monotonic_us())
        mb.write_json(st)
        rewind(snap_id)
        raise AssertionError("unreachable")
    finally:
        mb.close()
