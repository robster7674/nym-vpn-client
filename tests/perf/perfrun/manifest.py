"""The manifest.json DumpTriage's trace API takes next to each trace (schemaVersion 1).

Only the fields the schema allows: the service refuses unknown keys and naive timestamps."""
import re
from datetime import datetime

SCHEMA_VERSION = 1
TRACE_TYPES = ("perf_script_text", "folded")
TRIGGER_TYPE = "schedule"

_HOME = re.compile(r"/home/[^/\s]+|/root(?=/|\s|$)")


def redact_home(text: str) -> str:
    """Home directories become <user>, as the DumpTriage agent writes them."""
    return _HOME.sub("<user>", text)


def build_manifest(
    *,
    trace_type: str,
    trigger_name: str,
    start: datetime,
    stop: datetime,
    perf_version: str,
    command: str,
    kernel: str,
    host_token: str,
    agent_version: str,
) -> dict:
    if trace_type not in TRACE_TYPES:
        raise ValueError(f"trace type {trace_type!r} is not one of {TRACE_TYPES}")
    if start.tzinfo is None or stop.tzinfo is None:
        raise ValueError("the capture window must be timezone-aware")
    if stop < start:
        raise ValueError("the capture window ends before it starts")
    if not 1 <= len(trigger_name) <= 64:
        raise ValueError("the trigger name must be 1 to 64 characters")
    for name, value in (("perf_version", perf_version), ("kernel", kernel), ("host_token", host_token), ("agent_version", agent_version)):
        if not value:
            raise ValueError(f"{name} is empty")
    return {
        "schemaVersion": SCHEMA_VERSION,
        "traceType": trace_type,
        "trigger": {"name": trigger_name, "type": TRIGGER_TYPE},
        "window": {"startUtc": start.isoformat(), "stopUtc": stop.isoformat()},
        "tool": {"name": "perf", "version": perf_version, "command": redact_home(command)},
        "os": {"family": "linux", "build": kernel},
        "hostToken": host_token,
        "agentVersion": agent_version,
    }
