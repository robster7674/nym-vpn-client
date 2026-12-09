import contextlib
import io
import itertools
import json
import shutil
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from perfrun import cli, scenarios, summary


def record(scenario, repeat, **metrics):
    return {"scenario": scenario, "repeat": repeat, "metrics": metrics, "recordings": {}}


def quiet(argv):
    with contextlib.redirect_stdout(io.StringIO()) as out, contextlib.redirect_stderr(io.StringIO()) as err:
        code = cli.main(argv)
    return code, out.getvalue(), err.getvalue()


class RunTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        (self.bin / "COMMIT").write_text("abc123\n")
        (self.bin / "PLANT").write_text("\n")

    def run_cli(self, records, *extra):
        def fake(cfg, names, repeats):
            cfg.out.mkdir(parents=True, exist_ok=True)
            self.cfg, self.names, self.repeats = cfg, names, repeats
            if isinstance(records, Exception):
                raise records
            return records

        with mock.patch.object(cli, "run_scenarios", fake), self.assertLogs("perfrun", "WARNING") if self.logs else contextlib.nullcontext():
            return quiet(["run", "--bin-dir", str(self.bin), "--out", str(self.tmp / "out"), *extra])[0]

    logs = False

    def test_clean_run_writes_its_files(self):
        records = [record("connect-warm-mixnet", 1, connect_s=2.0), record("connect-warm-mixnet", 2, connect_s=4.0)]
        self.assertEqual(self.run_cli(records, "--idle-seconds", "7", "--iperf-arg=--username", "--iperf-arg=u"), 0)
        out = self.tmp / "out" / "clean"
        self.assertEqual(json.loads((out / "build.json").read_text()), {"commit": "abc123", "plant": ""})
        self.assertEqual(json.loads((out / "runs.json").read_text()), records)
        self.assertEqual(json.loads((out / "summary.json").read_text())["connect-warm-mixnet"]["connect_s"]["median"], 3.0)
        self.assertEqual(self.names, list(scenarios.SCENARIOS))
        self.assertIsNone(self.repeats)
        self.assertEqual((self.cfg.idle_seconds, self.cfg.iperf_args), (7, ["--username", "u"]))

    def test_plant_runs_only_what_it_must_move(self):
        self.run_cli([record("throughput-mixnet", 1, mbps=1.0)], "--label", "plant-packet-alloc", "--repeats", "3")
        self.assertEqual(self.names, ["throughput-mixnet"])
        self.assertEqual(self.repeats, 3)
        self.assertTrue((self.tmp / "out" / "plant-packet-alloc" / "summary.json").exists())

    def test_failed_repeats_stay_out_of_the_summary(self):
        self.logs = True
        records = [record("idle-mixnet", 1, failed="tunnel error"), record("latency-mixnet", 1, rtt_ms_p50=80.0)]
        self.assertEqual(self.run_cli(records), 0)  # one of two failed: the run still counts
        self.assertEqual(list(json.loads((self.tmp / "out" / "clean" / "summary.json").read_text())), ["latency-mixnet"])

    def test_exit_code_says_when_nothing_worked(self):
        self.logs = True
        self.assertEqual(self.run_cli([record("idle-mixnet", 1, failed="tunnel error")]), 1)
        self.assertEqual(self.run_cli(RuntimeError("nym-vpnd exited with 1")), 1)
        self.assertEqual(json.loads((self.tmp / "out" / "clean" / "summary.json").read_text()), {})  # still written
        self.assertEqual(self.run_cli([]), 0)  # everything skipped by design

    def test_unknown_names_are_refused(self):
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            cli.main(["run", "--bin-dir", str(self.bin), "--out", str(self.tmp), "--label", "plant-typo"])
        with self.assertRaises(SystemExit) as stop:
            cli.main(["run", "--bin-dir", str(self.bin), "--out", str(self.tmp), "--scenarios", "connect-typo"])
        self.assertIn("connect-typo", str(stop.exception))


class ReportTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.cur = self.tmp / "this-week" / "develop"

    def write(self, root, label, **scenario_values):
        folder = root / label
        folder.mkdir(parents=True)
        summaries = {
            scenario.replace("_", "-"): summary.summarise([{metric: v} for v in values])
            for scenario, (metric, values) in scenario_values.items()
        }
        (folder / "summary.json").write_text(json.dumps(summaries))

    def report(self, *extra):
        with mock.patch.object(cli.capture, "diff_flamegraph") as self.diff:
            code, out, _ = quiet(["report", "--current", str(self.cur), *extra])
        self.assertEqual(code, 0)
        self.assertEqual(out.strip(), (self.cur / "report.md").read_text().strip())
        return out

    def test_first_week_has_no_comparison_and_no_plants(self):
        self.write(self.cur, "clean", connect_warm_mixnet=("connect_s", [2.0, 2.1, 2.2, 2.0, 2.1]))
        out = self.report()
        self.assertIn("No previous week", out)
        self.assertIn("| connect-warm-mixnet | connect_s | 2.1 |", out)
        self.assertIn("- connect-sleep: not run", out)
        self.assertIn("- packet-alloc: not run", out)

    def test_previous_week_is_compared(self):
        prev = self.tmp / "last-week" / "develop"
        self.write(prev, "clean", connect_warm_mixnet=("connect_s", [2.0, 2.1, 2.2, 2.0, 2.1]))
        self.write(self.cur, "clean", connect_warm_mixnet=("connect_s", [3.0, 3.1, 3.2, 3.0, 3.1]))
        out = self.report("--previous", str(prev))
        self.assertIn("## Against last-week develop", out)
        self.assertIn("worse", out)

    def test_planted_regressions_are_caught_missed_or_unmeasured(self):
        steady = [2.0, 2.1, 2.2, 2.0, 2.1]
        self.write(self.cur, "clean", connect_warm_mixnet=("connect_s", steady), connect_warm_two_hop=("connect_s", steady),
                   throughput_mixnet=("cpu_ms_per_mbyte", steady))
        self.write(self.cur, "plant-connect-sleep", connect_warm_mixnet=("connect_s", [3.5, 3.6, 3.7, 3.5, 3.6]),
                   connect_warm_two_hop=("connect_s", steady))
        self.write(self.cur, "plant-packet-alloc", idle_mixnet=("cpu_s", [1.0]))
        out = self.report()
        mixnet, two_hop, alloc = (line for line in out.splitlines() if line.startswith(("- connect-sleep", "- packet-alloc")))
        self.assertIn("connect-warm-mixnet connect_s", mixnet)
        self.assertTrue(mixnet.endswith("**caught**"), mixnet)
        self.assertTrue(two_hop.endswith("**MISSED**"), two_hop)
        self.assertIn("neither caught nor missed", alloc)
        self.diff.assert_not_called()  # no folded stacks were kept

    def test_plant_gets_a_diff_flamegraph_against_clean(self):
        steady = [2.0, 2.1, 2.2, 2.0, 2.1]
        for label in ("clean", "plant-connect-sleep"):
            self.write(self.cur, label, connect_warm_mixnet=("connect_s", steady))
            for kind in ("oncpu", "offcpu"):
                folded = self.cur / label / "connect-warm-mixnet" / "1" / f"{kind}.folded"
                folded.parent.mkdir(parents=True, exist_ok=True)
                folded.write_text("nym-vpnd;main 1\n")
        self.report()
        planted = self.cur / "plant-connect-sleep" / "connect-warm-mixnet" / "1"
        self.assertEqual(
            [call.args[:3] for call in self.diff.call_args_list],
            [(self.cur / "clean" / "connect-warm-mixnet" / "1" / f"{kind}.folded", planted / f"{kind}.folded", planted / f"{kind}.vs-clean.svg")
             for kind in ("oncpu", "offcpu")],
        )


class DaemonCheckTest(unittest.TestCase):
    """The command around daemoncheck.problems: the daemon and the recordings are stand-ins."""

    def check(self, oncpu, start=None, stopped=True, exited=None):
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        test = self

        class FakeDaemon:
            pid = 1

            def __init__(self, cfg):
                test.daemon = self
                self.proc = mock.Mock(poll=mock.Mock(return_value=exited))
                self.asked = 0
                self.closed = False

            def start(self):
                if start:
                    raise start

            def vpnc(self, *args, **kwargs):
                self.asked += 1

            def stop(self):
                return stopped

            def close(self):
                self.closed = True

        class FakeRun:
            def __init__(self, cfg, daemon, scenario, repeat):
                self.dir = cfg.out / scenario / str(repeat)
                self.dir.mkdir(parents=True)

            def oncpu(self):
                return contextlib.nullcontext()

            offcpu = oncpu

            def measure(self, body):
                body()

            def finish(self):
                (self.dir / "oncpu.folded").write_text(oncpu)
                (self.dir / "offcpu.folded").write_text("nym-vpnd;tokio::park;[wait:S] 900000\n")
                return {"scenario": "daemon-check", "metrics": {"cpu_s": 0.1}}

        with mock.patch.object(cli, "Daemon", FakeDaemon), mock.patch.object(cli, "Run", FakeRun), mock.patch.object(cli.time, "sleep"), \
                mock.patch.object(cli.time, "monotonic", side_effect=itertools.count()):
            code, out, err = quiet(["daemon-check", "--bin-dir", str(tmp), "--out", str(tmp / "out"), "--seconds", "3"])
        return code, out, err, json.loads((tmp / "out" / "daemon-check.json").read_text())

    def test_good_build_passes(self):
        code, out, _, written = self.check("nym-vpnd;tokio::poll;nym_vpnd::service::info 4\n")
        self.assertEqual(code, 0)
        self.assertIn("4 of 4 on-CPU samples", out)
        self.assertIn("900 ms of waits", out)
        self.assertEqual(written["problems"], [])
        self.assertEqual(self.daemon.asked, 2)
        self.assertTrue(self.daemon.closed)

    def test_stripped_build_fails(self):
        code, _, err, written = self.check("nym-vpnd;[unknown] 4\n")
        self.assertEqual(code, 1)
        self.assertIn("symbols", err)
        self.assertEqual(len(written["problems"]), 1)

    def test_daemon_that_was_killed_fails(self):
        code, _, err, _ = self.check("nym-vpnd;nym_vpnd::main 4\n", stopped=False)
        self.assertEqual(code, 1)
        self.assertIn("SIGTERM", err)

    def test_daemon_that_died_during_the_check_fails(self):
        code, _, err, _ = self.check("nym-vpnd;nym_vpnd::main 4\n", exited=101)
        self.assertEqual(code, 1)
        self.assertIn("exited by itself with 101", err)

    def test_daemon_that_does_not_start_fails_and_is_closed(self):
        code, _, err, written = self.check("", start=RuntimeError("nym-vpnd exited with 1, see nym-vpnd.log"))
        self.assertEqual(code, 1)
        self.assertEqual(written["problems"], ["nym-vpnd exited with 1, see nym-vpnd.log"])
        self.assertTrue(self.daemon.closed)


if __name__ == "__main__":
    unittest.main()
