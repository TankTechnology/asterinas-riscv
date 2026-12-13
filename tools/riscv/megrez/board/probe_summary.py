# SPDX-License-Identifier: MPL-2.0

"""Add and verify a second, ordered copy of a Megrez RAM test's exit codes."""

import re


def add_summary(init: str) -> str:
    """Save each result before printing it, then replay after the LTP workload."""
    start = "probe_failed=0;"
    end = "snapshot final; test $probe_failed"
    if init.count(start) != 1 or init.count(end) != 1 or "PROBE_REPLAY" in init:
        raise ValueError("unexpected or already instrumented init")
    commands = re.findall(r"echo PROBE_BEGIN (\w+);", init)
    if not commands or len(set(commands)) != len(commands) or commands != re.findall(
        r"echo PROBE_END (\w+) \$r;", init
    ):
        raise ValueError("unpaired probes")
    init = init.replace(start, start + " : >/run/probe-results;")
    init = re.sub(
        r"echo PROBE_END (\w+) \$r;",
        r'echo PROBE_REPLAY \1 "$r" >>/run/probe-results; echo PROBE_END \1 "$r";',
        init,
    )
    return init.replace(
        end,
        'while read -r row; do echo "$row"; sleep 0.05; done </run/probe-results\n' + end,
    )


def verify_summary(serial: str, expected: list[str]) -> list[str]:
    """Require a complete replay. Reject failures, duplicates or disagreements."""
    if not expected or len(set(expected)) != len(expected):
        raise ValueError("invalid probe list")
    started = []
    recorded = set()
    replay = []
    for line in serial.splitlines():
        if not line.startswith(("PROBE_BEGIN", "PROBE_END", "PROBE_REPLAY")):
            continue
        marker, *fields = line.split()
        if marker == "PROBE_BEGIN":
            if replay or len(started) >= len(expected):
                raise ValueError(line)
            if fields != [expected[len(started)]]:
                raise ValueError(line)
            started.append(fields[0])
            continue
        if len(fields) != 2 or fields[1] != "0":
            raise ValueError(line)
        name = fields[0]
        if marker == "PROBE_REPLAY" and started == expected:
            replay.append(name)
        elif marker == "PROBE_END" and started and name == started[-1]:
            if replay or name in recorded:
                raise ValueError(line)
            recorded.add(name)
        else:
            raise ValueError(line)
    if replay != expected:
        raise ValueError("missing, duplicate or unordered results")
    return [name for name in expected if name not in recorded]


def add_matrix_summary(init: str) -> str:
    """Keep the LTP rows in RAM before the next batch overwrites /run/rows."""
    start = '    echo "MATRIX_BEGIN $batch"'
    end = '    echo "MATRIX_COMPLETE $n"'
    final = "snapshot final; test $probe_failed"
    if "MATRIX_REPLAY" in init or any(init.count(x) != 1 for x in (start, end, final)):
        raise ValueError("unexpected or already instrumented matrix")
    if not init.index(start) < init.index(end) < init.index(final):
        raise ValueError("unordered matrix markers")
    init = init.replace(
        end,
        '    while read -r row; do echo "MATRIX_REPLAY $batch $row"; done '
        '</run/rows >>/run/matrix-results\n' + end,
    )
    return init.replace(
        final,
        'while read -r row; do echo "$row"; sleep 0.05; done </run/matrix-results\n' + final,
    )


def verify_matrix_summary(serial: str, expected: dict[str, dict[str, int]]) -> list[str]:
    """Check original rows against a full ordered replay and frozen TPASS counts."""
    if not expected or any(not batch for batch in expected.values()):
        raise ValueError("empty matrix")
    batches = iter(expected)
    active = None
    seen = set()
    replay = []
    rows = []
    previous = 0
    for batch, cases in expected.items():
        for index, (name, count) in enumerate(cases.items(), 1):
            if count < 1:
                raise ValueError("invalid TPASS count")
            rows.append(f"{batch} ROW {index} {name} {count} 0 0")

    for line in serial.splitlines():
        if line.startswith("MATRIX_BEGIN"):
            batch = next(batches, None)
            if active or not batch or line != f"MATRIX_BEGIN {batch}":
                raise ValueError(line)
            active = batch
            previous = 0
        elif line.startswith("ROW "):
            row = f"{active} {line}"
            if not active or row not in rows:
                raise ValueError(line)
            index = int(line.split()[1])
            if index <= previous:
                raise ValueError(line)
            previous = index
            seen.add(row)
        elif line.startswith("MATRIX_COMPLETE"):
            if not active or line != f"MATRIX_COMPLETE {len(expected[active])}":
                raise ValueError(line)
            active = None
        elif line.startswith("MATRIX_REPLAY"):
            if active or next(batches, None) is not None:
                raise ValueError(line)
            replay.append(line.removeprefix("MATRIX_REPLAY "))
    if replay != rows:
        raise ValueError("missing, duplicate or unordered matrix replay")
    return [row for row in rows if row not in seen]
