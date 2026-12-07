#!/usr/bin/env bash
# Works through a run plan: one line per build, "<ref> <label> [perfrun run arguments...]", blank lines and # comments
# ignored. label is clean, or plant-<name> to build <ref> with plants/<name>.patch and compare it with that ref's clean run.
# Each ref's results go to <results>/<ref>/<label>; a report compares each clean ref with the one before it in the plan.
#
#   run-plan.sh <repo> <plan-file> <results> [perfrun run arguments for every line...]
set -euo pipefail

repo=$(realpath "$1") plan=$2 results=$(realpath -m "$3")
shift 3
common=("$@")
here=$(dirname "$(realpath "$0")")
# Secrets come from NYM_PERF_SECRETS (a file of VAR=value lines) and reach perfrun only, never the builds.
secrets=${NYM_PERF_SECRETS:-}
upload=()
if [[ -n "${DUMPTRIAGE_API_KEY:-}" ]] || { [[ -n "$secrets" ]] && grep -q '^DUMPTRIAGE_API_KEY=.' "$secrets"; }; then
  upload=(--upload)
fi
previous="${NYM_PERF_PREVIOUS:-}"
status=0
declare -A previous_of=() clean_failed=()
roots=()

while read -r ref label extra || [[ -n "$ref" ]]; do  # also a last line without a newline
  [[ -z "$ref" || "$ref" == \#* ]] && continue
  safe_ref=${ref//\//_}
  root="$results/$safe_ref"
  bin="$root/bin-$label"
  plant=""
  compare=()
  if [[ "$label" == plant-* ]]; then
    if [[ -n "${clean_failed[$root]:-}" ]]; then
      echo "skipping $ref $label: its clean run failed, so there is nothing to compare it with" >&2
      continue
    fi
    plant=${label#plant-}
    compare=(--compare-to "$root/clean")
  fi
  echo "=== $ref $label"
  # Children read /dev/null, not the rest of the plan.
  if ! "$here/build.sh" "$repo" "$ref" "$bin" "$plant" < /dev/null; then
    echo "build of $ref $label failed" >&2
    status=1
    [[ "$label" == clean ]] && clean_failed[$root]=1
    continue
  fi
  ok=1
  # shellcheck disable=SC2086 # extra holds the line's own arguments
  # shellcheck source=/dev/null # a runtime file
  (if [[ -n "$secrets" ]]; then set -a; . "$secrets"; set +a; fi
   cd "$here" && python3 -m perfrun run --bin-dir "$bin" --out "$root" --label "$label" \
    "${compare[@]}" "${upload[@]}" "${common[@]}" $extra < /dev/null) || { status=1; ok=0; }
  # A clean run that produced nothing is no one's baseline: the next ref compares with the one before.
  if [[ "$label" == clean ]] && [[ $ok == 0 || ! -f "$root/clean/summary.json" ]]; then
    clean_failed[$root]=1
  elif [[ "$label" == clean ]]; then
    previous_of[$root]=$previous
    roots+=("$root")
    echo "$safe_ref" >> "$results/clean-order.txt"  # plan order, for the next run to find this run's last clean ref
    previous=$root
  fi
done < "$plan"

# At the end, so each report has its ref's plant runs too.
for root in "${roots[@]}"; do
  prev=${previous_of[$root]}
  (cd "$here" && python3 -m perfrun report --current "$root" ${prev:+--previous "$prev"}) < /dev/null > /dev/null || status=1
done
exit $status
