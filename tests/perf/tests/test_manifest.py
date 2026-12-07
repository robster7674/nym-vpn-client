import unittest
from datetime import datetime, timedelta, timezone

from perfrun.manifest import build_manifest, redact_home

START = datetime(2027, 1, 4, 3, 0, tzinfo=timezone.utc)
ARGS = dict(
    trace_type="perf_script_text", trigger_name="weekly-connect-cold-mixnet", start=START, stop=START + timedelta(seconds=20),
    perf_version="perf version 6.8", command="perf record -F 499 -p 42", kernel="6.8.0-1015-gcp",
    host_token="nym-perf-connect-cold-mixnet", agent_version="nym-perf/abc",
)


class ManifestTest(unittest.TestCase):
    def test_has_exactly_the_schema_fields(self):
        m = build_manifest(**ARGS)
        self.assertEqual(set(m), {"schemaVersion", "traceType", "trigger", "window", "tool", "os", "hostToken", "agentVersion"})
        self.assertEqual(m["schemaVersion"], 1)
        self.assertEqual(m["trigger"], {"name": "weekly-connect-cold-mixnet", "type": "schedule"})
        self.assertEqual(m["tool"]["name"], "perf")
        self.assertEqual(m["os"], {"family": "linux", "build": "6.8.0-1015-gcp"})
        self.assertEqual(m["window"]["startUtc"], "2027-01-04T03:00:00+00:00")

    def test_refuses_naive_window(self):
        with self.assertRaises(ValueError):
            build_manifest(**{**ARGS, "start": START.replace(tzinfo=None)})

    def test_refuses_reversed_window(self):
        with self.assertRaises(ValueError):
            build_manifest(**{**ARGS, "stop": START - timedelta(seconds=1)})

    def test_refuses_unaccepted_trace_type(self):
        with self.assertRaises(ValueError):
            build_manifest(**{**ARGS, "trace_type": "perfetto"})

    def test_refuses_long_trigger_name(self):
        with self.assertRaises(ValueError):
            build_manifest(**{**ARGS, "trigger_name": "x" * 65})

    def test_redacts_home_in_command(self):
        m = build_manifest(**{**ARGS, "command": "perf record -o /home/rob/x.data -p 1"})
        self.assertEqual(m["tool"]["command"], "perf record -o <user>/x.data -p 1")
        self.assertEqual(redact_home("/root/a /rootless"), "<user>/a /rootless")


if __name__ == "__main__":
    unittest.main()
