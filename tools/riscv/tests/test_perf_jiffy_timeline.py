# SPDX-License-Identifier: MPL-2.0

import unittest

from tools.riscv.perf.collect_samples import align_perf_samples


class PerfClockTests(unittest.TestCase):
    def test_only_distinct_tick_bins_bound_the_sample(self):
        capture = {"hz": 100, "anchors": [[10, 20, 11], [20, 21, 21], [30, 21, 31], [40, 22, 41]]}
        lines = [f"  42  0.{ns:09d}: abc\n" for ns in (209999999, 210000000, 219999999, 220000000)]
        self.assertEqual([s["monotonic_bounds_ns"] for s in align_perf_samples(capture, lines)],
                         [None, [10, 41], [10, 41], None])

    def test_rejects_reversed_clock_observations(self):
        for anchors in ([[10, 20, 11], [12, 19, 13]], [[10, 20, 13], [12, 21, 14]]):
            with self.subTest(anchors=anchors), self.assertRaises(ValueError):
                list(align_perf_samples({"anchors": anchors, "hz": 100}, []))
