import unittest

from perfrun.summary import compare, mann_whitney_p, markdown, summarise


def s(*values):
    return summarise([{"m": v} for v in values])["m"]


class SummaryTest(unittest.TestCase):
    def test_summarise_ignores_non_numbers(self):
        out = summarise([{"connect_s": 2.0, "note": "x", "ok": True}, {"connect_s": 4.0}, {"connect_s": 3.0}])
        self.assertEqual(set(out), {"connect_s"})
        self.assertEqual(out["connect_s"]["median"], 3.0)
        self.assertEqual(out["connect_s"]["spread_pct"], 66.7)
        self.assertEqual(out["connect_s"]["values"], [2.0, 4.0, 3.0])

    def test_mann_whitney_exact(self):
        self.assertAlmostEqual(mann_whitney_p([1, 2, 3, 4, 5], [6, 7, 8, 9, 10]), 2 / 252)
        self.assertEqual(mann_whitney_p([1, 2, 3], [1, 2, 3]), 1.0)
        self.assertAlmostEqual(mann_whitney_p([1, 2, 3, 4], [5, 6, 7, 8]), 2 / 70)

    def test_three_repeats_fall_back_to_the_large_change_rule(self):
        # 3 against 3 can never reach p < 0.05, so the test is not used.
        [row] = compare({"c": {"connect_s": s(3, 3.1, 3.2)}}, {"c": {"connect_s": s(6, 6.1, 6.2)}})
        self.assertEqual((row["p"], row["flag"]), (None, "worse"))

    def test_consistent_shift_in_noisy_scenario_is_caught(self):
        # Mixnet connects: a range of 83% of the median, and a planted +1.5 s on every repeat.
        before, after = s(4, 5, 6, 8, 9), s(5.5, 6.5, 7.5, 9.5, 10.5)
        [row] = compare({"c": {"connect_s": before}}, {"c": {"connect_s": after}})
        self.assertEqual(row["flag"], "")  # overlapping repeats: not shown to differ
        clean, planted = s(4.0, 4.2, 4.1, 4.3, 4.0), s(5.6, 5.5, 5.8, 5.7, 5.6)
        [row] = compare({"c": {"connect_s": clean}}, {"c": {"connect_s": planted}})
        self.assertEqual(row["flag"], "worse")
        self.assertLess(row["p"], 0.05)

    def test_same_build_is_not_flagged(self):
        [row] = compare({"c": {"connect_s": s(4, 5, 6, 8, 9)}}, {"c": {"connect_s": s(5, 4, 9, 6, 8)}})
        self.assertEqual(row["flag"], "")

    def test_direction_depends_on_metric(self):
        prev = {"t": {"mbps": s(10, 10.1, 9.9, 10, 10.2), "cpu_ms_per_mbyte": s(10, 10.1, 9.9, 10, 10.2)}}
        cur = {"t": {"mbps": s(8, 8.1, 7.9, 8, 8.2), "cpu_ms_per_mbyte": s(13, 13.1, 12.9, 13, 13.2)}}
        flags = {r["metric"]: r["flag"] for r in compare(prev, cur)}
        self.assertEqual(flags, {"mbps": "worse", "cpu_ms_per_mbyte": "worse"})

    def test_tiny_but_consistent_change_is_not_flagged(self):
        [row] = compare({"c": {"x": s(100, 100.1, 100.2, 100.1, 100)}}, {"c": {"x": s(102, 102.1, 102.2, 102.1, 102)}})
        self.assertEqual(row["flag"], "")  # p is small, but 2% is under the effect floor

    def test_change_from_zero_is_flagged(self):
        prev = {"c": {"churn_failures": s(0), "ping_loss_pct": s(0, 0, 0, 0, 0)}}
        cur = {"c": {"churn_failures": s(10), "ping_loss_pct": s(0, 0, 0, 0, 0)}}
        [row] = compare(prev, cur)
        self.assertEqual((row["metric"], row["change_pct"], row["flag"]), ("churn_failures", None, "worse"))
        self.assertIn("from 0", markdown([row]))

    def test_single_repeat_needs_a_bigger_change(self):
        self.assertEqual(compare({"i": {"cpu_s": s(12.4)}}, {"i": {"cpu_s": s(13.0)}})[0]["flag"], "")
        self.assertEqual(compare({"i": {"cpu_s": s(12.4)}}, {"i": {"cpu_s": s(16.0)}})[0]["flag"], "worse")

    def test_state_metrics_are_not_compared(self):
        prev = {"c": {"fds_start": s(10, 10, 10), "fds_growth": s(0, 0, 0)}}
        cur = {"c": {"fds_start": s(40, 40, 40), "fds_growth": s(3, 3, 3)}}  # from 0: flagged without a test
        self.assertEqual([r["metric"] for r in compare(prev, cur)], ["fds_growth"])

    def test_scenario_without_results_is_flagged_missing(self):
        [row] = compare({"gone": {"connect_s": s(3, 3, 3)}}, {})
        self.assertEqual((row["scenario"], row["flag"]), ("gone", "missing"))
        self.assertIn("| gone | (all) | results | none |  |  | missing |", markdown([row]))

    def test_new_scenario_has_no_rows(self):
        self.assertEqual(compare({}, {"c": {"connect_s": s(1.0)}}), [])


if __name__ == "__main__":
    unittest.main()
