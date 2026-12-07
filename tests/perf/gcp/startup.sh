#!/usr/bin/env bash
# Startup script of the perf VM: runs at every boot, works through the run plan, copies the results to the bucket and
# powers the VM off. Touch /etc/nym-perf/hold to boot without running (for maintenance), /etc/nym-perf/keep-running to
# stay up afterwards.
#
# Metadata: nym-perf-bucket (gs://...), nym-perf-plan (a plans/ file name or a gs:// URL, default weekly.txt; "prepare"
# checks perf and builds every line of plans/trial.txt without connecting, so no test account is needed yet),
# nym-perf-iperf-server (host, optional). Secrets: nym-perf-mnemonic, and optional nym-perf-iperf-password,
# nym-perf-iperf-public-key, nym-perf-dumptriage-key, nym-perf-dumptriage-compare-key.
set -euo pipefail
exec > >(tee -a /var/log/nym-perf.log) 2>&1

[[ -e /etc/nym-perf/hold ]] && { echo "held: not running"; exit 0; }

meta() { curl -sf -H 'Metadata-Flavor: Google' "http://metadata.google.internal/computeMetadata/v1/instance/attributes/$1" || true; }
secret() { gcloud secrets versions access latest --secret "$1" 2>/dev/null || true; }

BUCKET=$(meta nym-perf-bucket)
PLAN=$(meta nym-perf-plan)
IPERF_SERVER=$(meta nym-perf-iperf-server)
IPERF_INSTANCE=$(meta nym-perf-iperf-instance)
ZONE=$(curl -sf -H 'Metadata-Flavor: Google' http://metadata.google.internal/computeMetadata/v1/instance/zone | sed 's|.*/||')
HOME_DIR=/opt/nym-perf
REPO=$HOME_DIR/src
export HOME=/root CARGO_HOME=/root/.cargo RUSTUP_HOME=/root/.rustup PATH=/root/.cargo/bin:/usr/local/go/bin:$PATH

finish() {
  # The iperf3 server lives as long as the run; its own 24 h cap is only a safety net.
  if [[ -n "$IPERF_INSTANCE" ]]; then
    gcloud compute instances stop "$IPERF_INSTANCE" --zone "$ZONE" --async || true
  fi
  [[ -e /etc/nym-perf/keep-running ]] || shutdown -h +2 "nym-perf run finished"
}
trap finish EXIT

# Toolchains, once. Versions come from the repo's .env so the build matches CI.
if [[ ! -e $HOME_DIR/.provisioned ]]; then
  apt-get update
  apt-get install -y build-essential git curl jq iperf3 protobuf-compiler pkg-config \
    libdbus-1-dev libmnl-dev libnftnl-dev libnm-dev "linux-tools-$(uname -r)" linux-tools-common
  mkdir -p $HOME_DIR
  git clone -q https://github.com/robster7674/nym-vpn-client.git $REPO
  git -C $REPO remote add upstream https://github.com/nymtech/nym-vpn-client.git
  eval "$(grep -E '^(RUST_VERSION|GOLANG_VERSION)=' $REPO/.env)"
  curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain "$RUST_VERSION"
  curl -sSfL "https://go.dev/dl/go${GOLANG_VERSION}.linux-$(dpkg --print-architecture).tar.gz" | tar -xz -C /usr/local
  cargo install --locked inferno@0.12.8
  touch $HOME_DIR/.provisioned
fi
# Kernel frames named, and perf allowed for root without restrictions.
sysctl -q kernel.kptr_restrict=0 kernel.perf_event_paranoid=-1

git -C $REPO fetch -q origin
git -C $REPO fetch -q --tags upstream
git -C $REPO checkout -q --detach origin/develop  # the harness itself always runs from develop

if [[ "$PLAN" == prepare ]]; then
  out=$HOME_DIR/results/prepare-$(date -u +%Y-%m-%dT%H%M)
  mkdir -p "$out"
  (cd $REPO/tests/perf && python3 -m perfrun self-test --out "$out/self-test")
  while read -r ref label _; do
    [[ -z "$ref" || "$ref" == \#* ]] && continue
    plant=""
    [[ "$label" == plant-* ]] && plant=${label#plant-}
    NYM_PERF_TARGET_DIR=$HOME_DIR/target $REPO/tests/perf/build.sh $REPO "$ref" "$out/bin-${ref//\//_}-$label" "$plant" \
      && echo "built $ref $label" || echo "BUILD FAILED $ref $label"
  done < $REPO/tests/perf/plans/trial.txt
  cp /var/log/nym-perf.log "$out/"
  gcloud storage rsync -r -x '(^|.*/)bin-[^/]*/.*' "$out" "$BUCKET/prepare/$(basename "$out")"
  exit 0
fi

case "$PLAN" in
  gs://*) gcloud storage cp "$PLAN" $HOME_DIR/plan.txt ;;
  "") cp $REPO/tests/perf/plans/weekly.txt $HOME_DIR/plan.txt ;;
  *) cp "$REPO/tests/perf/plans/$PLAN" $HOME_DIR/plan.txt ;;
esac

export NYM_PERF_MNEMONIC DUMPTRIAGE_API_KEY DUMPTRIAGE_COMPARE_KEY IPERF3_PASSWORD
NYM_PERF_MNEMONIC=$(secret nym-perf-mnemonic)
DUMPTRIAGE_API_KEY=$(secret nym-perf-dumptriage-key)
DUMPTRIAGE_COMPARE_KEY=$(secret nym-perf-dumptriage-compare-key)
IPERF3_PASSWORD=$(secret nym-perf-iperf-password)
[[ -n "$DUMPTRIAGE_API_KEY" ]] || unset DUMPTRIAGE_API_KEY
[[ -n "$DUMPTRIAGE_COMPARE_KEY" ]] || unset DUMPTRIAGE_COMPARE_KEY

iperf=()
if [[ -n "$IPERF_SERVER" ]]; then
  iperf=(--iperf-server "$IPERF_SERVER")
  if [[ -n "$IPERF3_PASSWORD" ]]; then
    secret nym-perf-iperf-public-key > $HOME_DIR/iperf-public.pem
    iperf+=(--iperf-arg=--username --iperf-arg=nym-perf --iperf-arg=--rsa-public-key-path "--iperf-arg=$HOME_DIR/iperf-public.pem")
  fi
fi

# The newest earlier run with a clean result, for this run's report to compare with: only its summaries and folded
# stacks are fetched, the recordings and binaries stay in the bucket.
stamp=$(date -u +%Y-%m-%dT%H%M)
results=$HOME_DIR/results/$stamp
previous=""
rm -rf $HOME_DIR/previous
while read -r earlier; do
  [[ -z "$earlier" ]] && continue
  dest=$HOME_DIR/previous/$(basename "$earlier")
  mkdir -p "$dest"
  gcloud storage rsync -r -x '^(?!.*(summary\.json|\.folded)$).*' "$earlier" "$dest"
  previous=$(find "$dest" -mindepth 3 -maxdepth 3 -path '*/clean/summary.json' -printf '%h\n' | sed 's|/clean$||' | sort | tail -1)
  [[ -n "$previous" ]] && break
done < <(gcloud storage ls "$BUCKET/results/" 2>/dev/null | sort -r)

status=0
NYM_PERF_PREVIOUS=$previous NYM_PERF_TARGET_DIR=$HOME_DIR/target \
  $REPO/tests/perf/run-plan.sh $REPO $HOME_DIR/plan.txt "$results" "${iperf[@]}" || status=$?
cp /var/log/nym-perf.log "$results/" || true
gcloud storage rsync -r "$results" "$BUCKET/results/$stamp"
echo "run plan finished with $status; results in $BUCKET/results/$stamp"
