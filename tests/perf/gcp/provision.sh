#!/usr/bin/env bash
# Creates the perf setup in its own GCP project: a bucket, the perf VM, the iperf3 server VM, a firewall rule for
# iperf3 and a Cloud Scheduler job that starts the perf VM every Monday at 03:00 UTC. The perf VM starts the iperf3 VM
# for each run and stops it at the end. Everything is labelled purpose=nym-perf.
#
# It spends money: run it only with the project owner's go-ahead. Sized for a small budget: a stopped VM costs only
# its disk, so the perf VM has an n2 (which takes pd-standard) and a 60 GB standard disk, and both VMs power off.
#
#   PROJECT=... CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT=<provisioner> gcp/provision.sh
#
# Expects in the project, set up by its owner:
# - APIs: compute, storage, secretmanager, cloudscheduler.
# - VM_SA (default nym-perf-vm@PROJECT): the perf VM's account and the scheduler's OAuth identity, with storage
#   objectAdmin, secretAccessor, compute.instanceAdmin.v1 (to start and stop), logWriter.
# - IPERF_SA (default nym-perf-iperf@PROJECT): the iperf3 VM's account, which faces the internet, so it may only read
#   the two iperf secrets it needs (secretAccessor on nym-perf-iperf-password and nym-perf-iperf-private-key).
# The provisioner is serviceAccountUser on both.
# - Secrets (gcloud secrets create <name> --data-file=-):
#     nym-perf-mnemonic                  the test account (required for runs, not for the "prepare" plan)
#     nym-perf-iperf-password            iperf3 password for user nym-perf     } required for the throughput
#     nym-perf-iperf-private-key         openssl genrsa 2048 (server)          } scenarios; without them they
#     nym-perf-iperf-public-key          openssl rsa -pubout of it (client)    } are skipped
#     nym-perf-dumptriage-key            full-scope DumpTriage key (optional)
set -euo pipefail

: "${PROJECT:?set PROJECT}" "${ZONE:=europe-west4-a}"
: "${VM_SA:=nym-perf-vm@$PROJECT.iam.gserviceaccount.com}" "${IPERF_SA:=nym-perf-iperf@$PROJECT.iam.gserviceaccount.com}"
: "${MACHINE:=n2-standard-4}" "${DISK_GB:=60}"
REGION=${ZONE%-*}
BUCKET=gs://$PROJECT-nym-perf
LABELS=purpose=nym-perf
here=$(dirname "$(realpath "$0")")
g() { gcloud --project "$PROJECT" "$@"; }
# Each step is skipped when what it creates exists, so a run that stopped halfway can be repeated.
have() { g "$@" >/dev/null 2>&1; }

have storage buckets describe "$BUCKET" ||
  g storage buckets create "$BUCKET" --location "$REGION" --uniform-bucket-level-access --default-storage-class STANDARD
g storage buckets update "$BUCKET" --update-labels "$LABELS"
# Recordings and binaries with symbols are the bulk; keep 90 days of them. A real file: gcloud cannot read a <(...) pipe.
lifecycle=$(mktemp)
trap 'rm -f "$lifecycle"' EXIT
echo '{"rule":[{"action":{"type":"Delete"},"condition":{"age":90}}]}' > "$lifecycle"
g storage buckets update "$BUCKET" --lifecycle-file "$lifecycle"

have compute instances describe nym-perf-iperf --zone "$ZONE" || {
g compute instances create nym-perf-iperf --zone "$ZONE" --machine-type e2-small --labels "$LABELS" \
  --image-family ubuntu-2404-lts-amd64 --image-project ubuntu-os-cloud --boot-disk-size 10GB --boot-disk-type pd-standard \
  --tags nym-perf-iperf --service-account "$IPERF_SA" --scopes cloud-platform \
  --metadata-from-file startup-script="$here/iperf-startup.sh"
}
# Also on a re-run: a run that stopped between creating and stopping it would leave it up. The perf VM starts it.
g compute instances stop nym-perf-iperf --zone "$ZONE" --async
have compute firewall-rules describe nym-perf-iperf ||
  g compute firewall-rules create nym-perf-iperf --allow tcp:5201 --target-tags nym-perf-iperf \
  --source-ranges 0.0.0.0/0 --description "iperf3 for nym perf runs: traffic arrives from Nym exit gateways"

have compute instances describe nym-perf --zone "$ZONE" ||
  g compute instances create nym-perf --zone "$ZONE" --machine-type "$MACHINE" --labels "$LABELS" \
  --image-family ubuntu-2404-lts-amd64 --image-project ubuntu-os-cloud \
  --boot-disk-size "${DISK_GB}GB" --boot-disk-type pd-standard \
  --service-account "$VM_SA" --scopes cloud-platform \
  --metadata nym-perf-bucket="$BUCKET",nym-perf-iperf-instance=nym-perf-iperf,nym-perf-plan=prepare \
  --metadata-from-file startup-script="$here/startup.sh"

have scheduler jobs describe start-nym-perf --location "$REGION" || {
g scheduler jobs create http start-nym-perf --location "$REGION" --schedule "0 3 * * 1" --time-zone UTC \
  --uri "https://compute.googleapis.com/compute/v1/projects/$PROJECT/zones/$ZONE/instances/nym-perf/start" --http-method POST \
  --oauth-service-account-email "$VM_SA"
}
# Paused until the test account exists; resume it for the weekly runs. Also on a re-run, so a run that stopped before
# this line cannot leave it active: re-running provision.sh therefore pauses a resumed job again.
g scheduler jobs pause start-nym-perf --location "$REGION"
echo "Done. The perf VM boots now with plan \"prepare\" (no account needed) and powers off. Then set metadata"
echo "nym-perf-plan to smoke.txt or trial.txt and start it, or resume the scheduler job for weekly.txt."
