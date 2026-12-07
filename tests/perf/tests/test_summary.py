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
        self.assertIn("| c | x | 1.0 | 2.0 | +100.0% | ±0% |", markdown(rows))


if __name__ == "__main__":
    unittest.main()
