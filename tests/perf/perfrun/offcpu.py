"""Off-CPU stacks from a system-wide `perf record -e sched:sched_switch -g` recording.

The time a thread of the target process spends switched out is charged to the stack it switched out on, so the folded
output is microseconds of waiting per stack, not samples. Read it with `perf script -F comm,pid,tid,cpu,time,event,trace,ip,sym`.
"""
import re
from collections import defaultdict
from collections.abc import Iterable, Iterator

from .symbols import shorten

_HEADER = re.compile(r"^(?P<comm>\S.*?)\s+(?P<pid>-?\d+)/(?P<tid>\d+)\s+\[\d+\]\s+(?P<time>\d+\.\d+):\s+sched:sched_switch:\s+(?P<trace>.*)$")
# The tracepoint's fields come out in one of two forms, depending on perf's libtraceevent:
#   prev_comm=a prev_pid=1 prev_prio=120 prev_state=S ==> next_comm=b next_pid=2 next_prio=120
#   a:1 [120] S ==> b:2 [120]          (a comm can hold ':', so the pid is the last ':<digits>' before ' [')
_FIELD = re.compile(r"(prev_pid|prev_state|next_pid)=(\S+)")
_COMPACT = re.compile(r"^.+:(?P<prev_pid>\d+) \[-?\d+\] (?P<prev_state>\S+) ==> .+:(?P<next_pid>\d+) \[-?\d+\]\s*$")
_FRAME = re.compile(r"^\s+[0-9a-f]+\s+(?P<sym>.+?)\s*$")


def _switch_fields(trace: str) -> dict[str, str]:
    fields = dict(_FIELD.findall(trace))
    if "prev_pid" in fields and "next_pid" in fields:
        return fields
    m = _COMPACT.match(trace)
    return m.groupdict() if m else {}


def _frames(lines):
    for line in lines:
        m = _FRAME.match(line)
        if m:
            yield shorten(m.group("sym")).replace(";", ":")


def _blocks(lines: Iterable[str]) -> Iterator[list[str]]:
    """Events, one block of lines each (header, then stack), read as they come: a system-wide script is large."""
    block: list[str] = []
    for line in lines:
        line = line.rstrip("\n")
        if line.strip():
            block.append(line)
        elif block:
            yield block
            block = []
    if block:
        yield block


def fold_offcpu(script: str | Iterable[str], pid: int) -> dict[str, int]:
    """Folded stack -> microseconds off CPU, for threads of `pid`. `script` is the text or an iterable of its lines.
    A wait still open at the end is dropped."""
    folded: dict[str, int] = defaultdict(int)
    pending: dict[int, tuple[float, str]] = {}
    for lines in _blocks(script.splitlines() if isinstance(script, str) else script):
        head = _HEADER.match(lines[0])
        if not head:
            continue
        fields = _switch_fields(head.group("trace"))
        if not fields:
            continue
        when = float(head.group("time"))
        next_pid = int(fields["next_pid"])
        if next_pid in pending:
            since, stack = pending.pop(next_pid)
            folded[stack] += round((when - since) * 1_000_000)
        if int(head.group("pid")) == pid:
            state = fields.get("prev_state", "?")
            frames = list(reversed(list(_frames(lines[1:]))))
            stack = ";".join([head.group("comm").replace(";", ":"), *frames, f"[wait:{state}]"])
            pending[int(fields["prev_pid"])] = (when, stack)
    return dict(folded)


def format_folded(folded: dict[str, int]) -> str:
    return "".join(f"{stack} {count}\n" for stack, count in sorted(folded.items()) if count > 0)
