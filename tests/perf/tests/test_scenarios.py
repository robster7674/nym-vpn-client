import tempfile
import unittest
from pathlib import Path
from unittest import mock

from perfrun import scenarios
from perfrun.scenarios import Config, run_scenarios


class FakeDaemon:
    def __init__(self, cfg):
        self.proc = mock.Mock(poll=mock.Mock(return_value=None))
        self.pid = 1

    def start(self):
        pass

    def stop(self):
        pass

    def vpnc(self, *args, **kwargs):
        pass


class RunScenariosTest(unittest.TestCase):
    def test_failures_are_recorded_and_the_plan_goes_on(self):
        def bad_parse(run, mode):
            raise ValueError("not iperf3 JSON")

        def good(run, mode):
            run.metrics["connect_s"] = 1.0

        table = {"a": (bad_parse, "mixnet", 1), "b": (good, "mixnet", 2)}
        with tempfile.TemporaryDirectory() as d, mock.patch.object(scenarios, "Daemon", FakeDaemon), \
                mock.patch.dict(scenarios.SCENARIOS, table, clear=True), \
                mock.patch.object(scenarios.Run, "finish", side_effect=[RuntimeError("perf script failed"), {"repeat": 1}, {"repeat": 2}]):
            records = run_scenarios(Config(bin_dir=Path(d), out=Path(d)), ["a", "b"], None)
        self.assertEqual(len(records), 3)
        self.assertIn("processing: perf script failed", records[0]["metrics"]["failed"])
        self.assertIn("not iperf3 JSON", records[0]["metrics"]["failed"])  # the scenario's own error is kept too


if __name__ == "__main__":
    unittest.main()
