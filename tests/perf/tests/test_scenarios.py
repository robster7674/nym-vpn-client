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


if __name__ == "__main__":
    unittest.main()
