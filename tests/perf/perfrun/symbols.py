"""Symbol names short enough to keep. perf expands inlined frames, and in a Rust binary their names carry whole generic
types (`spawn<hyper::proto::h2::server::H2Stream<hyper_util::...>>`, hundreds of KB each for nym-vpnd), on every
inlined frame of every sample."""

LIMIT = 200  # text up to this length is left alone
CAP = 400  # and nothing is left longer than this
_TAIL = 100  # of a capped line, the end kept: the offset and the binary's name, which perf's readers parse


def shorten(text: str) -> str:
    """Nested generic arguments elided, so `a::B<c::D<e::F>, g::H>::poll` becomes `a::B<c::D<…>, g::H>::poll`; then the
    middle cut out of whatever is still over the cap. Works on a name or on a whole line of perf script text."""
    if len(text) <= LIMIT:
        return text
    out = []
    depth = 0
    previous = ""
    for ch in text:
        if ch == "<":
            depth += 1
            if depth == 2:
                out.append("<…>")
        elif ch == ">" and previous != "-" and depth:  # not the arrow of `fn(A) -> B`
            depth -= 1
            if depth >= 1:
                previous = ch
                continue
        if depth <= 1:
            out.append(ch)
        previous = ch
    # Brackets that do not pair up (an `operator<<`, a name perf cut short) would swallow the rest of the line: then
    # only the cap applies.
    short = "".join(out) if depth == 0 else text
    if len(short) > CAP:
        short = short[: CAP - _TAIL - 1] + "…" + short[-_TAIL:]
    return short
