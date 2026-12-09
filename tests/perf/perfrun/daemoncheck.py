"""What a recording of nym-vpnd must hold to be worth a run: checked on a daemon that never connects, so before a test
account exists."""

# Any frame of the daemon's own crates (nym_vpnd, nym_vpn_lib, ...): there only if the binary kept its symbols.
OWN_FRAME = "nym_vpn"
UNKNOWN_FRAME = "[unknown]"
MAX_UNKNOWN_PCT = 50.0


def folded_stats(folded: str) -> dict:
    """Totals of a folded-stacks text ("frame;frame;... count" per line), weighted by count."""
    total = own = frames = unknown = 0
    for line in folded.splitlines():
        stack, _, count = line.rpartition(" ")
        if not stack or not count.isdigit():
            continue
        n = int(count)
        names = stack.split(";")[1:]  # without the comm
        total += n
        own += n if any(OWN_FRAME in name for name in names) else 0
        frames += n * len(names)
        unknown += n * sum(name == UNKNOWN_FRAME for name in names)
    return {"total": total, "own": own, "unknown_frames_pct": round(100 * unknown / frames, 1) if frames else None}


def problems(oncpu_folded: str | None, offcpu_folded: str | None, metrics: dict, stopped: bool) -> list[str]:
    """Why this build or this machine would not give usable profiles; empty when it would. A folded text is None when
    it was not made."""
    found = []
    if "cpu_s" not in metrics:
        found.append("no /proc figures for nym-vpnd")
    if oncpu_folded is None:
        found.append("no on-CPU folded stacks (is inferno installed?)")
    else:
        on = folded_stats(oncpu_folded)
        if not on["total"]:
            found.append("the on-CPU recording has no samples of nym-vpnd")
        elif not on["own"]:
            found.append(f"no on-CPU stack has a {OWN_FRAME}* frame: the build lost its symbols or its frame pointers")
        elif on["unknown_frames_pct"] > MAX_UNKNOWN_PCT:
            found.append(f"{on['unknown_frames_pct']}% of on-CPU frames are {UNKNOWN_FRAME}")
    if offcpu_folded is None:
        found.append("no off-CPU folded stacks")
    elif not folded_stats(offcpu_folded)["total"]:
        found.append("the off-CPU recording has no waits of nym-vpnd")
    if not stopped:
        found.append("nym-vpnd did not stop on SIGTERM and was killed")
    return found
