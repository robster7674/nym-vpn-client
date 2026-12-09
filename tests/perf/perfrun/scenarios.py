"""The scenarios: nym-vpnd driven through nym-vpnc, each repeat recorded with perf and measured from /proc."""
import json
import logging
import os
import statistics
import subprocess
import time
from dataclasses import dataclass, field
from pathlib import Path

from . import capture, offcpu
from .metrics import ProcSnapshot, delta, parse_iperf, parse_ping

log = logging.getLogger(__name__)

MODES = ("mixnet", "two-hop")
# Secrets the harness needs and the code under test must not see: nym-vpnd and nym-vpnc get an environment without them.
SECRET_VARS = {"NYM_PERF_MNEMONIC", "DUMPTRIAGE_API_KEY", "DUMPTRIAGE_COMPARE_KEY", "IPERF3_PASSWORD"}


def _clean_env() -> dict[str, str]:
    return {k: v for k, v in os.environ.items() if k not in SECRET_VARS}
SOCKET = Path("/var/run/nym-vpn.sock")


@dataclass
class Config:
    bin_dir: Path
    out: Path
    freq: int = 499
    idle_freq: int = 99
    callgraph: str = "fp"
    iperf_server: str | None = None
    iperf_args: list[str] = field(default_factory=list)
    iperf_seconds: int = 30
    ping_target: str = "1.1.1.1"
    idle_seconds: int = 1800
    churn_cycles: int = 50


class Daemon:
    """nym-vpnd run in the foreground as root. `run-with-args` is `run-as-service` on Linux except that it logs to stdout,
    which goes to nym-vpnd.log in the results; as a service it would log to its own log folder instead."""

    def __init__(self, cfg: Config):
        self.cfg = cfg
        self.proc: subprocess.Popen | None = None
        self.log = None

    @property
    def pid(self) -> int:
        assert self.proc is not None
        return self.proc.pid

    def vpnc(self, *args: str, timeout: float = 180, check: bool = True) -> subprocess.CompletedProcess:
        """With check, a non-zero exit or a timeout raises; without, both come back as a result (a timeout as 124), so a
        caller that only wants to try something never has it escape. Neither error carries the command line."""
        argv = [str(self.cfg.bin_dir / "nym-vpnc"), *args]
        try:
            result = subprocess.run(argv, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=timeout, env=_clean_env())
        except subprocess.TimeoutExpired:
            result = subprocess.CompletedProcess(argv, 124, "", f"nym-vpnc {args[0]} timed out after {timeout:.0f} s")
        if check and result.returncode:
            raise VpncError(f"nym-vpnc {args[0]} failed ({result.returncode}): {(result.stderr or result.stdout).strip()[-500:]}")
        return result

    def start(self) -> None:
        self.cfg.out.mkdir(parents=True, exist_ok=True)
        if SOCKET.exists() and self.vpnc("info", timeout=10, check=False).returncode == 0:
            # Something else answers on the socket: measuring it would be measuring the wrong daemon.
            raise RuntimeError("another nym-vpnd already answers on the socket")
        if self.log is None:
            self.log = (self.cfg.out / "nym-vpnd.log").open("a")
        self.proc = subprocess.Popen(
            [str(self.cfg.bin_dir / "nym-vpnd"), "-v", "run-with-args"], stdin=subprocess.DEVNULL, stdout=self.log, stderr=subprocess.STDOUT,
            env=_clean_env(),
        )
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError(f"nym-vpnd exited with {self.proc.returncode}, see {self.log.name}")
            if SOCKET.exists() and self.vpnc("info", timeout=10, check=False).returncode == 0 and self.proc.poll() is None:
                return
            time.sleep(0.5)
        # Alive but not answering is no use, and would make every later call wait out its timeout.
        self.proc.kill()
        self.proc.wait()
        raise RuntimeError("nym-vpnd did not answer within 60 s: killed")

    def close(self) -> None:
        self.stop()
        if self.log is not None:
            self.log.close()
            self.log = None

    def stop(self) -> bool:
        """False if nym-vpnd had to be killed."""
        if self.proc is None or self.proc.poll() is not None:
            return True
        self.vpnc("disconnect", "--wait", timeout=60, check=False)
        self.proc.terminate()
        try:
            self.proc.wait(timeout=30)
        except subprocess.TimeoutExpired:
            log.error("nym-vpnd did not stop within 30 s: killed")
            self.proc.kill()
            self.proc.wait()
            return False
        return True

    def restart(self) -> None:
        self.stop()
        self.start()

    def set_mode(self, mode: str) -> None:
        self.vpnc("tunnel", "set", "--two-hop", "on" if mode == "two-hop" else "off")

    def connect(self) -> float:
        began = time.monotonic()
        self.vpnc("connect", "--wait")
        return time.monotonic() - began

    def disconnect(self) -> None:
        # Also after a failed or timed-out connect, so the next run starts disconnected; its own failure is logged only.
        result = self.vpnc("disconnect", "--wait", timeout=60, check=False)
        if result.returncode:
            log.warning("disconnect failed: %s", result.stderr.strip())


class VpncError(subprocess.SubprocessError):
    pass


class Run:
    """One repeat of one scenario: its folder, its recordings, its metrics."""

    def __init__(self, cfg: Config, daemon: Daemon, scenario: str, repeat: int):
        self.cfg, self.daemon, self.scenario = cfg, daemon, scenario
        self.dir = cfg.out / scenario / str(repeat)
        self.dir.mkdir(parents=True, exist_ok=True)
        self.metrics: dict = {}
        self.recordings: dict[str, capture.Recording] = {}
        self.pid: int | None = None  # the daemon recorded, which a restart after a failure replaces

    def oncpu(self, freq: int | None = None) -> capture.Recording:
        self.pid = self.daemon.pid
        rec = capture.Recording(self.dir / "oncpu.data", capture.oncpu_args(self.daemon.pid, freq or self.cfg.freq, self.cfg.callgraph))
        self.recordings["oncpu"] = rec
        return rec

    def offcpu(self) -> capture.Recording:
        self.pid = self.daemon.pid
        rec = capture.Recording(self.dir / "offcpu.data", capture.offcpu_args())
        self.recordings["offcpu"] = rec
        return rec

    def measure(self, body) -> None:
        before = ProcSnapshot.read(self.daemon.pid)
        began = time.monotonic()
        body()
        self.metrics.update(delta(before, ProcSnapshot.read(self.daemon.pid), time.monotonic() - began))

    def finish(self) -> dict:
        title = f"{self.scenario} #{self.dir.name}"
        if "oncpu" in self.recordings and (self.dir / "oncpu.data").exists():
            script = capture.perf_script(self.dir / "oncpu.data", self.dir / "oncpu.perf-script.txt")
            folded = capture.fold(script, self.dir / "oncpu.folded")
            capture.flamegraph(folded, self.dir / "oncpu.svg", f"{title}: on CPU")
        offcpu_error = None
        if "offcpu" in self.recordings and (self.dir / "offcpu.data").exists():
            # System-wide and large: folded as it streams, not written out; offcpu.data stays for a re-run. A failure
            # here costs the off-CPU view only, not the on-CPU recording that is uploaded.
            try:
                lines = capture.perf_script_lines(self.dir / "offcpu.data", capture.OFFCPU_SCRIPT_FIELDS)
                folded = self.dir / "offcpu.folded"
                stacks = offcpu.fold_offcpu(lines, self.pid)
                folded.write_text(offcpu.format_folded(stacks))
                if stacks:
                    capture.flamegraph(folded, self.dir / "offcpu.svg", f"{title}: off CPU", countname="us", colors="io")
            except Exception as exc:
                log.error("%s: off-CPU processing failed: %s", title, exc)
                offcpu_error = str(exc)
        recs = {
            name: {"command": r.command, "start": r.start.isoformat(), "stop": r.stop.isoformat()}
            for name, r in self.recordings.items() if r.start and r.stop
        }
        record = {"scenario": self.scenario, "repeat": int(self.dir.name), "metrics": self.metrics, "recordings": recs}
        if offcpu_error:
            record["processing_error"] = f"off-CPU: {offcpu_error}"
        (self.dir / "metrics.json").write_text(json.dumps(record, indent=2) + "\n")
        return record


def _connect_cold(run: Run, mode: str) -> None:
    run.daemon.set_mode(mode)
    run.daemon.restart()
    try:
        with run.oncpu(), run.offcpu():
            run.measure(lambda: run.metrics.update(connect_s=round(run.daemon.connect(), 3)))
    finally:
        run.daemon.disconnect()


def _connect_warm(run: Run, mode: str) -> None:
    run.daemon.set_mode(mode)
    # Warm: the daemon has connected once already, with this mode.
    try:
        run.daemon.connect()
        run.daemon.disconnect()
        with run.oncpu(), run.offcpu():
            run.measure(lambda: run.metrics.update(connect_s=round(run.daemon.connect(), 3)))
    finally:
        run.daemon.disconnect()


def _throughput(run: Run, mode: str) -> None:
    cfg = run.cfg
    if not cfg.iperf_server:
        raise Skip("no --iperf-server")
    run.daemon.set_mode(mode)
    run.daemon.connect()
    try:
        argv = ["iperf3", "-c", cfg.iperf_server, "-R", "-J", "-t", str(cfg.iperf_seconds), *cfg.iperf_args]
        out = {}

        def body():
            out["report"] = subprocess.run(argv, capture_output=True, text=True, check=True, timeout=cfg.iperf_seconds + 60).stdout

        with run.oncpu():
            run.measure(body)
        (run.dir / "iperf3.json").write_text(out["report"])
        run.metrics.update(parse_iperf(out["report"]))
        megabytes = run.metrics.pop("mbytes")  # what iperf3 received, not what the duration implies
        if megabytes:
            run.metrics["cpu_ms_per_mbyte"] = round(run.metrics["cpu_s"] * 1000 / megabytes, 3)
    finally:
        run.daemon.disconnect()


def _latency(run: Run, mode: str) -> None:
    run.daemon.set_mode(mode)
    run.daemon.connect()
    try:
        out = subprocess.run(["ping", "-c", "100", "-i", "0.2", run.cfg.ping_target], capture_output=True, text=True, timeout=120).stdout
        (run.dir / "ping.txt").write_text(out)
        run.metrics.update(parse_ping(out))
    finally:
        run.daemon.disconnect()


def _idle(run: Run, mode: str) -> None:
    run.daemon.set_mode(mode)
    run.daemon.connect()
    try:
        with run.oncpu(run.cfg.idle_freq):
            run.measure(lambda: time.sleep(run.cfg.idle_seconds))
    finally:
        run.daemon.disconnect()


def _churn(run: Run, mode: str) -> None:
    run.daemon.set_mode(mode)
    times, failures = [], 0

    def body():
        nonlocal failures
        for _ in range(run.cfg.churn_cycles):
            try:
                times.append(run.daemon.connect())
                run.daemon.disconnect()
            except subprocess.SubprocessError as exc:
                failures += 1
                log.warning("churn cycle failed: %s", exc)
                run.daemon.vpnc("disconnect", "--wait", timeout=60, check=False)

    with run.oncpu(run.cfg.idle_freq):
        run.measure(body)
    run.metrics["churn_failures"] = failures
    if times:
        run.metrics.update(connect_s=round(statistics.median(times), 3), connect_s_max=round(max(times), 3))
    if run.daemon.proc.poll() is not None:
        raise RuntimeError(f"nym-vpnd exited during churn with {run.daemon.proc.returncode}")


class Skip(Exception):
    pass


# name -> (function, mode, default repeats)
SCENARIOS = {
    **{f"connect-cold-{m}": (_connect_cold, m, 5) for m in MODES},
    **{f"connect-warm-{m}": (_connect_warm, m, 5) for m in MODES},
    **{f"throughput-{m}": (_throughput, m, 5) for m in MODES},
    **{f"latency-{m}": (_latency, m, 5) for m in MODES},
    **{f"idle-{m}": (_idle, m, 1) for m in MODES},
    "churn-mixnet": (_churn, "mixnet", 1),
}


def run_scenarios(cfg: Config, names: list[str], repeats: int | None) -> list[dict]:
    daemon = Daemon(cfg)
    records = []
    try:
        daemon.start()
        mnemonic = os.environ.get("NYM_PERF_MNEMONIC")
        if mnemonic:
            # Already stored is fine: the connect below fails loudly if there is no account at all. vpnc never puts the
            # command line, which holds the mnemonic, into an error.
            result = daemon.vpnc("account", "set", mnemonic, check=False)
            if result.returncode:
                log.warning("account set exited with %d (an account may be stored already): %s", result.returncode, result.stderr.strip())
        for name in names:
            if daemon.proc.poll() is not None:
                break  # the daemon could not be restarted: what has been recorded is kept
            fn, mode, default = SCENARIOS[name]
            for i in range(1, (repeats or default) + 1):
                run = Run(cfg, daemon, name, i)
                log.info("%s #%d", name, i)
                try:
                    fn(run, mode)
                except Skip as exc:
                    log.warning("%s skipped: %s", name, exc)
                    break
                except Exception as exc:  # one failed repeat must not cost the rest of the plan
                    log.error("%s #%d failed: %s", name, i, exc)
                    run.metrics["failed"] = str(exc)
                    if daemon.proc.poll() is not None:
                        try:
                            daemon.start()
                        except Exception as restart:
                            log.error("nym-vpnd did not restart, stopping the run here: %s", restart)
                try:
                    records.append(run.finish())
                except Exception as exc:
                    # The measurements stand; only the profiles are missing, so the repeat is not counted as failed.
                    log.error("%s #%d: processing the recordings failed: %s", name, i, exc)
                    records.append({"scenario": name, "repeat": i, "metrics": run.metrics, "recordings": {}, "processing_error": str(exc)})
                if daemon.proc.poll() is not None:
                    break
    finally:
        daemon.close()
    return records
