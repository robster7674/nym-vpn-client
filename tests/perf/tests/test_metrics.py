import json
import tempfile
import unittest
from pathlib import Path

from perfrun.metrics import ProcSnapshot, delta, parse_cpu_ticks, parse_iperf, parse_ping, parse_status

STAT = "4242 (nym vpnd) (x)) S 1 4242 4242 0 -1 4194560 100 0 0 0 250 50 0 0 20 0 12 0 1000 1 1 18446744073709551615"
STATUS = "Name:\tnym-vpnd\nVmRSS:\t   51200 kB\nThreads:\t12\n"


class MetricsTest(unittest.TestCase):
    def test_cpu_ticks_with_awkward_comm(self):
        self.assertEqual(parse_cpu_ticks(STAT), 300)

    def test_status(self):
        self.assertEqual(parse_status(STATUS), (51200, 12))

    def test_snapshot_reads_proc_layout(self):
        with tempfile.TemporaryDirectory() as d:
            base = Path(d) / "4242"
            (base / "fd").mkdir(parents=True)
            (base / "stat").write_text(STAT)
            (base / "status").write_text(STATUS)
            for i in range(3):
                (base / "fd" / str(i)).touch()
            self.assertEqual(ProcSnapshot.read(4242, Path(d)), ProcSnapshot(300, 51200, 12, 3))

    def test_delta(self):
        d = delta(ProcSnapshot(100, 1000, 10, 5), ProcSnapshot(300, 1500, 11, 7), wall_s=4.0, clk_tck=100)
        self.assertEqual((d["cpu_s"], d["cpu_pct"], d["rss_kib_growth"], d["fds_end"]), (2.0, 50.0, 500, 7))

    def test_ping_counts_duplicates_once_and_reads_loss(self):
        out = (
            "64 bytes from 1.1.1.1: icmp_seq=1 ttl=57 time=100 ms\n"
            "64 bytes from 1.1.1.1: icmp_seq=1 ttl=57 time=180 ms (DUP!)\n"
            "64 bytes from 1.1.1.1: icmp_seq=2 ttl=57 time=120 ms\n"
            "64 bytes from 1.1.1.1: icmp_seq=3 ttl=57 time=110 ms\n"
            "--- 1.1.1.1 ping statistics ---\n4 packets transmitted, 3 received, +1 duplicates, 25% packet loss, time 600ms\n"
        )
        m = parse_ping(out)
        self.assertEqual(m["ping_loss_pct"], 25.0)
        self.assertEqual(m["rtt_ms_p50"], 110.0)

    def test_ping_percentiles_stay_within_observed(self):
        out = "icmp_seq=1 ttl=57 time=10 ms\nicmp_seq=2 ttl=57 time=20 ms\n2 packets transmitted, 2 received, 0% packet loss\n"
        self.assertLessEqual(parse_ping(out)["rtt_ms_p95"], 20)

    def test_iperf(self):
        report = json.dumps({"end": {"sum_received": {"bits_per_second": 12_500_000, "bytes": 46_875_000}, "sum_sent": {"retransmits": 4}}})
        self.assertEqual(parse_iperf(report), {"mbps": 12.5, "mbytes": 46.875, "retransmits": 4})


if __name__ == "__main__":
    unittest.main()
