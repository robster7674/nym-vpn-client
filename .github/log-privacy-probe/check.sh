#!/usr/bin/env bash
# Checks the probe output for one variant and writes a summary row.
# Usage: check.sh <variant> <work dir>
set -uo pipefail
variant=$1
dir=$2
fail=0

acc=$(sed -n 's/^ACCOUNT=//p' "$dir/probe-stdout-default.txt")
dev=$(sed -n 's/^DEVICE=//p' "$dir/probe-stdout-default.txt")
[ -n "$acc" ] && [ -n "$dev" ] || { echo "::error::probe printed no account/device"; exit 1; }

count() { grep -cF -- "$1" "$2" 2>/dev/null || true; }
file_acc=$(count "$acc" "$dir/logs/probe.log")
file_dev=$(count "$dev" "$dir/logs/probe.log")
file_span=$(count 'create_request{path=' "$dir/logs/probe.log")
file_err=$(count 'Failed to get canonical account identity' "$dir/logs/probe.log")
file_redacted=$(count '/<redacted>' "$dir/logs/probe.log")
os_marker=$(count "$(cat "$dir/marker-default")" "$dir/oslog-default.txt")
os_acc=$(count "$acc" "$dir/oslog-default.txt")
os_optin="n/a"
[ -f "$dir/oslog-optin.txt" ] && os_optin=$(count "$(cat "$dir/marker-optin")" "$dir/oslog-optin.txt")

expect() { # name actual op value
  if ! [ "$2" "$3" "$4" ] 2>/dev/null; then
    echo "::error::$variant: expected $1 $3 $4, got $2"; fail=1
  fi
}

# The error path must have run in both variants, or the other checks mean nothing.
expect "canonical-identity error lines" "$file_err" -ge 2
if [ "$variant" = baseline ]; then
  expect "file lines with account ID" "$file_acc" -gt 0
  expect "file lines with device key" "$file_dev" -gt 0
  expect "file request-path spans" "$file_span" -gt 0
  expect "unified-log marker hits" "$os_marker" -gt 0
else
  expect "file lines with account ID" "$file_acc" -eq 0
  expect "file lines with device key" "$file_dev" -eq 0
  expect "file request-path spans" "$file_span" -eq 0
  expect "file lines with redacted URL" "$file_redacted" -ge 2
  expect "unified-log marker hits" "$os_marker" -eq 0
  expect "unified-log account ID hits" "$os_acc" -eq 0
  expect "unified-log marker hits with NYM_VPN_OS_LOG=1" "$os_optin" -gt 0
fi

{
  echo "### $variant"
  echo "| check | count |"
  echo "|---|---|"
  echo "| file log lines with account ID | $file_acc |"
  echo "| file log lines with device key | $file_dev |"
  echo "| file log \`create_request{path=…}\` spans | $file_span |"
  echo "| file log canonical-identity error lines | $file_err |"
  echo "| file log lines with \`/<redacted>\` | $file_redacted |"
  echo "| unified log: marker (default) | $os_marker |"
  echo "| unified log: account ID (default) | $os_acc |"
  echo "| unified log: marker with \`NYM_VPN_OS_LOG=1\` | $os_optin |"
  echo
  echo "Error lines as logged:"
  echo '```'
  grep -F 'Failed to get canonical account identity' "$dir/logs/probe.log" | sed "s/$acc/<account id>/g" | cut -c1-600
  echo '```'
} >> "${GITHUB_STEP_SUMMARY:-/dev/stdout}"

exit $fail
