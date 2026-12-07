import json
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from perfrun import cli, dumptriage
from perfrun.dumptriage import Client, multipart


class MultipartTest(unittest.TestCase):
    def test_fields_and_file(self):
        body, ctype = multipart({"manifest": '{"a":1}'}, "file", "t.txt", b"stack\n")
        boundary = ctype.split("boundary=")[1]
        self.assertIn(b'name="manifest"\r\n\r\n{"a":1}\r\n', body)
        self.assertIn(b'name="file"; filename="t.txt"', body)
        self.assertTrue(body.endswith(f"--{boundary}--\r\n".encode()))

    def test_https_only(self):
        with self.assertRaises(ValueError):
            Client("k", "http://api.example")

    def test_upload_cap(self):
        with tempfile.TemporaryDirectory() as d, mock.patch.object(dumptriage, "MAX_UPLOAD_BYTES", 3):
            path = Path(d) / "t.txt"
            path.write_text("four")
            with self.assertRaises(ValueError):
                Client("k").upload(path, {})


def record(scenario, repeat):
    return {"scenario": scenario, "repeat": repeat, "metrics": {"connect_s": 1.0},
            "recordings": {"oncpu": {"command": "perf record", "start": "2027-01-04T03:00:00+00:00", "stop": "2027-01-04T03:00:10+00:00"}}}


class UploadFlowTest(unittest.TestCase):
    def run_upload(self, out, records, label, compare_to=None):
        client = mock.Mock()
        client.upload.side_effect = lambda path, manifest: {"id": manifest["hostToken"]}
        client.compare.side_effect = lambda trace_id, baseline=None: {"id": f"cmp:{trace_id}:{baseline}"}
        for r in records:
            d = out / r["scenario"] / str(r["repeat"])
            d.mkdir(parents=True, exist_ok=True)
            (d / "oncpu.perf-script.txt").write_text("# header\n")
        with mock.patch.object(cli, "Client", return_value=client), mock.patch.object(cli.capture, "perf_version", return_value="perf 6.8"), \
                mock.patch.dict("os.environ", {"DUMPTRIAGE_API_KEY": "k", "NYM_PERF_HARNESS_COMMIT": "abc"}):
            cli.upload(out, records, label, "nym-perf", compare_to)
        return json.loads((out / "dumptriage.json").read_text()), client

    def test_weekly_and_control(self):
        with tempfile.TemporaryDirectory() as d:
            out = Path(d) / "clean"
            failed = record("s", 3) | {"metrics": {"failed": "x"}}
            done, client = self.run_upload(out, [record("s", 1), record("s", 2), failed], "clean")
            self.assertEqual(done["weekly"], {"s": "nym-perf-s"})
            self.assertEqual(done["control"], {"s": "nym-perf-s-control"})
            self.assertEqual([(c["trace"], c["baseline"]) for c in done["pending"]], [("nym-perf-s", None), ("nym-perf-s-control", "nym-perf-s")])
            client.compare.assert_not_called()  # an upload-scope key cannot compare
            manifest = json.loads((out / "s" / "1" / "manifest.json").read_text())
            self.assertEqual(manifest["trigger"], {"name": "weekly-s", "type": "schedule"})
            self.assertEqual(client.upload.call_count, 2)

    def test_plant_compares_with_clean(self):
        with tempfile.TemporaryDirectory() as d:
            clean = Path(d) / "clean"
            clean.mkdir()
            (clean / "dumptriage.json").write_text(json.dumps({"weekly": {"s": "clean-id"}}))
            done, _ = self.run_upload(Path(d) / "plant-x", [record("s", 1), record("s", 2)], "plant-x", clean)
            self.assertEqual(done["plant"], {"s": "nym-perf-s-plant-x"})
            self.assertEqual(done["pending"][0]["baseline"], "clean-id")
            self.assertEqual(done["pending"][0]["expect"], "regression")

    def test_one_failure_does_not_stop_the_rest(self):
        with tempfile.TemporaryDirectory() as d:
            client = mock.Mock()
            client.upload.side_effect = [RuntimeError("413"), {"id": "t2"}]
            out = Path(d) / "clean"
            for s in ("a", "b"):
                (out / s / "1").mkdir(parents=True)
                (out / s / "1" / "oncpu.perf-script.txt").write_text("#\n")
            with mock.patch.object(cli, "Client", return_value=client), mock.patch.object(cli.capture, "perf_version", return_value="p"), \
                    mock.patch.dict("os.environ", {"DUMPTRIAGE_API_KEY": "k", "NYM_PERF_HARNESS_COMMIT": "abc"}):
                cli.upload(out, [record("a", 1), record("b", 1)], "clean", "nym-perf", None)
            done = json.loads((out / "dumptriage.json").read_text())
            self.assertEqual(done["weekly"], {"b": "t2"})
            self.assertEqual(len(done["errors"]), 1)

    def test_plant_without_clean_uploads_is_kept_not_uploaded(self):
        with tempfile.TemporaryDirectory() as d:
            done, client = self.run_upload(Path(d) / "plant-x", [record("s", 1)], "plant-x", Path(d) / "clean")
            self.assertEqual(done["plant"], {})
            self.assertEqual(len(done["errors"]), 1)
            client.upload.assert_not_called()


class ComparePendingTest(unittest.TestCase):
    def test_failed_compares_stay_pending(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "dumptriage.json"
            path.write_text(json.dumps({"pending": [
                {"kind": "weekly", "scenario": "a", "trace": "t1", "baseline": None},
                {"kind": "plant", "scenario": "b", "trace": "t2", "baseline": "t0"},
            ]}))
            client = mock.Mock()
            client.compare.side_effect = [{"id": "c1"}, RuntimeError("403")]
            with mock.patch.object(cli, "Client", return_value=client):
                self.assertEqual(cli.compare_pending(path, "full"), 1)
            done = json.loads(path.read_text())
            self.assertEqual([c["id"] for c in done["comparisons"]], ["c1"])
            self.assertEqual([p["trace"] for p in done["pending"]], ["t2"])
            client.compare.assert_any_call("t2", "t0")


if __name__ == "__main__":
    unittest.main()
