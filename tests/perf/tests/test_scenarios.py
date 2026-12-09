import itertools
import json
import shutil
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

    def close(self):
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
        self.assertEqual(records[0]["processing_error"], "perf script failed")
        self.assertIn("not iperf3 JSON", records[0]["metrics"]["failed"])

    def test_daemon_that_does_not_restart_ends_the_run_with_records_kept(self):
        class Dying(FakeDaemon):
            def start(self):
                if self.proc.poll.return_value is not None:
                    raise RuntimeError("nym-vpnd exited with 1")

        def crash(run, mode):
            run.daemon.proc.poll.return_value = 1
            raise RuntimeError("tunnel error")

        def never(run, mode):
            raise AssertionError("ran after the daemon was gone")

        table = {"a": (crash, "mixnet", 2), "b": (never, "mixnet", 1)}
        with tempfile.TemporaryDirectory() as d, mock.patch.object(scenarios, "Daemon", Dying), \
                mock.patch.dict(scenarios.SCENARIOS, table, clear=True), mock.patch.object(scenarios.Run, "finish", return_value={"repeat": 1}):
            records = run_scenarios(Config(bin_dir=Path(d), out=Path(d)), ["a", "b"], None)
        self.assertEqual(len(records), 1)

    def test_account_timeout_does_not_log_the_mnemonic(self):
        class Hanging(FakeDaemon):
            def vpnc(self, *args, **kwargs):
                return scenarios.subprocess.CompletedProcess(["nym-vpnc", *args], 124, "", "nym-vpnc account timed out after 180 s")

        with tempfile.TemporaryDirectory() as d, mock.patch.object(scenarios, "Daemon", Hanging), \
                mock.patch.dict("os.environ", {"NYM_PERF_MNEMONIC": "secret words"}), self.assertLogs("perfrun.scenarios") as logs:
            run_scenarios(Config(bin_dir=Path(d), out=Path(d)), [], None)
        self.assertNotIn("secret", "\n".join(logs.output))


class VpncTest(unittest.TestCase):
    def test_code_under_test_gets_no_secrets(self):
        with mock.patch.dict("os.environ", {"NYM_PERF_MNEMONIC": "m", "DUMPTRIAGE_API_KEY": "k", "IPERF3_PASSWORD": "p", "PATH": "/bin"}):
            env = scenarios._clean_env()
        self.assertEqual({k for k in env if k in scenarios.SECRET_VARS}, set())
        self.assertEqual(env["PATH"], "/bin")

    def test_timeout_is_a_result_or_an_error_without_the_command_line(self):
        daemon = scenarios.Daemon(Config(bin_dir=Path("/x"), out=Path("/tmp")))
        with mock.patch.object(scenarios.subprocess, "run", side_effect=scenarios.subprocess.TimeoutExpired(["nym-vpnc", "account", "set", "secret words"], 5)):
            self.assertEqual(daemon.vpnc("account", "set", "secret words", check=False).returncode, 124)
            with self.assertRaises(scenarios.VpncError) as err:
                daemon.vpnc("account", "set", "secret words")
        self.assertNotIn("secret", str(err.exception))

    def test_failure_carries_stderr(self):
        daemon = scenarios.Daemon(Config(bin_dir=Path("/x"), out=Path("/tmp")))
        done = scenarios.subprocess.CompletedProcess([], 1, "", "Tunnel entered error state: no exit gateway")
        with mock.patch.object(scenarios.subprocess, "run", return_value=done), self.assertRaises(scenarios.VpncError) as err:
            daemon.vpnc("connect", "--wait")
        self.assertIn("no exit gateway", str(err.exception))


class DaemonLifeTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.daemon = scenarios.Daemon(Config(bin_dir=self.tmp, out=self.tmp / "out"))
        self.socket = self.tmp / "nym-vpn.sock"
        patch = mock.patch.object(scenarios, "SOCKET", self.socket)
        patch.start()
        self.addCleanup(patch.stop)

    def answers(self, code):
        return mock.patch.object(self.daemon, "vpnc", return_value=scenarios.subprocess.CompletedProcess([], code, "", ""))

    def test_refuses_to_measure_someone_elses_daemon(self):
        self.socket.touch()
        with self.answers(0), mock.patch.object(scenarios.subprocess, "Popen") as popen, self.assertRaises(RuntimeError) as err:
            self.daemon.start()
        self.assertIn("another nym-vpnd", str(err.exception))
        popen.assert_not_called()

    def test_starts_without_secrets_and_logs_to_the_results(self):
        proc = mock.Mock(poll=mock.Mock(return_value=None), pid=7)

        def launch(argv, **kwargs):
            self.socket.touch()  # a stale socket file is not a daemon: only the answer counts
            self.launched = (argv, kwargs)
            return proc

        with mock.patch.object(self.daemon, "vpnc", side_effect=[scenarios.subprocess.CompletedProcess([], 0, "", "")]), \
                mock.patch.object(scenarios.subprocess, "Popen", side_effect=launch), \
                mock.patch.dict("os.environ", {"NYM_PERF_MNEMONIC": "secret words"}):
            self.daemon.start()
        argv, kwargs = self.launched
        self.assertEqual(argv, [str(self.tmp / "nym-vpnd"), "-v", "run-with-args"])
        self.assertNotIn("NYM_PERF_MNEMONIC", kwargs["env"])
        self.assertEqual(kwargs["stdout"].name, str(self.tmp / "out" / "nym-vpnd.log"))
        self.assertEqual(self.daemon.pid, 7)
        proc.poll.return_value = 0  # gone, so close has nothing to stop
        self.daemon.close()

    def test_daemon_that_exits_at_once_is_an_error(self):
        proc = mock.Mock(poll=mock.Mock(return_value=3), returncode=3)
        with mock.patch.object(scenarios.subprocess, "Popen", return_value=proc), self.assertRaises(RuntimeError) as err:
            self.daemon.start()
        self.assertIn("exited with 3", str(err.exception))
        self.daemon.close()

    def test_daemon_that_never_answers_is_killed(self):
        proc = mock.Mock(poll=mock.Mock(return_value=None))
        with mock.patch.object(scenarios.subprocess, "Popen", return_value=proc), mock.patch.object(scenarios.time, "sleep"), \
                mock.patch.object(scenarios.time, "monotonic", side_effect=itertools.count(step=20)), self.assertRaises(RuntimeError) as err:
            self.daemon.start()
        self.assertIn("did not answer", str(err.exception))
        proc.kill.assert_called_once()
        proc.poll.return_value = -9
        self.daemon.close()

    def test_stop_disconnects_then_terminates(self):
        self.daemon.proc = mock.Mock(poll=mock.Mock(return_value=None))
        with self.answers(0) as vpnc:
            self.assertTrue(self.daemon.stop())
        self.assertEqual(vpnc.call_args.args, ("disconnect", "--wait"))
        self.daemon.proc.terminate.assert_called_once()
        self.daemon.proc.kill.assert_not_called()

    def test_stop_kills_a_daemon_that_ignores_sigterm(self):
        self.daemon.proc = mock.Mock(poll=mock.Mock(return_value=None))
        self.daemon.proc.wait.side_effect = [scenarios.subprocess.TimeoutExpired("nym-vpnd", 30), 0]
        with self.answers(0), self.assertLogs("perfrun.scenarios", "ERROR"):
            self.assertFalse(self.daemon.stop())
        self.daemon.proc.kill.assert_called_once()

    def test_stop_of_a_daemon_that_is_gone_does_nothing(self):
        self.assertTrue(self.daemon.stop())
        self.daemon.proc = mock.Mock(poll=mock.Mock(return_value=0))
        with self.answers(0) as vpnc:
            self.assertTrue(self.daemon.stop())
        vpnc.assert_not_called()

    def test_mode_and_connect_time(self):
        with self.answers(0) as vpnc, mock.patch.object(scenarios.time, "monotonic", side_effect=[10.0, 12.5]):
            self.daemon.set_mode("two-hop")
            self.assertEqual(self.daemon.connect(), 2.5)
            self.daemon.set_mode("mixnet")
        self.assertEqual([c.args for c in vpnc.call_args_list],
                         [("tunnel", "set", "--two-hop", "on"), ("connect", "--wait"), ("tunnel", "set", "--two-hop", "off")])


class RecordingStub:
    """A recording that took no time: what Run needs of capture.Recording."""
    command = "perf record"

    def __init__(self, out):
        self.out = out
        self.start = self.stop = scenarios.capture.datetime(2026, 12, 7, tzinfo=scenarios.capture.timezone.utc)

    def __enter__(self):
        self.out.write_bytes(b"perf")
        return self

    def __exit__(self, *exc):
        pass


class ScenarioDaemon:
    """Counts what a scenario asks of the daemon; connects fail when `failing` says so."""

    def __init__(self, failing=()):
        self.calls = []
        self.failing = list(failing)
        self.proc = mock.Mock(poll=mock.Mock(return_value=None), returncode=None)
        self.pid = 1

    def connect(self):
        self.calls.append("connect")
        if self.failing and self.failing.pop(0):
            raise scenarios.VpncError("nym-vpnc connect failed (1): no gateway")
        return 2.0

    def disconnect(self):
        self.calls.append("disconnect")

    def restart(self):
        self.calls.append("restart")

    def set_mode(self, mode):
        self.calls.append(f"mode {mode}")

    def vpnc(self, *args, **kwargs):
        self.calls.append(" ".join(args))


class ScenarioBodyTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        snapshot = scenarios.ProcSnapshot(cpu_ticks=100, rss_kib=1000, threads=8, fds=20)
        for patch in (
            mock.patch.object(scenarios.capture, "Recording", lambda out, args: RecordingStub(out)),
            mock.patch.object(scenarios.ProcSnapshot, "read", return_value=snapshot),
            mock.patch.object(scenarios.time, "sleep"),
        ):
            patch.start()
            self.addCleanup(patch.stop)

    def run_body(self, name, daemon, **cfg):
        run = scenarios.Run(Config(bin_dir=self.tmp, out=self.tmp / "out", **cfg), daemon, name, 1)
        fn, mode, _ = scenarios.SCENARIOS[name]
        fn(run, mode)
        return run

    def test_cold_connect_restarts_first_and_records_both_ways(self):
        daemon = ScenarioDaemon()
        run = self.run_body("connect-cold-two-hop", daemon)
        self.assertEqual(daemon.calls, ["mode two-hop", "restart", "connect", "disconnect"])
        self.assertEqual(run.metrics["connect_s"], 2.0)
        self.assertEqual(set(run.recordings), {"oncpu", "offcpu"})

    def test_warm_connect_measures_the_second_connect(self):
        daemon = ScenarioDaemon()
        self.run_body("connect-warm-mixnet", daemon)
        self.assertEqual(daemon.calls, ["mode mixnet", "connect", "disconnect", "connect", "disconnect"])

    def test_failed_connect_still_disconnects(self):
        daemon = ScenarioDaemon(failing=[True])
        with self.assertRaises(scenarios.VpncError):
            self.run_body("connect-cold-mixnet", daemon)
        self.assertEqual(daemon.calls[-1], "disconnect")

    def test_throughput_without_a_server_is_skipped_before_connecting(self):
        daemon = ScenarioDaemon()
        with self.assertRaises(scenarios.Skip):
            self.run_body("throughput-mixnet", daemon)
        self.assertEqual(daemon.calls, [])

    def test_throughput_cpu_is_per_megabyte_received(self):
        report = json.dumps({"end": {"sum_received": {"bits_per_second": 8e6, "bytes": 50e6}, "sum_sent": {"retransmits": 3}}})
        done = scenarios.subprocess.CompletedProcess([], 0, report, "")
        daemon = ScenarioDaemon()
        with mock.patch.object(scenarios.subprocess, "run", return_value=done) as iperf, \
                mock.patch.object(scenarios, "delta", return_value={"cpu_s": 2.0}):
            run = self.run_body("throughput-mixnet", daemon, iperf_server="198.51.100.7", iperf_args=["--username", "u"])
        argv = iperf.call_args.args[0]
        self.assertEqual(argv[:4], ["iperf3", "-c", "198.51.100.7", "-R"])  # a download: the daemon receives
        self.assertEqual(argv[-2:], ["--username", "u"])
        self.assertEqual(run.metrics["cpu_ms_per_mbyte"], 40.0)
        self.assertNotIn("mbytes", run.metrics)
        self.assertEqual(daemon.calls[-1], "disconnect")
        self.assertTrue((run.dir / "iperf3.json").exists())

    def test_churn_counts_failures_and_goes_on(self):
        daemon = ScenarioDaemon(failing=[False, True, False])
        with self.assertLogs("perfrun.scenarios", "WARNING"):
            run = self.run_body("churn-mixnet", daemon, churn_cycles=3)
        self.assertEqual(run.metrics["churn_failures"], 1)
        self.assertEqual((run.metrics["connect_s"], run.metrics["connect_s_max"]), (2.0, 2.0))
        self.assertEqual(daemon.calls.count("connect"), 3)

    def test_churn_that_kills_the_daemon_fails(self):
        daemon = ScenarioDaemon()
        daemon.proc.poll.return_value = 1
        with self.assertRaises(RuntimeError):
            self.run_body("churn-mixnet", daemon, churn_cycles=1)

    def test_idle_waits_connected_at_the_low_rate(self):
        daemon = ScenarioDaemon()
        with mock.patch.object(scenarios.capture, "oncpu_args", wraps=scenarios.capture.oncpu_args) as args:
            self.run_body("idle-two-hop", daemon, idle_seconds=5)
        self.assertEqual(args.call_args.args[1], 99)
        scenarios.time.sleep.assert_called_with(5)
        self.assertEqual(daemon.calls, ["mode two-hop", "connect", "disconnect"])


class FinishTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        patch = mock.patch.object(scenarios.capture, "Recording", lambda out, args: RecordingStub(out))
        patch.start()
        self.addCleanup(patch.stop)
        self.run = scenarios.Run(Config(bin_dir=self.tmp, out=self.tmp), ScenarioDaemon(), "connect-warm-mixnet", 2)
        with self.run.oncpu(), self.run.offcpu():
            self.run.metrics["connect_s"] = 2.0

    def finish(self, offcpu_lines):
        with mock.patch.object(scenarios.capture, "perf_script", side_effect=lambda data, out: out), \
                mock.patch.object(scenarios.capture, "fold"), mock.patch.object(scenarios.capture, "flamegraph") as self.flamegraph, \
                mock.patch.object(scenarios.capture, "perf_script_lines", side_effect=offcpu_lines):
            return self.run.finish()

    def test_record_has_metrics_windows_and_off_cpu_stacks(self):
        lines = [
            "nym-vpnd 1/1 [000] 10.000000: sched:sched_switch: prev_comm=nym-vpnd prev_pid=1 prev_prio=120 prev_state=S ==> next_comm=swapper next_pid=0 next_prio=120\n",
            "\tffff0001 tokio::park\n", "\n",
            "swapper 0/0 [000] 10.500000: sched:sched_switch: prev_comm=swapper prev_pid=0 prev_prio=120 prev_state=R ==> next_comm=nym-vpnd next_pid=1 next_prio=120\n",
        ]
        record = self.finish(lambda *a: iter(lines))
        self.assertEqual((record["scenario"], record["repeat"], record["metrics"]), ("connect-warm-mixnet", 2, {"connect_s": 2.0}))
        self.assertEqual(set(record["recordings"]), {"oncpu", "offcpu"})
        self.assertEqual((self.run.dir / "offcpu.folded").read_text(), "nym-vpnd;tokio::park;[wait:S] 500000\n")
        self.assertEqual(json.loads((self.run.dir / "metrics.json").read_text()), record)
        self.assertEqual(self.flamegraph.call_count, 2)

    def test_off_cpu_failure_keeps_the_on_cpu_result(self):
        with self.assertLogs("perfrun.scenarios", "ERROR"):
            record = self.finish(RuntimeError("perf script exited with 1"))
        self.assertIn("perf script exited with 1", record["processing_error"])
        self.assertEqual(record["metrics"], {"connect_s": 2.0})
        self.assertEqual(self.flamegraph.call_count, 1)  # the on-CPU one


if __name__ == "__main__":
    unittest.main()
