import os
import shutil
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from perfrun import capture

# Stands in for perf: `record` writes its output file and waits for the SIGINT that ends a recording, `script` prints
# a header and a sample; PERF_FAILS makes either exit with an error.
PERF = """#!/bin/sh
if [ -n "$PERF_FAILS" ]; then echo "perf: no such event" >&2; exit 1; fi
case "$1" in
  record)
    echo data > "$4"
    trap 'exit 0' INT
    while :; do sleep 0.05; done ;;
  script)
    echo "$@" > "$(dirname "$3")/script-args"
    printf '# cmdline : perf record\\nnym-vpnd 1 cpu-clock:\\n\\tffff main\\n' ;;
esac
"""
COLLAPSE = """#!/bin/sh
cat
"""


class ToolsTest(unittest.TestCase):
    """Recording and processing against stand-in perf and inferno binaries on the PATH."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        self.tool("perf", PERF)
        patch = mock.patch.dict("os.environ", {"PATH": f"{self.bin}:{os.environ['PATH']}"})
        patch.start()
        self.addCleanup(patch.stop)

    def tool(self, name, body):
        (self.bin / name).write_text(body)
        (self.bin / name).chmod(0o755)

    def test_recording_lasts_the_block_and_ends_cleanly(self):
        rec = capture.Recording(self.tmp / "oncpu.data", capture.oncpu_args(1, 499, "fp"))
        with rec:
            self.assertIsNone(rec.proc.poll())
        self.assertIsNotNone(rec.proc.poll())
        self.assertTrue((self.tmp / "oncpu.data").exists())
        self.assertLessEqual(rec.start, rec.stop)
        self.assertEqual(rec.command, f"perf record -q -o {self.tmp}/oncpu.data -e cpu-clock -F 499 --call-graph fp -p 1")

    def test_recording_that_cannot_start_says_why(self):
        rec = capture.Recording(self.tmp / "oncpu.data", capture.offcpu_args())
        with mock.patch.dict("os.environ", {"PERF_FAILS": "1"}), self.assertRaises(RuntimeError) as err:
            with rec:
                self.fail("the block ran without a recording")
        self.assertIn("no such event", str(err.exception))
        self.assertIn("no such event", (self.tmp / "oncpu.perf.log").read_text())

    def test_script_text_has_the_header_unless_fields_are_asked_for(self):
        out = capture.perf_script(self.tmp / "oncpu.data", self.tmp / "oncpu.perf-script.txt")
        self.assertTrue(out.read_text().startswith("# cmdline"))
        self.assertIn("--header", (self.tmp / "script-args").read_text())
        capture.perf_script(self.tmp / "oncpu.data", self.tmp / "fields.txt", "comm,pid")
        self.assertIn("-F comm,pid", (self.tmp / "script-args").read_text())
        self.assertNotIn("--header", (self.tmp / "script-args").read_text())

    def test_script_text_has_its_long_names_shortened(self):
        generic = "tokio::spawn<hyper::H2Stream<" + "x" * 5000 + ">>"
        self.tool("perf", f"#!/bin/sh\nprintf '# header\\n\\tffff {generic}+0x10 (inlined)\\n'\n")
        out = capture.perf_script(self.tmp / "oncpu.data", self.tmp / "oncpu.perf-script.txt")
        self.assertEqual(out.read_text(), "# header\n\tffff tokio::spawn<hyper::H2Stream<…>>+0x10 (inlined)\n")

    def test_failed_script_is_raised(self):
        with mock.patch.dict("os.environ", {"PERF_FAILS": "1"}), self.assertRaises(capture.subprocess.CalledProcessError):
            capture.perf_script(self.tmp / "oncpu.data", self.tmp / "oncpu.perf-script.txt")

    def test_script_lines_stream_and_a_failure_is_raised(self):
        lines = list(capture.perf_script_lines(self.tmp / "offcpu.data", capture.OFFCPU_SCRIPT_FIELDS))
        self.assertEqual(len(lines), 3)
        with mock.patch.dict("os.environ", {"PERF_FAILS": "1"}), self.assertRaises(RuntimeError):
            list(capture.perf_script_lines(self.tmp / "offcpu.data", capture.OFFCPU_SCRIPT_FIELDS))

    def test_script_lines_stopped_early_kill_perf_without_a_failure(self):
        # A perf that never stops writing: closed early, it must be killed, not waited on or reported as failed.
        self.tool("perf", "#!/bin/sh\necho $$ > \"$(dirname \"$3\")/perf.pid\"\nexec yes 'x 1 2 3'\n")
        lines = capture.perf_script_lines(self.tmp / "offcpu.data", capture.OFFCPU_SCRIPT_FIELDS)
        self.assertEqual(next(lines), "x 1 2 3\n")
        lines.close()  # raises if the exit status were still checked
        pid = int((self.tmp / "perf.pid").read_text())
        with self.assertRaises(ProcessLookupError):
            os.kill(pid, 0)

    def test_fold_leaves_the_header_out(self):
        self.tool("inferno-collapse-perf", COLLAPSE)
        script = capture.perf_script(self.tmp / "oncpu.data", self.tmp / "oncpu.perf-script.txt")
        folded = capture.fold(script, self.tmp / "oncpu.folded")
        self.assertEqual(folded.read_text(), "nym-vpnd 1 cpu-clock:\n\tffff main\n")

    def test_failed_collapse_is_raised(self):
        self.tool("inferno-collapse-perf", "#!/bin/sh\ncat > /dev/null\nexit 3\n")
        script = capture.perf_script(self.tmp / "oncpu.data", self.tmp / "oncpu.perf-script.txt")
        with self.assertRaises(RuntimeError):
            capture.fold(script, self.tmp / "oncpu.folded")

    def test_without_inferno_the_drawing_is_skipped_not_failed(self):
        script = capture.perf_script(self.tmp / "oncpu.data", self.tmp / "oncpu.perf-script.txt")
        with mock.patch.object(capture.shutil, "which", return_value=None), self.assertLogs("perfrun.capture", "WARNING"):
            self.assertIsNone(capture.fold(script, self.tmp / "oncpu.folded"))
            self.assertIsNone(capture.flamegraph(None, self.tmp / "oncpu.svg", "title"))
            self.assertIsNone(capture.diff_flamegraph(script, script, self.tmp / "diff.svg", "title"))
        self.assertFalse((self.tmp / "oncpu.folded").exists())


class OncpuArgsTest(unittest.TestCase):
    def test_uses_cpu_clock(self):
        # Cloud VMs have no PMU: perf's default cycles event is unsupported there.
        args = capture.oncpu_args(42, 499, "fp")
        self.assertEqual(args[:2], ["-e", "cpu-clock"])
        self.assertIn("42", args)


if __name__ == "__main__":
    unittest.main()
