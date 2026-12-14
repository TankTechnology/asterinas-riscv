# SPDX-License-Identifier: MPL-2.0
import json
import unittest

from scene_report import check_desktop_serial, desktop, pairs, ram, summarize, workstation


def ram_trace():
    log = []
    for i, mode in pairs():
        for name in ("read", "randread", "write", "syscall", "pipe", "switch", "exec"):
            tag = f"{name} {i} {mode}"
            log.append("SAMPLE_BEGIN " + tag)
            if name in ("read", "randread", "write"):
                log.append(f"FIO_KIB_S {name} {1024 if mode == 'off' else 512}")
            elif name == "switch":
                log.append("4 12.0")
            else:
                log.append(f"run: {10 if mode == 'off' else 11} microseconds")
            log.append("SAMPLE_END " + tag)
        if mode == "on":
            log.append("PROC_SAMPLES 10")
    return "\n".join(log + ["RAM_BENCH_PASS"])


class TestScenes(unittest.TestCase):
    def test_units_and_direction(self):
        result = summarize(ram(ram_trace()))
        self.assertEqual(len(result), 7)
        self.assertEqual(result["read"]["off_median"], 1)
        self.assertEqual(result["write"]["cost_pct"], 50)
        self.assertAlmostEqual(result["syscall"]["cost_pct"], 10)

    def test_incomplete(self):
        for needle in ["SAMPLE_BEGIN pipe 1 off", "SAMPLE_END pipe 1 off",
                       "FIO_KIB_S write 1024", "PROC_SAMPLES 10", "RAM_BENCH_PASS"]:
            with self.subTest(needle=needle), self.assertRaises(ValueError):
                summarize(ram(ram_trace().replace(needle, "", 1)))

    def test_desktop(self):
        rows = [{"entries": 1024}]
        for i, mode in pairs():
            rows.append(dict(round=i, mode=mode, xterm=100, pcmanfm=200,
                             moves=[1] * 40, samples=10 if mode == "on" else 0))
        result = summarize(desktop("\n".join(map(json.dumps, rows))))
        self.assertEqual(result["move_ack"]["off_median"], 1)
        with self.assertRaises(ValueError):
            summarize(desktop("\n".join(map(json.dumps, rows[:-1]))))


class WorkstationTests(unittest.TestCase):
    def test_reject_crashed_desktop_even_with_complete_action_log(self):
        for bad in ("", "PID 427: terminating on signal SIGSEGV", "OpenSBI v1.0"):
            with self.assertRaises(ValueError):
                check_desktop_serial(bad)
        check_desktop_serial("PID 123: terminating on signal SIGHUP")

    def fixture(self):
        rows = []
        for r in (100, 1, 3, 2):
            for case, field in zip(range(1, 11), (
                None, "mapped_ms", "open_enter_ms", "submit_ms", "switch_ms",
                "raf_ms", "input_ms", None, None, "input_ms",
            )):
                for jobs in ((1, 4) if case == 9 else (4,)):
                    row = dict(case=f"S{case:02d}", delta=dict(
                        mono_ns=60_000_000_000, ticks=24000, idle=23000))
                    if field:
                        row[field] = r if case < 4 else [r] * 37 + [r+1, 500, 600]
                    if case == 8:
                        row["x11perf"] = "".join(f"(100.0/sec): test{i}\n" for i in range(4))
                    if case in (9, 10):
                        row["build"] = dict(objects=20, sha256="a"*64, jobs=jobs, elapsed_ms=50)
                    rows.append(row)
        return rows

    def test_scanout_settings_are_not_counters(self):
        from workstation import measurement

        config = dict(backend="eic7700_dc", phase_profile="1", exact_damage="1")
        start = dict(mono_ns=1, scanout=config, successes=2, underflow=0)
        end = dict(start, mono_ns=2, successes=3)
        row = measurement("S04", start, end)
        self.assertEqual(row["delta"], {"mono_ns": 1, "successes": 1})
        self.assertEqual(row["scanout"], config)
        for change in (dict(underflow=1), dict(successes=1), dict(scanout=None)):
            with self.assertRaises(RuntimeError):
                measurement("S04", start, dict(end, **change))
        with self.assertRaises(RuntimeError):
            measurement("S04", dict(start, underflow=1), dict(end, underflow=1))

    def test_reject_partial_or_mixed_scanout_timings(self):
        rows = self.fixture()
        for row in rows:
            row["scanout"] = dict(backend="eic7700_dc", phase_profile="1", exact_damage="0")
            row["delta"].update(successes=3, full_count=1, full_timed=1, dirty_count=2,
                                dirty_timed=2, full_bytes=8, dirty_bytes=4,
                                full_total_ns=7, dirty_total_ns=6)

        def summarize_rows():
            return workstation("\n".join(map(json.dumps, rows)))["scanout"]["rounds"]

        self.assertEqual(summarize_rows()["S04"],
                         [dict(submissions=3, bytes=12, clean_ns=13)] * 3)
        rows[0]["delta"]["dirty_timed"] = 0
        with self.assertRaises(ValueError):
            summarize_rows()
        for row in rows:
            row["scanout"]["phase_profile"] = "0"
        self.assertIsNone(summarize_rows()["S04"][0]["clean_ns"])
        rows[0]["scanout"]["exact_damage"] = "1"
        with self.assertRaises(ValueError):
            summarize_rows()

    def test_drop_warmup_and_use_nearest_rank(self):
        result = workstation("\n".join(map(json.dumps, self.fixture())))
        self.assertEqual(result["S10.input_ms"]["rounds"], [2, 4, 3])
        self.assertEqual(result["S10.input_ms"]["median"], 3)
        self.assertEqual(result["S03.open_enter_ms"]["median"], 2)

    def test_reject_short_capture_and_mismatched_objects(self):
        rows = self.fixture()
        for bad in (rows[:-1], rows * 2):
            with self.assertRaises(ValueError):
                workstation("\n".join(map(json.dumps, bad)))
        rows[-1]["build"]["sha256"] = "b"*64
        with self.assertRaises(ValueError):
            workstation("\n".join(map(json.dumps, rows)))
        rows = self.fixture()
        rows[-1]["input_ms"].pop()
        with self.assertRaises(ValueError):
            workstation("\n".join(map(json.dumps, rows)))


if __name__ == "__main__":
    unittest.main()
