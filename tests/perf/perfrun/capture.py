"""perf recordings and what is made from them: perf script text, folded stacks, flamegraphs.

Folding and drawing use inferno (inferno-collapse-perf, inferno-flamegraph, inferno-diff-folded); without it those steps are
skipped and said so, the recording and its perf script text are still kept."""
import logging
import shlex
import shutil
import signal
import subprocess
import time
from datetime import datetime, timezone
from collections.abc import Iterator
from pathlib import Path

from .symbols import shorten

log = logging.getLogger(__name__)

OFFCPU_SCRIPT_FIELDS = "comm,pid,tid,cpu,time,event,trace,ip,sym"


def perf_version() -> str:
    return subprocess.run(["perf", "--version"], check=True, capture_output=True, text=True).stdout.strip()


def oncpu_args(pid: int, freq: int, callgraph: str) -> list[str]:
    # cpu-clock, not perf's default cycles: cloud VMs (GCE among them) have no PMU, and the timer works everywhere.
    return ["-e", "cpu-clock", "-F", str(freq), "--call-graph", callgraph, "-p", str(pid)]


def offcpu_args() -> list[str]:
    # System-wide: a thread's switch back in is recorded in the context of the task it replaces.
    return ["-e", "sched:sched_switch", "-g", "-a"]


def perf_script_lines(data: Path, fields: str) -> Iterator[str]:
    """`perf script -F <fields>` output, line by line, without keeping it: for the large system-wide recordings."""
    proc = subprocess.Popen(["perf", "script", "-i", str(data), "-F", fields], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, errors="replace")
    try:
        yield from proc.stdout
    except BaseException:
        # The consumer stopped early (its own error, or the generator was closed): perf would stay blocked on the pipe
        # until then, and its exit status says nothing about why.
        proc.kill()
        proc.wait()
        raise
    finally:
        proc.stdout.close()
    if proc.wait() != 0:
        raise RuntimeError(f"perf script -i {data} exited with {proc.returncode}")


class Recording:
    """`perf record` for the length of a `with` block, stopped with SIGINT as perf expects."""

    def __init__(self, out: Path, args: list[str]):
        self.out = out
        # perf's own messages go to a file: a pipe nobody reads during a long recording would fill and stall perf.
        self.log = out.with_suffix(".perf.log")
        self.argv = ["perf", "record", "-q", "-o", str(out), *args]
        self.start: datetime | None = None
        self.stop: datetime | None = None

    @property
    def command(self) -> str:
        return shlex.join(self.argv)

    def __enter__(self) -> "Recording":
        with self.log.open("w") as log_file:
            self.proc = subprocess.Popen(self.argv, stdin=subprocess.DEVNULL, stderr=log_file)
        time.sleep(1)  # perf opens its events before the workload starts
        if self.proc.poll() is not None:
            raise RuntimeError(f"perf record exited at once: {self.log.read_text().strip()}")
        self.start = datetime.now(timezone.utc)
        return self

    def __exit__(self, *exc) -> None:
        self.stop = datetime.now(timezone.utc)
        self.proc.send_signal(signal.SIGINT)
        try:
            self.proc.wait(timeout=120)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            raise
        if self.proc.returncode not in (0, -signal.SIGINT) and exc[0] is None:
            raise RuntimeError(f"perf record failed ({self.proc.returncode}): {self.log.read_text().strip()[-2000:]}")


def perf_script(data: Path, out: Path, fields: str | None = None) -> Path:
    """`perf script --header` text, the form DumpTriage's perf_script_text takes; with `fields`, those fields and no header."""
    argv = ["perf", "script", "-i", str(data)]
    argv += ["-F", fields] if fields else ["--header"]
    with out.open("w") as f, subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, errors="replace") as proc:
        for line in proc.stdout:  # streamed: unshortened, a recording of nym-vpnd is hundreds of KB per sample
            f.write(shorten(line.rstrip("\n")) + "\n")
    if proc.returncode:
        raise subprocess.CalledProcessError(proc.returncode, argv)
    return out


def _have(tool: str) -> bool:
    if shutil.which(tool):
        return True
    log.warning("%s is not installed: skipped", tool)
    return False


def fold(script: Path, out: Path) -> Path | None:
    if not _have("inferno-collapse-perf"):
        return None
    # The --header lines are comments to perf, not to every collapser: leave them out.
    with script.open() as src, out.open("w") as dst:
        proc = subprocess.Popen(["inferno-collapse-perf", "--all"], stdin=subprocess.PIPE, stdout=dst, text=True)
        for line in src:  # streamed: a long recording's script is hundreds of MB
            if not line.startswith("#"):
                proc.stdin.write(line)
        proc.stdin.close()
        if proc.wait():
            raise RuntimeError(f"inferno-collapse-perf exited with {proc.returncode}")
    return out


def flamegraph(folded: Path, out: Path, title: str, countname: str = "samples", colors: str = "rust") -> Path | None:
    if folded is None or not _have("inferno-flamegraph"):
        return None
    with folded.open() as src, out.open("w") as f:
        subprocess.run(
            ["inferno-flamegraph", "--title", title, "--countname", countname, "--colors", colors],
            stdin=src, check=True, stdout=f,
        )
    return out


def diff_flamegraph(before: Path, after: Path, out: Path, title: str) -> Path | None:
    """Red where `after` spends more than `before`, blue where less (inferno normalises the two totals)."""
    if not (_have("inferno-diff-folded") and _have("inferno-flamegraph")):
        return None
    diff = subprocess.run(["inferno-diff-folded", "--normalize", str(before), str(after)], check=True, capture_output=True, text=True).stdout
    with out.open("w") as f:
        subprocess.run(["inferno-flamegraph", "--title", title], input=diff, check=True, stdout=f, text=True)
    return out
