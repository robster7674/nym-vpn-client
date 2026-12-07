import unittest

from perfrun.summary import compare, markdown, summarise


class SummaryTest(unittest.TestCase):
    def test_summarise_ignores_non_numbers(self):
        s = summarise([{"connect_s": 2.0, "note": "x", "ok": True}, {"connect_s": 4.0}, {"connect_s": 3.0}])
        self.assertEqual(set(s), {"connect_s"})
        self.assertEqual(s["connect_s"], {"median": 3.0, "min": 2.0, "max": 4.0, "spread_pct": 66.7, "n": 3})

    def test_change_inside_noise_is_not_flagged(self):
        prev = {"c": {"connect_s": {"median": 3.0, "spread_pct": 20.0}}}
        cur = {"c": {"connect_s": {"median": 3.3, "spread_pct": 15.0}}}
        [row] = compare(prev, cur)
        self.assertEqual((row["change_pct"], row["flag"]), (10.0, ""))

    def test_direction_depends_on_metric(self):
        prev = {"t": {"mbps": {"median": 10.0, "spread_pct": 5.0}, "cpu_s": {"median": 1.0, "spread_pct": 5.0}}}
        cur = {"t": {"mbps": {"median": 8.0, "spread_pct": 5.0}, "cpu_s": {"median": 0.8, "spread_pct": 5.0}}}
        flags = {r["metric"]: r["flag"] for r in compare(prev, cur)}
        self.assertEqual(flags, {"mbps": "worse", "cpu_s": "better"})

    def test_new_scenario_has_no_rows(self):
        self.assertEqual(compare({}, {"c": {"connect_s": {"median": 1.0, "spread_pct": 0}}}), [])

    def test_markdown(self):
        rows = compare({"c": {"x": {"median": 1.0, "spread_pct": 0}}}, {"c": {"x": {"median": 2.0, "spread_pct": 0}}})
        self.assertIn("| c | x | 1.0 | 2.0 | +100.0% | ±5.0% | worse |", markdown(rows))

    def test_per_mbyte_cpu_rising_is_worse(self):
        prev = {"t": {"cpu_ms_per_mbyte": {"median": 10.0, "spread_pct": 4.0, "n": 5}}}
        cur = {"t": {"cpu_ms_per_mbyte": {"median": 13.0, "spread_pct": 4.0, "n": 5}}}
        self.assertEqual(compare(prev, cur)[0]["flag"], "worse")

    def test_change_from_zero_is_flagged(self):
        prev = {"c": {"churn_failures": {"median": 0, "spread_pct": None, "n": 1}, "ping_loss_pct": {"median": 0, "spread_pct": None, "n": 5}}}
        cur = {"c": {"churn_failures": {"median": 10, "spread_pct": None, "n": 1}, "ping_loss_pct": {"median": 0, "spread_pct": None, "n": 5}}}
        [row] = compare(prev, cur)
        self.assertEqual((row["metric"], row["change_pct"], row["flag"]), ("churn_failures", None, "worse"))
        self.assertIn("from 0", markdown([row]))

    def test_scenario_without_results_is_flagged_missing(self):
        prev = {"gone": {"connect_s": {"median": 3.0, "spread_pct": 5, "n": 5}}}
        [row] = compare(prev, {})
        self.assertEqual((row["scenario"], row["flag"]), ("gone", "missing"))
        self.assertIn("| gone | (all) | results | none |  |  | missing |", markdown([row]))

    def test_state_metrics_are_not_compared(self):
        prev = {"c": {"fds_start": {"median": 10, "spread_pct": 0, "n": 5}, "fds_growth": {"median": 0, "spread_pct": 0, "n": 5}}}
        cur = {"c": {"fds_start": {"median": 40, "spread_pct": 0, "n": 5}, "fds_growth": {"median": 3, "spread_pct": 0, "n": 5}}}
        self.assertEqual([r["metric"] for r in compare(prev, cur)], ["fds_growth"])

    def test_single_repeat_needs_a_bigger_change(self):
        prev = {"i": {"cpu_s": {"median": 12.40, "spread_pct": 0.0, "n": 1}}}
        small = {"i": {"cpu_s": {"median": 13.0, "spread_pct": 0.0, "n": 1}}}
        big = {"i": {"cpu_s": {"median": 16.0, "spread_pct": 0.0, "n": 1}}}
        self.assertEqual(compare(prev, small)[0]["flag"], "")
        self.assertEqual(compare(prev, big)[0]["flag"], "worse")


if __name__ == "__main__":
    unittest.main()
