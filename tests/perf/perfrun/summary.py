"""Repeats of a scenario reduced to median and spread, and one week compared with the last.

The spread between identical repeats is the noise floor: a change smaller than it is not a regression."""
import statistics

# Metrics where a higher value is worse; the rest (mbps) are better higher.
HIGHER_IS_WORSE = {"wall_s", "cpu_s", "cpu_pct", "rss_kib_growth", "fds_end", "threads_end", "connect_s", "rtt_ms_p50", "rtt_ms_p95"}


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
    """Per scenario and metric: the change in median, and whether it is outside both weeks' spread."""
    rows = []
    for scenario in sorted(current):
        for metric, now in sorted(current[scenario].items()):
            before = previous.get(scenario, {}).get(metric)
            if not before or not before["median"]:
                continue
            change = (now["median"] - before["median"]) / abs(before["median"]) * 100
            noise = max(before["spread_pct"] or 0, now["spread_pct"] or 0)
            worse = change > 0 if metric in HIGHER_IS_WORSE else change < 0
            rows.append({
                "scenario": scenario,
                "metric": metric,
                "before": before["median"],
                "after": now["median"],
                "change_pct": round(change, 1),
                "noise_pct": noise,
                "flag": "worse" if worse and abs(change) > noise else ("better" if abs(change) > noise else ""),
            })
    return rows


def markdown(rows: list[dict]) -> str:
    lines = ["| Scenario | Metric | Last week | This week | Change | Noise | |", "|---|---|---|---|---|---|---|"]
    for r in rows:
        lines.append(f"| {r['scenario']} | {r['metric']} | {r['before']} | {r['after']} | {r['change_pct']:+}% | ±{r['noise_pct']}% | {r['flag']} |")
    return "\n".join(lines) + "\n"
