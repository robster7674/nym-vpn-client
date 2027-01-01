#!/usr/bin/env bash
# Startup script of the perf VM: runs at every boot, works through the run plan, copies the results to the bucket and
# powers the VM off. Touch /etc/nym-perf/hold to boot without running (for maintenance), /etc/nym-perf/keep-running to
# stay up afterwards.
#
# Metadata: nym-perf-repo (clone URL, default the robster7674 fork), nym-perf-bucket (gs://...), nym-perf-plan (a plans/ file name or a gs:// URL, default weekly.txt; "prepare"
# checks perf, builds every line of plans/trial.txt and checks each build's daemon without connecting, so no test
# account is needed yet, and the release builds are there for the first runs; develop's too if upstream has not moved),
# nym-perf-iperf-instance (the iperf3 server VM in this zone, optional: started here, stopped at the end).
# Secrets: nym-perf-mnemonic; optional nym-perf-iperf-password with nym-perf-iperf-public-key (throughput is skipped
# without them), nym-perf-dumptriage-key (full scope: uploads and comparisons).
set -euo pipefail
STAMP=$(date -u +%Y-%m-%dT%H%M)
LOG=/var/log/nym-perf-$STAMP.log  # one per boot, so each run's log in the bucket is its own
exec > >(tee "$LOG") 2>&1

[[ -e /etc/nym-perf/hold ]] && { echo "held: not running"; exit 0; }

meta() { curl -sf -H 'Metadata-Flavor: Google' "http://metadata.google.internal/computeMetadata/v1/instance/attributes/$1" || true; }
secret() { gcloud secrets versions access latest --secret "$1" 2>/dev/null || true; }

BUCKET=$(meta nym-perf-bucket)
PLAN=$(meta nym-perf-plan)
IPERF_INSTANCE=$(meta nym-perf-iperf-instance)
ZONE=$(curl -sf -H 'Metadata-Flavor: Google' http://metadata.google.internal/computeMetadata/v1/instance/zone | sed 's|.*/||')
HOME_DIR=/opt/nym-perf
REPO=$HOME_DIR/src
REPO_URL=$(meta nym-perf-repo)
REPO_URL=${REPO_URL:-https://github.com/robster7674/nym-vpn-client.git}  # the harness and "origin" refs come from here
export HOME=/root CARGO_HOME=/root/.cargo RUSTUP_HOME=/root/.rustup PATH=/root/.cargo/bin:$PATH
# No one answers package prompts here (iperf3 asks whether to run as a daemon, needrestart which services to restart):
# take the defaults, and finish whatever an interrupted earlier boot left half-configured.
export DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a
dpkg --configure -a

finish() {
  rm -f "${SECRETS:-/nonexistent}"
  # Whatever happened, the boot's log reaches the bucket, the iperf3 server stops (its own 48 h cap is only a safety
  # net) and the VM powers off: a stuck VM is what would spend the budget.
  if [[ -n "$BUCKET" ]]; then
    gcloud storage cp "$LOG" "$BUCKET/logs/" || true
  fi
  if [[ -n "$IPERF_INSTANCE" ]]; then
    gcloud compute instances stop "$IPERF_INSTANCE" --zone "$ZONE" --async || true
  fi
  [[ -e /etc/nym-perf/keep-running ]] || shutdown -h +2 "nym-perf run finished"
}
trap finish EXIT

# Packages and the repo, once. build.sh installs each ref's own Rust and Go; develop's Rust is the default, for inferno.
if [[ ! -e $HOME_DIR/.provisioned ]]; then
  apt-get update
  apt-get install -y build-essential git curl jq zstd iperf3 protobuf-compiler pkg-config \
    libdbus-1-dev libmnl-dev libnftnl-dev libnm-dev linux-tools-common
  mkdir -p $HOME_DIR
  git clone -q "$REPO_URL" $REPO
  git -C $REPO remote add upstream https://github.com/nymtech/nym-vpn-client.git
  curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
  touch $HOME_DIR/.provisioned
fi
# Linking nym-vpnd with fat LTO peaks near this VM's 16 GB; an OOM kill once took the network down with it.
if ! swapon --show=NAME --noheadings | grep -qx /swapfile && ! swapon /swapfile 2>/dev/null; then
  rm -f /swapfile  # missing, or left half-made by an interrupted boot
  { fallocate -l 8G /swapfile && chmod 600 /swapfile && mkswap /swapfile && swapon /swapfile; } || echo "WARNING: no swap"
fi
# perf is per kernel, and unattended upgrades bring new kernels between weekly boots. A failure here is logged, not
# fatal: the run then fails visibly, with its log in the bucket.
{ apt-get update -q && apt-get install -y "linux-tools-$(uname -r)"; } || echo "WARNING: no perf for kernel $(uname -r)"
# build.sh keeps its cached binaries zstd-compressed; a VM provisioned before that has no zstd yet.
command -v zstd >/dev/null || apt-get install -y zstd
# Kernel frames named, and perf allowed for root without restrictions.
sysctl -q kernel.kptr_restrict=0 kernel.perf_event_paranoid=-1

git -C $REPO fetch -q origin
git -C $REPO fetch -q --tags upstream  # what the plans build: upstream/develop and the release tags
git -C $REPO checkout -q --detach origin/develop  # the harness itself always runs from develop

eval "$(grep -E '^RUST_VERSION=' $REPO/.env)"
rustup toolchain install --profile minimal "$RUST_VERSION" && rustup default "$RUST_VERSION"
command -v inferno-flamegraph >/dev/null || cargo install --locked inferno@0.12.8
# The build cache, and the finished binaries per commit and plant, which a later boot reuses.
export NYM_PERF_TARGET_DIR=$HOME_DIR/target NYM_PERF_BIN_CACHE=$HOME_DIR/bin-cache

if [[ "$PLAN" == prepare ]]; then
  out=$HOME_DIR/results/prepare-$STAMP
  mkdir -p "$out"
  (cd $REPO/tests/perf && python3 -m perfrun self-test --out "$out/self-test") || echo "SELF-TEST FAILED"
  daemon_check() {  # <build name> <folder suffix>
    (cd $REPO/tests/perf && python3 -m perfrun daemon-check --bin-dir "$out/bin-$1" --out "$out/daemon-check-$1$2" < /dev/null)
  }
  oldest=""
  while read -r ref label _ || [[ -n "$ref" ]]; do
    [[ -z "$ref" || "$ref" == \#* ]] && continue
    plant=""
    [[ "$label" == plant-* ]] && plant=${label#plant-}
    name=${ref//\//_}-$label
    if ! $REPO/tests/perf/build.sh $REPO "$ref" "$out/bin-$name" "$plant" < /dev/null; then
      echo "BUILD FAILED $ref $label"
      continue
    fi
    echo "built $ref $label"
    # Each build under the harness as far as it goes without an account: the daemon starts, answers and profiles.
    daemon_check "$name" "" && echo "daemon check passed $ref $label" || echo "DAEMON CHECK FAILED $ref $label"
    oldest=${oldest:-$name}
  done < $REPO/tests/perf/plans/trial.txt
  # A plan's second pass starts its oldest release on what the newest daemon left on disk: try that here too.
  if [[ -n "$oldest" ]]; then
    daemon_check "$oldest" -after-newest && echo "daemon check passed $oldest after the newest" \
      || echo "DAEMON CHECK FAILED $oldest after the newest"
  fi
  # Not the binaries (the cache has them) nor the daemon checks' recordings: their folded stacks and results are enough.
  gcloud storage rsync -r -x '(^|.*/)bin-[^/]*/.*|(^|.*/)daemon-check-.*\.data$' "$out" "$BUCKET/prepare/$(basename "$out")" && rm -rf "$out"
  exit 0
fi

case "$PLAN" in
  gs://*) gcloud storage cp "$PLAN" $HOME_DIR/plan.txt ;;
  "") cp $REPO/tests/perf/plans/weekly.txt $HOME_DIR/plan.txt ;;
  *) cp "$REPO/tests/perf/plans/$PLAN" $HOME_DIR/plan.txt ;;
esac

# Secrets go to a root-only file that run-plan.sh hands to perfrun alone: not exported here, so the builds (every
# crate's build script runs as root) never see them, and perfrun keeps them from nym-vpnd and nym-vpnc.
IPERF3_PASSWORD=$(secret nym-perf-iperf-password)
SECRETS=$HOME_DIR/secrets.env
(
  umask 077
  dumptriage=$(secret nym-perf-dumptriage-key)
  printf 'NYM_PERF_MNEMONIC=%q\n' "$(secret nym-perf-mnemonic)"
  printf 'IPERF3_PASSWORD=%q\n' "$IPERF3_PASSWORD"
  if [[ -n "$dumptriage" ]]; then
    # A full-scope key; with an upload-scope one the comparisons stay pending.
    printf 'DUMPTRIAGE_API_KEY=%q\nDUMPTRIAGE_COMPARE_KEY=%q\n' "$dumptriage" "$dumptriage"
  fi
) > "$SECRETS"

# The iperf3 VM has an ephemeral address, new at every start: start it and look the address up each time.
iperf=()
IPERF_SERVER=""
if [[ -n "$IPERF_INSTANCE" ]]; then
  gcloud compute instances start "$IPERF_INSTANCE" --zone "$ZONE" || true
  IPERF_SERVER=$(gcloud compute instances describe "$IPERF_INSTANCE" --zone "$ZONE" \
    --format 'value(networkInterfaces[0].accessConfigs[0].natIP)' || true)
  listening=""
  for _ in $(seq 60); do
    if [[ -n "$IPERF_SERVER" ]] && timeout 2 bash -c "</dev/tcp/$IPERF_SERVER/5201" 2>/dev/null; then
      listening=1
      break
    fi
    sleep 5
  done
  # Throughput scenarios are skipped, not failed, without a server or its credentials (which the server requires).
  if [[ -z "$listening" ]]; then
    echo "WARNING: iperf3 on $IPERF_INSTANCE (${IPERF_SERVER:-no address}) is not listening: throughput skipped"
    IPERF_SERVER=""
  elif [[ -z "$IPERF3_PASSWORD" ]]; then
    echo "WARNING: no nym-perf-iperf-password secret: throughput skipped"
    IPERF_SERVER=""
  elif ! secret nym-perf-iperf-public-key > $HOME_DIR/iperf-public.pem || [[ ! -s $HOME_DIR/iperf-public.pem ]]; then
    echo "WARNING: no nym-perf-iperf-public-key secret: throughput skipped"
    IPERF_SERVER=""
  fi
fi
if [[ -n "$IPERF_SERVER" ]]; then
  iperf=(--iperf-server "$IPERF_SERVER" --iperf-arg=--username --iperf-arg=nym-perf
         --iperf-arg=--rsa-public-key-path "--iperf-arg=$HOME_DIR/iperf-public.pem")
fi

# Only weekly and trial runs use the weekly parameters and so can be each other's baseline; smoke and custom plans
# (shorter idle, fewer cycles) go to adhoc/, where no later run looks.
case "$PLAN" in
  ""|weekly.txt|trial.txt) prefix=results ;;
  *) prefix=adhoc ;;
esac

# The newest earlier run with a clean result, for this run's report to compare with. Only what the report reads is
# fetched: that ref's clean summary and repeat 1's folded stacks; the recordings and binaries stay in the bucket.
results=$HOME_DIR/results/$STAMP
previous=""
rm -rf $HOME_DIR/previous
while read -r earlier; do
  [[ -z "$earlier" ]] && continue
  dest=$HOME_DIR/previous/$(basename "$earlier")
  mkdir -p "$dest"
  # A fetch that fails (a transient error, a run the lifecycle rule is deleting) skips that run, not this one.
  gcloud storage cp "${earlier}clean-order.txt" "$dest/" 2>/dev/null || continue
  # The last clean ref of that run's plan with a summary; run-plan.sh lists them in plan order.
  while read -r ref; do
    [[ -z "$ref" ]] && continue
    if gcloud storage rsync -r -x '^(?!(summary\.json|[^/]+/1/[^/]+\.folded)$).*' "${earlier}$ref/clean" "$dest/$ref/clean" \
        && [[ -f "$dest/$ref/clean/summary.json" ]]; then
      previous=$dest/$ref
      break
    fi
  done < <(tac "$dest/clean-order.txt")
  [[ -n "$previous" ]] && break
done < <(gcloud storage ls "$BUCKET/results/" 2>/dev/null | sort -r || true)

status=0
mkdir -p "$results"
NYM_PERF_SECRETS=$SECRETS NYM_PERF_PREVIOUS=$previous \
  $REPO/tests/perf/run-plan.sh $REPO $HOME_DIR/plan.txt "$results" "${iperf[@]}" || status=$?
cp "$LOG" "$results/" || true
# Each build's binaries go to the bucket too, for re-running perf script on a recording later: compressed, since an
# unstripped nym-vpnd is about 780 MB. zstd -d gets them back.
find "$results" -path '*/bin-*' -type f \( -name nym-vpnd -o -name nym-vpnc \) -exec zstd -q --rm -T0 {} \; || true
# The bucket keeps the results; the VM's disk keeps only the build cache.
gcloud storage rsync -r "$results" "$BUCKET/$prefix/$STAMP" && rm -rf "$results"
echo "run plan finished with $status; results in $BUCKET/$prefix/$STAMP"
