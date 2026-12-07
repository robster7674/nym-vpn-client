import unittest

from perfrun import capture


class OncpuArgsTest(unittest.TestCase):
    def test_uses_cpu_clock(self):
        # Cloud VMs have no PMU: perf's default cycles event is unsupported there.
        args = capture.oncpu_args(42, 499, "fp")
        self.assertEqual(args[:2], ["-e", "cpu-clock"])
        self.assertIn("42", args)


if __name__ == "__main__":
    unittest.main()
