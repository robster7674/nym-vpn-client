#!/usr/bin/env bash
# Runs the probe once by default, and for the fix once more with NYM_VPN_OS_LOG=1,
# capturing the unified log of each run.
# Usage: run.sh <variant> <probe binary> <work dir> <run id>
set -euo pipefail
variant=$1
probe=$2
work=$3
run_id=$4
mkdir -p "$work/logs"
sudo log config --subsystem net.nymtech.vpn.agent --mode "level:debug"

run_probe() { # name, extra env
  local name=$1; shift
  local marker="log-privacy-probe-$run_id-$variant-$name"
  echo "$marker" > "$work/marker-$name"
  sudo log stream --level debug --style compact \
    --predicate 'subsystem == "net.nymtech.vpn.agent"' > "$work/oslog-$name.txt" 2>&1 &
  local stream=$!
  sleep 3
  env -u RUST_LOG "$@" PROBE_MARKER="$marker" "$probe" "$work/logs" | tee "$work/probe-stdout-$name.txt"
  sleep 3
  sudo kill "$stream" || true
  wait "$stream" 2>/dev/null || true
}

run_probe default
if [ "$variant" = fix ]; then
  mv "$work/logs/probe.log" "$work/logs/probe-default.log.keep"
  run_probe optin NYM_VPN_OS_LOG=1
  mv "$work/logs/probe.log" "$work/logs/probe-optin.log"
  mv "$work/logs/probe-default.log.keep" "$work/logs/probe.log"
fi
ls -la "$work" "$work/logs"
