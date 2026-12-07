"""Upload a trace to DumpTriage (POST /api/v1/traces) and ask for a comparison with a chosen baseline.

The service picks a baseline itself by hostToken and trace type; an explicit one is used for the control and planted runs,
which carry their own hostToken so they never become a weekly baseline."""
import hashlib
import json
import urllib.request
import uuid
from pathlib import Path

DEFAULT_URL = "https://api.performanceinsights.ai"
# The service's limit is 512 MiB; stay well under it rather than learn that from a 413.
MAX_UPLOAD_BYTES = 400 * 1024 * 1024


def multipart(fields: dict[str, str], file_field: str, file_name: str, file_bytes: bytes) -> tuple[bytes, str]:
    boundary = uuid.uuid4().hex
    parts = []
    for name, value in fields.items():
        parts.append(f'--{boundary}\r\nContent-Disposition: form-data; name="{name}"\r\n\r\n{value}\r\n'.encode())
    parts.append(
        f'--{boundary}\r\nContent-Disposition: form-data; name="{file_field}"; filename="{file_name}"\r\n'
        "Content-Type: text/plain\r\n\r\n".encode()
    )
    parts.append(file_bytes)
    parts.append(f"\r\n--{boundary}--\r\n".encode())
    return b"".join(parts), f"multipart/form-data; boundary={boundary}"


class Client:
    def __init__(self, api_key: str, base_url: str = DEFAULT_URL):
        if not base_url.startswith("https://"):
            raise ValueError("the DumpTriage URL must be https")
        self.api_key = api_key
        self.base_url = base_url.rstrip("/")

    def _post(self, path: str, body: bytes, content_type: str, extra: dict | None = None) -> dict:
        headers = {"Authorization": f"Bearer {self.api_key}", "Content-Type": content_type, **(extra or {})}
        req = urllib.request.Request(self.base_url + path, data=body, headers=headers, method="POST")
        with urllib.request.urlopen(req, timeout=300) as resp:
            return json.load(resp)

    def upload(self, trace: Path, manifest: dict) -> dict:
        data = trace.read_bytes()
        if len(data) > MAX_UPLOAD_BYTES:
            raise ValueError(f"{trace} is {len(data)} bytes, over the {MAX_UPLOAD_BYTES} byte upload cap")
        digest = hashlib.sha256(data).hexdigest()
        body, content_type = multipart({"manifest": json.dumps(manifest)}, "file", trace.name, data)
        # Keyed on the content, so a retried upload of the same trace is not stored twice.
        return self._post("/api/v1/traces", body, content_type, {"X-Content-SHA256": digest, "Idempotency-Key": digest})

    def compare(self, trace_id: str, baseline_trace_id: str | None = None) -> dict:
        body = json.dumps({"baseline_trace_id": baseline_trace_id}).encode()
        return self._post(f"/api/v1/traces/{trace_id}/compare", body, "application/json")
