"""Entry points: `run` one build through the scenarios, `report` a week against the last, `self-test` the capture path,
`daemon-check` a build before there is an account to run it with."""
import argparse
import json
import logging
import os
import platform
import subprocess
import sys
import time
from datetime import datetime
from pathlib import Path

from . import capture, daemoncheck, offcpu, summary
from .dumptriage import DEFAULT_URL, Client
from .manifest import build_manifest
from .scenarios import SCENARIOS, Config, Daemon, Run, run_scenarios

log = logging.getLogger("perfrun")

# What each planted regression must move, so the report can say whether it was caught.
PLANTS = {
    # Two-hop as well: mixnet connects vary so much that 1.5 s may not show there, and that miss is worth knowing.
    "connect-sleep": [("connect-warm-mixnet", "connect_s"), ("connect-warm-two-hop", "connect_s")],
    "packet-alloc": [("throughput-mixnet", "cpu_ms_per_mbyte")],
}


def _agent_version() -> str:
    """The harness's own version (its checkout's commit), not the version of the nym-vpnd build under test."""
    commit = os.environ.get("NYM_PERF_HARNESS_COMMIT") or subprocess.run(
        ["git", "rev-parse", "--short=12", "HEAD"], capture_output=True, text=True, cwd=Path(__file__).parent
    ).stdout.strip()
    return f"nym-perf/{commit or 'unknown'}"


def _summaries(records: list[dict]) -> dict:
    by_scenario: dict[str, list[dict]] = {}
    for r in records:
        if "failed" not in r["metrics"]:
            by_scenario.setdefault(r["scenario"], []).append(r["metrics"])
    return {name: summary.summarise(runs) for name, runs in by_scenario.items()}


def _upload_one(client: Client, run_dir: Path, rec: dict, trigger: str, host_token: str) -> dict:
    window = rec["recordings"]["oncpu"]
    manifest = build_manifest(
        trace_type="perf_script_text",
        trigger_name=trigger[:64],
        start=datetime.fromisoformat(window["start"]),
        stop=datetime.fromisoformat(window["stop"]),
        perf_version=capture.perf_version(),
        command=window["command"],
        kernel=platform.release(),
        host_token=host_token,
        agent_version=_agent_version(),
    )
    (run_dir / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    return client.upload(run_dir / "oncpu.perf-script.txt", manifest)


def upload(out: Path, records: list[dict], label: str, host_prefix: str, compare_to: Path | None) -> None:
    """Weekly runs: repeat 1 under the scenario's own hostToken (the service's baseline is the last upload under it), and
    repeat 2 as a same-commit control to compare with repeat 1. Planted runs: repeat 1, to compare with the clean repeat 1.

    Comparing needs a full-scope key and uploading only an upload-scope one, so the comparisons are written down as pending
    and `perfrun compare` makes them, here with DUMPTRIAGE_COMPARE_KEY or later from wherever that key lives."""
    client = Client(os.environ["DUMPTRIAGE_API_KEY"], os.environ.get("DUMPTRIAGE_API_URL", DEFAULT_URL))
    done: dict = {"weekly": {}, "control": {}, "plant": {}, "pending": [], "comparisons": [], "errors": []}
    baseline_ids = {}
    if compare_to:
        try:
            baseline_ids = json.loads((compare_to / "dumptriage.json").read_text())["weekly"]
        except (OSError, ValueError, KeyError) as exc:
            # No clean uploads to compare with (its build or upload failed): the plant run is kept, not uploaded.
            log.error("no clean uploads in %s to compare %s with: %s", compare_to, label, exc)
            done["errors"].append(f"no clean uploads to compare with: {exc}")

    def send(scenario, run_dir, rec, trigger, host_token):
        try:
            return _upload_one(client, run_dir, rec, trigger, host_token)["id"]
        except Exception as exc:  # one refused upload must not lose the rest
            log.error("DumpTriage upload %s: %s", host_token, exc)
            done["errors"].append(f"upload {host_token}: {exc}")
            return None

    for rec in records:
        if "oncpu" not in rec["recordings"] or "failed" in rec["metrics"]:
            continue
        scenario, repeat = rec["scenario"], rec["repeat"]
        run_dir = out / scenario / str(repeat)
        if label == "clean" and repeat == 1:
            trace = send(scenario, run_dir, rec, f"weekly-{scenario}", f"{host_prefix}-{scenario}")
            if trace:
                done["weekly"][scenario] = trace
                done["pending"].append({"kind": "weekly", "scenario": scenario, "trace": trace, "baseline": None})
        elif label == "clean" and repeat == 2 and scenario in done["weekly"]:
            trace = send(scenario, run_dir, rec, f"control-{scenario}", f"{host_prefix}-{scenario}-control")
            if trace:
                done["control"][scenario] = trace
                done["pending"].append({"kind": "control", "scenario": scenario, "trace": trace, "baseline": done["weekly"][scenario], "expect": "no change"})
        elif label != "clean" and repeat == 1 and scenario in baseline_ids:
            trace = send(scenario, run_dir, rec, f"{label}-{scenario}", f"{host_prefix}-{scenario}-{label}")
            if trace:
                done["plant"][scenario] = trace
                done["pending"].append({"kind": "plant", "scenario": scenario, "trace": trace, "baseline": baseline_ids[scenario], "expect": "regression"})
    (out / "dumptriage.json").write_text(json.dumps(done, indent=2) + "\n")


def compare_pending(path: Path, key: str) -> int:
    """Ask DumpTriage for each comparison still pending in a dumptriage.json; what fails stays pending for the next try."""
    client = Client(key, os.environ.get("DUMPTRIAGE_API_URL", DEFAULT_URL))
    done = json.loads(path.read_text())
    still = []
    for item in done.get("pending", []):
        try:
            cmp = client.compare(item["trace"], item["baseline"])
            done.setdefault("comparisons", []).append({**item, "id": cmp["id"]})
        except Exception as exc:
            log.error("DumpTriage compare %s %s: %s", item["kind"], item["scenario"], exc)
            still.append(item)
    done["pending"] = still
    path.write_text(json.dumps(done, indent=2) + "\n")
    return len(still)


def cmd_upload(args) -> int:
    out = args.out / args.label
    records = json.loads((out / "runs.json").read_text())
    upload(out, records, args.label, args.host_prefix, args.compare_to)
    if os.environ.get("DUMPTRIAGE_COMPARE_KEY"):
        compare_pending(out / "dumptriage.json", os.environ["DUMPTRIAGE_COMPARE_KEY"])
    return 0


def cmd_compare(args) -> int:
    key = os.environ.get("DUMPTRIAGE_COMPARE_KEY")
    if not key:
        sys.exit("set DUMPTRIAGE_COMPARE_KEY to a full-scope DumpTriage key")
    left = sum(compare_pending(p, key) for p in sorted(args.results.rglob("dumptriage.json")))
    return 1 if left else 0


def cmd_run(args) -> int:
    if args.scenarios:
        names = args.scenarios
    elif args.label.startswith("plant-"):
        names = sorted({scenario for scenario, _ in PLANTS[args.label.removeprefix("plant-")]})
    else:
        names = list(SCENARIOS)
    unknown = [n for n in names if n not in SCENARIOS]
    if unknown:
        sys.exit(f"unknown scenarios: {unknown}; known: {list(SCENARIOS)}")
    out = args.out / args.label
    cfg = Config(
        bin_dir=args.bin_dir, out=out, freq=args.freq, callgraph=args.callgraph, iperf_server=args.iperf_server,
        iperf_args=args.iperf_arg, idle_seconds=args.idle_seconds, churn_cycles=args.churn_cycles, ping_target=args.ping_target,
    )
    broken = False
    try:
        records = run_scenarios(cfg, names, args.repeats)
    except Exception as exc:  # nym-vpnd did not come up at all; what there is still gets written
        log.error("%s", exc)
        records, broken = [], True
    build = {name.lower(): (args.bin_dir / name).read_text().strip() for name in ("COMMIT", "PLANT") if (args.bin_dir / name).exists()}
    (out / "build.json").write_text(json.dumps(build, indent=2) + "\n")
    (out / "runs.json").write_text(json.dumps(records, indent=2) + "\n")
    (out / "summary.json").write_text(json.dumps(_summaries(records), indent=2) + "\n")
    if args.upload:
        cmd_upload(args)
    failed = [f"{r['scenario']} #{r['repeat']}" for r in records if "failed" in r["metrics"]]
    if failed:
        log.error("failed runs: %s", ", ".join(failed))
    if not records and not broken:
        # Throughput without an iperf3 server is skipped by design: not a failure of the run.
        log.warning("no scenario ran: all skipped (is --iperf-server set?)")
        return 0
    return 1 if broken or len(failed) == len(records) else 0


def _diff(before_root: Path, after_root: Path, scenario: str, out_name: str, title: str) -> None:
    for kind in ("oncpu", "offcpu"):
        before = before_root / scenario / "1" / f"{kind}.folded"
        after = after_root / scenario / "1" / f"{kind}.folded"
        if before.exists() and after.exists():
            capture.diff_flamegraph(before, after, after.parent / f"{kind}.{out_name}.svg", f"{scenario} {kind}: {title}")


def cmd_report(args) -> int:
    cur = args.current
    clean = json.loads((cur / "clean" / "summary.json").read_text())
    parts = [f"# Weekly nym-vpnd performance: {cur.name}\n"]

    if args.previous and (args.previous / "clean" / "summary.json").exists():
        prev = json.loads((args.previous / "clean" / "summary.json").read_text())
        parts += [f"## Against {args.previous.parent.name} {args.previous.name}\n", summary.markdown(summary.compare(prev, clean))]
        for scenario in clean:
            _diff(args.previous / "clean", cur / "clean", scenario, "vs-previous", "red is more than the previous run")
    else:
        parts.append("No previous week to compare with.\n")

    parts.append("\n## Spread between identical repeats (same build)\n")
    parts += ["| Scenario | Metric | Median | Spread |", "|---|---|---|---|"]
    for scenario, metrics in sorted(clean.items()):
        for metric, s in sorted(metrics.items()):
            spread = f"{s['spread_pct']}%" if s["spread_pct"] is not None else "n/a (median 0)"
            parts.append(f"| {scenario} | {metric} | {s['median']} | {spread} (n={s['n']}) |")

    parts.append("\n## Planted regressions\n")
    for plant, expected in PLANTS.items():
        path = cur / f"plant-{plant}" / "summary.json"
        if not path.exists():
            parts.append(f"- {plant}: not run")
            continue
        planted = json.loads(path.read_text())
        rows = summary.compare(clean, planted)
        for scenario, metric in expected:
            if scenario not in planted or scenario not in clean:
                parts.append(f"- {plant}: {scenario} not measured (skipped or failed), so neither caught nor missed")
                continue
            row = next((r for r in rows if r["scenario"] == scenario and r["metric"] == metric), None)
            verdict = "caught" if row and row["flag"] == "worse" else "MISSED"
            change = f"{row['change_pct']:+}% (p={row['p']})" if row and row["change_pct"] is not None else "no data"
            parts.append(f"- {plant}: {scenario} {metric} {change}: **{verdict}**")
            _diff(cur / "clean", cur / f"plant-{plant}", scenario, "vs-clean", "red is more than the clean build")
    (cur / "report.md").write_text("\n".join(parts) + "\n")
    print((cur / "report.md").read_text())
    return 0


def cmd_self_test(args) -> int:
    """The capture path on this machine without nym-vpnd: a busy process on CPU, a sleeping one off CPU. Needs root."""
    out = args.out
    out.mkdir(parents=True, exist_ok=True)
    busy = subprocess.Popen([sys.executable, "-c", "import time\nend=time.time()+20\nwhile time.time()<end: sum(range(10000))"])
    sleeper = subprocess.Popen([sys.executable, "-c", "import time\nfor _ in range(200): time.sleep(0.05)"])
    try:
        rec = capture.Recording(out / "oncpu.data", capture.oncpu_args(busy.pid, 99, args.callgraph))
        off = capture.Recording(out / "offcpu.data", capture.offcpu_args())
        with rec, off:
            time.sleep(3)
    finally:
        busy.kill()
        sleeper.kill()
    script = capture.perf_script(out / "oncpu.data", out / "oncpu.perf-script.txt")
    text = script.read_text(errors="replace")
    if not (text.startswith("#") and ("cycles" in text or "cpu-clock" in text)):
        print("perf script text has no header or no samples", file=sys.stderr)
        return 1
    capture.flamegraph(capture.fold(script, out / "oncpu.folded"), out / "oncpu.svg", "self-test on CPU")
    folded = offcpu.fold_offcpu(capture.perf_script_lines(out / "offcpu.data", capture.OFFCPU_SCRIPT_FIELDS), sleeper.pid)
    waited_ms = sum(folded.values()) / 1000
    (out / "offcpu.folded").write_text(offcpu.format_folded(folded))
    manifest = build_manifest(
        trace_type="perf_script_text", trigger_name="self-test", start=rec.start, stop=rec.stop, perf_version=capture.perf_version(),
        command=rec.command, kernel=platform.release(), host_token="nym-perf-self-test", agent_version=_agent_version(),
    )
    (out / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    print(f"on-CPU perf script: {script.stat().st_size} bytes; off-CPU wait of the sleeper: {waited_ms:.0f} ms over {len(folded)} stacks")
    if waited_ms < 1000:
        print("off-CPU wait is too small: the sleeper slept for about 3 s", file=sys.stderr)
        return 1
    return 0


def _read(path: Path) -> str | None:
    return path.read_text(errors="replace") if path.exists() else None


def cmd_daemon_check(args) -> int:
    """A built nym-vpnd under the harness, without an account: started, recorded on and off CPU while nym-vpnc keeps
    asking it for its info (it never connects), and stopped. Needs root."""
    cfg = Config(bin_dir=args.bin_dir, out=args.out, callgraph=args.callgraph)
    args.out.mkdir(parents=True, exist_ok=True)
    daemon = Daemon(cfg)
    result: dict = {}
    try:
        daemon.start()
        run = Run(cfg, daemon, "daemon-check", 1)

        def body():
            end = time.monotonic() + args.seconds
            while time.monotonic() < end:
                daemon.vpnc("info", timeout=10)
                time.sleep(0.2)

        with run.oncpu(), run.offcpu():
            run.measure(body)
        result = run.finish()
        exited = daemon.proc.poll()  # still up after the recordings were processed, or it died on the way
        stopped = daemon.stop()
        oncpu, offcpu_text = _read(run.dir / "oncpu.folded"), _read(run.dir / "offcpu.folded")
        found = daemoncheck.problems(oncpu, offcpu_text, result["metrics"], exited, stopped)
        if "processing_error" in result:
            found.append(result["processing_error"])
        result["oncpu"] = daemoncheck.folded_stats(oncpu or "")
        result["offcpu"] = daemoncheck.folded_stats(offcpu_text or "")
    except Exception as exc:  # nym-vpnd did not start or answer, or perf did not record
        found = [str(exc)]
    finally:
        daemon.close()
    result["problems"] = found
    (args.out / "daemon-check.json").write_text(json.dumps(result, indent=2) + "\n")
    for problem in found:
        print(f"daemon check: {problem}", file=sys.stderr)
    if not found:
        on = result["oncpu"]
        print(f"daemon check passed: {on['own']} of {on['total']} on-CPU samples in the daemon's own code, "
              f"{on['unnamed_frames_pct']}% of frames unnamed; {result['offcpu']['total'] / 1000:.0f} ms of waits")
    return 1 if found else 0


def main(argv=None) -> int:
    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)s %(message)s")
    p = argparse.ArgumentParser(prog="perfrun", description=__doc__)
    sub = p.add_subparsers(dest="cmd", required=True)

    r = sub.add_parser("run", help="run one build through the scenarios")
    r.add_argument("--bin-dir", type=Path, required=True, help="folder with nym-vpnd and nym-vpnc")
    r.add_argument("--out", type=Path, required=True, help="the week's results folder; the run goes in <out>/<label>")
    r.add_argument("--label", default="clean", help="clean, or plant-<name> for a planted-regression build")
    r.add_argument("--scenarios", nargs="*", help=f"default: all for clean, the plant's own for a plant; known: {', '.join(SCENARIOS)}")
    r.add_argument("--repeats", type=int, help="override each scenario's default repeat count")
    r.add_argument("--freq", type=int, default=499)
    r.add_argument("--callgraph", default="fp", help="fp (needs frame pointers) or dwarf")
    r.add_argument("--iperf-server")
    r.add_argument("--iperf-arg", action="append", default=[], help="extra iperf3 argument, repeatable (e.g. --username)")
    r.add_argument("--ping-target", default="1.1.1.1")
    r.add_argument("--idle-seconds", type=int, default=1800)
    r.add_argument("--churn-cycles", type=int, default=50)
    r.add_argument("--upload", action="store_true", help="then upload, as the upload command does")
    r.add_argument("--host-prefix", default="nym-perf", help="hostToken prefix: one baseline series per scenario")
    r.add_argument("--compare-to", type=Path, help="the clean run's folder, for a plant run's comparisons")
    r.set_defaults(fn=cmd_run)

    up = sub.add_parser("upload", help="upload a finished run to DumpTriage (DUMPTRIAGE_API_KEY, upload scope is enough)")
    up.add_argument("--out", type=Path, required=True)
    up.add_argument("--label", default="clean")
    up.add_argument("--host-prefix", default="nym-perf")
    up.add_argument("--compare-to", type=Path)
    up.set_defaults(fn=cmd_upload)

    cmp = sub.add_parser("compare", help="make the pending comparisons under a results folder (DUMPTRIAGE_COMPARE_KEY, full scope)")
    cmp.add_argument("--results", type=Path, required=True)
    cmp.set_defaults(fn=cmd_compare)

    rep = sub.add_parser("report", help="compare a week with the previous one and check the planted regressions")
    rep.add_argument("--current", type=Path, required=True)
    rep.add_argument("--previous", type=Path)
    rep.set_defaults(fn=cmd_report)

    st = sub.add_parser("self-test", help="check perf capture on this machine without nym-vpnd (root)")
    st.add_argument("--out", type=Path, required=True)
    st.add_argument("--callgraph", default="fp")
    st.set_defaults(fn=cmd_self_test)

    dc = sub.add_parser("daemon-check", help="check that a built nym-vpnd starts and profiles, without an account (root)")
    dc.add_argument("--bin-dir", type=Path, required=True, help="folder with nym-vpnd and nym-vpnc")
    dc.add_argument("--out", type=Path, required=True)
    dc.add_argument("--seconds", type=int, default=60)
    dc.add_argument("--callgraph", default="fp")
    dc.set_defaults(fn=cmd_daemon_check)

    args = p.parse_args(argv)
    if getattr(args, "label", "clean") not in ("clean", *(f"plant-{n}" for n in PLANTS)):
        p.error(f"--label must be clean or one of {[f'plant-{n}' for n in PLANTS]}")
    return args.fn(args)
