# SPDX-License-Identifier: MPL-2.0
import json
import unittest

from scene_report import desktop, pairs, ram, summarize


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


if __name__ == "__main__":
    unittest.main()
