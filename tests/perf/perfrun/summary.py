"""Repeats of a scenario reduced to median and spread, and one week compared with the last.

The spread between identical repeats is the noise floor: a change smaller than it is not a regression."""
import statistics

# Higher is better only for these; for every other metric (times, CPU, memory, loss, failures) higher is worse.
HIGHER_IS_BETTER = {"mbps"}
# State, not change: what the daemon looked like before or after, which earlier scenarios decide. Summarised, not compared.
NOT_COMPARED = {"wall_s", "rss_kib_start", "rss_kib_end", "fds_start", "fds_end", "threads_end"}
# A floor under the noise: below it a change is not flagged even when the repeats happened to agree closely.
MIN_NOISE_PCT = 5.0
# One or two repeats say little about noise, so a scenario run that few times needs a bigger change to be flagged.
FEW_REPEATS, FEW_REPEATS_NOISE_PCT = 3, 20.0


def summarise(runs: list[dict]) -> dict:
    """{metric: {median, min, max, spread_pct, n}} over the repeats that have the metric as a number."""
    out = {}
    names = sorted({k for run in runs for k, v in run.items() if isinstance(v, (int, float)) and not isinstance(v, bool)})
    for name in names:
        values = [run[name] for run in runs if isinstance(run.get(name), (int, float))]
        median = statistics.median(values)
        spread = (max(values) - min(values)) / abs(median) * 100 if median else None
        out[name] = {
            "median": round(median, 3),
            "min": min(values),
            "max": max(values),
            "spread_pct": round(spread, 1) if spread is not None else None,
            "n": len(values),
        }
    return out


def compare(previous: dict, current: dict) -> list[dict]:
    """Per scenario and metric: the change in median, and whether it is outside both weeks' spread (and the floors above).
    From a median of 0 there is no percentage: any change is flagged, with change_pct None."""
    rows = []
    # A scenario that had results before and has none now (every repeat failed) is the worst case: say so.
    for scenario in sorted(set(previous) - set(current)):
        rows.append({"scenario": scenario, "metric": "(all)", "before": "results", "after": "none", "change_pct": None,
                     "noise_pct": None, "flag": "missing"})
    for scenario in sorted(current):
        for metric, now in sorted(current[scenario].items()):
            before = previous.get(scenario, {}).get(metric)
            if metric in NOT_COMPARED or not before or (before["median"] == 0 and now["median"] == 0):
                continue
            noise = max(before["spread_pct"] or 0, now["spread_pct"] or 0, MIN_NOISE_PCT)
            if min(before.get("n", FEW_REPEATS), now.get("n", FEW_REPEATS)) < FEW_REPEATS:
                noise = max(noise, FEW_REPEATS_NOISE_PCT)
            diff = now["median"] - before["median"]
            change = diff / abs(before["median"]) * 100 if before["median"] else None
            significant = change is None or abs(change) > noise
            worse = diff < 0 if metric in HIGHER_IS_BETTER else diff > 0
            rows.append({
                "scenario": scenario,
                "metric": metric,
                "before": before["median"],
                "after": now["median"],
                "change_pct": round(change, 1) if change is not None else None,
                "noise_pct": noise,
                "flag": ("worse" if worse else "better") if significant and diff else "",
            })
    return rows


def markdown(rows: list[dict]) -> str:
    lines = ["| Scenario | Metric | Before | Now | Change | Noise | |", "|---|---|---|---|---|---|---|"]
    for r in rows:
        change = f"{r['change_pct']:+}%" if r["change_pct"] is not None else ("from 0" if r["flag"] != "missing" else "")
        noise = f"±{r['noise_pct']}%" if r["noise_pct"] is not None else ""
        lines.append(f"| {r['scenario']} | {r['metric']} | {r['before']} | {r['after']} | {change} | {noise} | {r['flag']} |")
    return "\n".join(lines) + "\n"
