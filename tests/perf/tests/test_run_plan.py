"""run-plan.sh with the build and perfrun replaced by recorders: the order of work, what each step is given."""
import json
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

PERF = Path(__file__).resolve().parents[1]
# Records its arguments and whether it could see the secret; fails for the refs in FAIL_BUILD.
BUILD = """#!/bin/sh
echo "build $2 $(basename "$3") [$4] secret=${NYM_PERF_MNEMONIC:-none}" >> "$CALLS"
cat > /dev/null
case " $FAIL_BUILD " in *" $2 "*) exit 1 ;; esac
mkdir -p "$3"
"""
# Records each call; `run` leaves a summary.json unless the ref's folder is named in FAIL_RUN or EMPTY_RUN.
PERFRUN = """import json, os, sys
from pathlib import Path
args = sys.argv[1:]
sys.stdin.read()
with open(os.environ["CALLS"], "a") as f:
    f.write("perfrun " + json.dumps({"args": args, "secret": os.environ.get("NYM_PERF_MNEMONIC", "none")}) + "\\n")
if args[0] == "run":
    out, label = Path(args[args.index("--out") + 1]), args[args.index("--label") + 1]
    if out.name in os.environ.get("FAIL_RUN", "").split():
        sys.exit(1)
    if out.name not in os.environ.get("EMPTY_RUN", "").split():
        (out / label).mkdir(parents=True, exist_ok=True)
        (out / label / "summary.json").write_text("{}")
"""
PLAN = """# a comment

v1 clean
v2 clean --repeats 2
origin/develop clean
origin/develop plant-connect-sleep"""  # no newline at the end


class RunPlanTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        harness = self.tmp / "harness"
        (harness / "perfrun").mkdir(parents=True)
        shutil.copy(PERF / "run-plan.sh", harness / "run-plan.sh")
        (harness / "build.sh").write_text(BUILD)
        (harness / "build.sh").chmod(0o755)
        (harness / "perfrun" / "__main__.py").write_text(PERFRUN)
        (self.tmp / "plan.txt").write_text(PLAN)
        (self.tmp / "repo").mkdir()
        self.results = self.tmp / "results"
        self.script = harness / "run-plan.sh"

    def run_plan(self, *common, **env):
        env = {k: v for k, v in os.environ.items() if not k.startswith(("NYM_PERF_", "DUMPTRIAGE_"))} | {"CALLS": str(self.tmp / "calls")} | env
        done = subprocess.run(
            [str(self.script), str(self.tmp / "repo"), str(self.tmp / "plan.txt"), str(self.results), *common],
            capture_output=True, text=True, env=env, input="stdin that no child may read\n",
        )
        builds, perfruns = [], []
        for line in (self.tmp / "calls").read_text().splitlines():
            kind, _, rest = line.partition(" ")
            (builds if kind == "build" else perfruns).append(rest if kind == "build" else json.loads(rest))
        return done, builds, perfruns

    @staticmethod
    def value(call, flag):
        return call["args"][call["args"].index(flag) + 1] if flag in call["args"] else None

    def test_every_line_in_order_then_the_reports(self):
        done, builds, perfruns = self.run_plan("--iperf-server", "198.51.100.7")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual([b.split(" secret")[0] for b in builds], [
            "v1 bin-clean []", "v2 bin-clean []", "origin/develop bin-clean []", "origin/develop bin-plant-connect-sleep [connect-sleep]",
        ])
        runs = [c for c in perfruns if c["args"][0] == "run"]
        self.assertEqual([Path(self.value(c, "--out")).name for c in runs], ["v1", "v2", "origin_develop", "origin_develop"])
        self.assertEqual([self.value(c, "--label") for c in runs], ["clean", "clean", "clean", "plant-connect-sleep"])
        self.assertEqual(self.value(runs[1], "--repeats"), "2")  # the line's own arguments
        self.assertIsNone(self.value(runs[0], "--repeats"))
        self.assertTrue(all(self.value(c, "--iperf-server") == "198.51.100.7" for c in runs))  # the common ones
        self.assertEqual(self.value(runs[3], "--compare-to"), str(self.results / "origin_develop" / "clean"))
        self.assertIsNone(self.value(runs[2], "--compare-to"))
        self.assertTrue(all("--upload" not in c["args"] for c in runs))
        self.assertEqual((self.results / "clean-order.txt").read_text().split(), ["v1", "v2", "origin_develop"])

        # Reports come last, each clean ref against the one before it in the plan.
        self.assertEqual([c["args"][0] for c in perfruns], ["run"] * 4 + ["report"] * 3)
        reports = [(Path(self.value(c, "--current")).name, self.value(c, "--previous")) for c in perfruns[4:]]
        self.assertEqual(reports, [("v1", None), ("v2", str(self.results / "v1")), ("origin_develop", str(self.results / "v2"))])

    def test_first_ref_compares_with_the_previous_run(self):
        _, _, perfruns = self.run_plan(NYM_PERF_PREVIOUS="/earlier/run/develop")
        first_report = next(c for c in perfruns if c["args"][0] == "report")
        self.assertEqual(self.value(first_report, "--previous"), "/earlier/run/develop")

    def test_failed_build_is_skipped_over(self):
        done, builds, perfruns = self.run_plan(FAIL_BUILD="v2 origin/develop")
        self.assertEqual(done.returncode, 1)
        self.assertEqual(len(builds), 3)  # the plant of a ref without a clean build is not built
        self.assertIn("skipping origin/develop plant-connect-sleep", done.stderr)
        self.assertEqual([Path(self.value(c, "--out")).name for c in perfruns if c["args"][0] == "run"], ["v1"])
        self.assertEqual((self.results / "clean-order.txt").read_text().split(), ["v1"])

    def test_failed_or_empty_run_is_no_ones_baseline(self):
        done, _, perfruns = self.run_plan(FAIL_RUN="v1", EMPTY_RUN="v2")
        self.assertEqual(done.returncode, 1)
        reports = [(Path(self.value(c, "--current")).name, self.value(c, "--previous")) for c in perfruns if c["args"][0] == "report"]
        self.assertEqual(reports, [("origin_develop", None)])
        self.assertEqual((self.results / "clean-order.txt").read_text().split(), ["origin_develop"])

    def test_secrets_reach_perfrun_and_not_the_builds(self):
        secrets = self.tmp / "secrets.env"
        secrets.write_text("NYM_PERF_MNEMONIC='some words'\nDUMPTRIAGE_API_KEY=key\n")
        done, builds, perfruns = self.run_plan(NYM_PERF_SECRETS=str(secrets))
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertTrue(all(b.endswith("secret=none") for b in builds))
        runs = [c for c in perfruns if c["args"][0] == "run"]
        self.assertTrue(all(c["secret"] == "some words" for c in runs))
        self.assertTrue(all("--upload" in c["args"] for c in runs))  # a DumpTriage key turns the upload on
        self.assertTrue(all(c["secret"] == "none" for c in perfruns if c["args"][0] == "report"))


if __name__ == "__main__":
    unittest.main()
