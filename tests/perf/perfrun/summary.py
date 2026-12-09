"""Repeats of a scenario reduced to median and spread, and one run compared with another.

A change is flagged when the repeats of the two runs differ (Mann-Whitney U, two-sided, p < ALPHA) and the medians are
at least MIN_EFFECT_PCT apart. The test uses every repeat, so a scenario whose repeats vary a lot (mixnet connects pick
gateways at random) needs a consistent shift, not one that beats its worst outlier."""
import math
import statistics
from itertools import combinations

# Higher is better only for these; for every other metric (times, CPU, memory, loss, failures) higher is worse.
HIGHER_IS_BETTER = {"mbps"}
# State, not change: what the daemon looked like before or after, which earlier scenarios decide. Summarised, not compared.
NOT_COMPARED = {"wall_s", "rss_kib_start", "rss_kib_end", "fds_start", "fds_end", "threads_end"}
ALPHA = 0.05
MIN_EFFECT_PCT = 5.0
# Below 4 repeats on either side the exact test cannot reach p < 0.05 (3 and 3 gives at best 0.10), so a scenario run
# that few times (idle, churn, or repeats lost to failures) needs a large change instead.
MIN_REPEATS, FEW_REPEATS_EFFECT_PCT = 4, 20.0
_EXACT_LIMIT = 20_000


def summarise(runs: list[dict]) -> dict:
    """{metric: {median, min, max, spread_pct, n, values}} over the repeats that have the metric as a number."""
    out = {}
    names = sorted({k for run in runs for k, v in run.items() if isinstance(v, (int, float)) and not isinstance(v, bool)})
    for name in names:
        values = [run[name] for run in runs if isinstance(run.get(name), (int, float)) and not isinstance(run.get(name), bool)]
        median = statistics.median(values)
        spread = (max(values) - min(values)) / abs(median) * 100 if median else None
        out[name] = {
            "median": round(median, 3),
            "min": min(values),
            "max": max(values),
            "spread_pct": round(spread, 1) if spread is not None else None,
            "n": len(values),
            "values": values,
        }
    return out


def _u(xs, ys) -> float:
    return sum(1.0 if x > y else 0.5 if x == y else 0.0 for x in xs for y in ys)


def mann_whitney_p(a: list[float], b: list[float]) -> float:
    """Two-sided p-value of the Mann-Whitney U test: exact by enumerating the splits for small samples (5 and 5 repeats
    is 252 splits), the normal approximation with continuity correction beyond that."""
    n1, n2 = len(a), len(b)
    mean = n1 * n2 / 2
    observed = abs(_u(a, b) - mean)
    pooled = list(a) + list(b)
    if math.comb(n1 + n2, n1) <= _EXACT_LIMIT:
        total = extreme = 0
        for idx in combinations(range(n1 + n2), n1):
            chosen = set(idx)
            xs = [pooled[i] for i in idx]
            ys = [pooled[i] for i in range(n1 + n2) if i not in chosen]
            total += 1
            extreme += abs(_u(xs, ys) - mean) >= observed - 1e-9
        return extreme / total
    sd = math.sqrt(n1 * n2 * (n1 + n2 + 1) / 12)
    z = max(observed - 0.5, 0) / sd
    return math.erfc(z / math.sqrt(2))


def compare(previous: dict, current: dict) -> list[dict]:
    """Per scenario and metric: the change in median, the test's p-value, and a flag. From a median of 0 there is no
    percentage (change_pct None), and the effect-size floor does not apply."""
    rows = []
    # A scenario that had results before and has none now (every repeat failed) is the worst case: say so.
    for scenario in sorted(set(previous) - set(current)):
        rows.append({"scenario": scenario, "metric": "(all)", "before": "results", "after": "none", "change_pct": None, "p": None, "flag": "missing"})
    for scenario in sorted(current):
        for metric, now in sorted(current[scenario].items()):
            before = previous.get(scenario, {}).get(metric)
            if metric in NOT_COMPARED or not before or (before["median"] == 0 and now["median"] == 0):
                continue
            diff = now["median"] - before["median"]
            change = diff / abs(before["median"]) * 100 if before["median"] else None
            p = None
            if change is None:
                significant = True  # a median that leaves 0 (failures, loss) always counts
            elif min(before["n"], now["n"]) >= MIN_REPEATS and before.get("values") and now.get("values"):
                p = mann_whitney_p(before["values"], now["values"])
                significant = p < ALPHA and abs(change) >= MIN_EFFECT_PCT
            else:
                significant = abs(change) >= FEW_REPEATS_EFFECT_PCT
            worse = diff < 0 if metric in HIGHER_IS_BETTER else diff > 0
            rows.append({
                "scenario": scenario,
                "metric": metric,
                "before": before["median"],
                "after": now["median"],
                "change_pct": round(change, 1) if change is not None else None,
                "p": round(p, 4) if p is not None else None,
                "flag": ("worse" if worse else "better") if significant and diff else "",
            })
    return rows


def markdown(rows: list[dict]) -> str:
    lines = ["| Scenario | Metric | Before | Now | Change | p | |", "|---|---|---|---|---|---|---|"]
    for r in rows:
        change = f"{r['change_pct']:+}%" if r["change_pct"] is not None else ("from 0" if r["flag"] != "missing" else "")
        p = r["p"] if r["p"] is not None else ""
        lines.append(f"| {r['scenario']} | {r['metric']} | {r['before']} | {r['after']} | {change} | {p} | {r['flag']} |")
    return "\n".join(lines) + "\n"
