"""Process counters from /proc and throughput from iperf3, as plain numbers for metrics.json."""
import json
import os
import re
import statistics
from dataclasses import dataclass
from pathlib import Path


def parse_cpu_ticks(stat: str) -> int:
    """utime + stime from /proc/<pid>/stat. The comm field can hold spaces and parentheses, so split after the last ')'."""
    fields = stat.rsplit(")", 1)[1].split()
    # fields[0] is state (field 3); utime and stime are fields 14 and 15.
    return int(fields[11]) + int(fields[12])


def parse_status(status: str) -> tuple[int, int]:
    """(VmRSS in KiB, thread count) from /proc/<pid>/status."""
    values = {}
    for line in status.splitlines():
        key, _, rest = line.partition(":")
        values[key] = rest.split()
    return int(values["VmRSS"][0]), int(values["Threads"][0])


@dataclass
class ProcSnapshot:
    cpu_ticks: int
    rss_kib: int
    threads: int
    fds: int

    @classmethod
    def read(cls, pid: int, proc: Path = Path("/proc")) -> "ProcSnapshot":
        base = proc / str(pid)
        rss, threads = parse_status((base / "status").read_text())
        return cls(
            cpu_ticks=parse_cpu_ticks((base / "stat").read_text()),
            rss_kib=rss,
            threads=threads,
            fds=len(os.listdir(base / "fd")),
        )


def delta(before: ProcSnapshot, after: ProcSnapshot, wall_s: float, clk_tck: int | None = None) -> dict:
    clk_tck = clk_tck or os.sysconf("SC_CLK_TCK")
    cpu_s = (after.cpu_ticks - before.cpu_ticks) / clk_tck
    return {
        "wall_s": round(wall_s, 3),
        "cpu_s": round(cpu_s, 3),
        "cpu_pct": round(100 * cpu_s / wall_s, 2) if wall_s > 0 else None,
        "rss_kib_start": before.rss_kib,
        "rss_kib_end": after.rss_kib,
        "rss_kib_growth": after.rss_kib - before.rss_kib,
        "threads_end": after.threads,
        "fds_start": before.fds,
        "fds_end": after.fds,
        "fds_growth": after.fds - before.fds,
    }


_PING_REPLY = re.compile(r"icmp_seq=(\d+).*?time=([\d.]+) ms")
_PING_LOSS = re.compile(r"([\d.]+)% packet loss")


def parse_ping(output: str) -> dict:
    """Round-trip percentiles and loss from `ping` output. A duplicate reply (DUP!) is counted once, and the loss is
    ping's own summary, so neither depends on the probe count."""
    rtts = {}
    for seq, rtt in _PING_REPLY.findall(output):
        rtts.setdefault(seq, float(rtt))
    out = {}
    loss = _PING_LOSS.search(output)
    if loss:
        out["ping_loss_pct"] = float(loss.group(1))
    values = sorted(rtts.values())
    if len(values) >= 2:
        q = statistics.quantiles(values, n=100, method="inclusive")  # within the observed range, also for few replies
        out.update(rtt_ms_p50=round(q[49], 2), rtt_ms_p95=round(q[94], 2), rtt_ms_jitter=round(statistics.pstdev(values), 2))
    return out


def parse_iperf(report: str) -> dict:
    """Received Mbps and megabytes, and retransmits, from `iperf3 -J`."""
    end = json.loads(report)["end"]
    return {
        "mbps": round(end["sum_received"]["bits_per_second"] / 1e6, 3),
        "mbytes": end["sum_received"]["bytes"] / 1e6,
        "retransmits": end.get("sum_sent", {}).get("retransmits"),
    }
