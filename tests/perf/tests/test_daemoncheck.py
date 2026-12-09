import unittest

from perfrun.daemoncheck import folded_stats, problems

ONCPU = (
    "nym-vpnd;std::sys::thread::start;tokio::runtime::task::poll;nym_vpnd::service::handle_info 6\n"
    "nym-vpnd;[unknown];epoll_wait 2\n"
)
OFFCPU = "nym-vpnd;tokio::park;[wait:S] 59000000\n"
METRICS = {"cpu_s": 0.4}


class FoldedStatsTest(unittest.TestCase):
    def test_counts_are_weighted(self):
        stats = folded_stats(ONCPU)
        self.assertEqual((stats["total"], stats["own"]), (8, 6))
        self.assertEqual(stats["unnamed_frames_pct"], 9.1)  # 2 of 22 frames

    def test_frames_with_spaces_and_junk_lines(self):
        stats = folded_stats("nym-vpnd;<nym_vpn_lib::Tunnel as core::future::Future>::poll 3\n\nnot a stack\n")
        self.assertEqual((stats["total"], stats["own"]), (3, 3))

    def test_empty(self):
        self.assertEqual(folded_stats(""), {"total": 0, "own": 0, "unnamed_frames_pct": None})


class ProblemsTest(unittest.TestCase):
    def test_good_recording_has_none(self):
        self.assertEqual(problems(ONCPU, OFFCPU, METRICS, None, True), [])

    def test_stripped_build_is_found(self):
        found = problems("nym-vpnd;[unknown];[unknown] 5\n", OFFCPU, METRICS, None, True)
        self.assertEqual(len(found), 1)
        self.assertIn("symbols", found[0])

    def test_mostly_unnamed_frames_are_found(self):
        found = problems("nym-vpnd;[unknown];[unknown];nym_vpnd::main 5\n", OFFCPU, METRICS, None, True)
        self.assertEqual(found, ["66.7% of on-CPU frames have no symbol"])
        # inferno names the binary when perf knows it: still no symbol.
        found = problems("nym-vpnd;[nym-vpnd];[nym-vpnd];nym_vpnd::main 5\n", OFFCPU, METRICS, None, True)
        self.assertEqual(found, ["66.7% of on-CPU frames have no symbol"])

    def test_daemon_that_died_is_found(self):
        self.assertEqual(problems(ONCPU, OFFCPU, METRICS, 101, True), ["nym-vpnd exited by itself with 101"])

    def test_every_missing_part_is_named(self):
        found = problems(None, None, {}, None, False)
        self.assertEqual(len(found), 4)

    def test_empty_recordings_are_found(self):
        found = problems("", "", METRICS, None, True)
        self.assertEqual(len(found), 2)


if __name__ == "__main__":
    unittest.main()
