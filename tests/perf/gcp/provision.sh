#!/usr/bin/env bash
# Creates the weekly perf setup in a GCP project: a bucket, a runner service account, the perf VM, the iperf3 server VM,
# a firewall rule for iperf3 and a Cloud Scheduler job that starts the perf VM every Monday at 03:00 UTC. The perf VM
# starts the iperf3 VM at the beginning of its run and stops it at the end. Everything is
# labelled purpose=nym-perf. This spends money: run it only with the project owner's go-ahead.
#
#   PROJECT=... ZONE=europe-west4-a gcp/provision.sh
# Use CLOUDSDK_CORE_ACCOUNT=<account> to pick the gcloud account for this command only.
#
# Secrets to create beforehand (gcloud secrets create <name> --data-file=-):
#   nym-perf-mnemonic                  the test account (required)
#   nym-perf-iperf-password            iperf3 password for user nym-perf     } required for the throughput
#   nym-perf-iperf-private-key         openssl genrsa 2048 (server)          } scenarios; without them they
#   nym-perf-iperf-public-key          openssl rsa -pubout of it (client)    } are skipped
#   nym-perf-dumptriage-key            upload-scope key (optional)
#   nym-perf-dumptriage-compare-key    full-scope key for comparisons (optional)
set -euo pipefail

: "${PROJECT:?set PROJECT}" "${ZONE:=europe-west4-a}"
REGION=${ZONE%-*}
BUCKET=gs://$PROJECT-nym-perf
SA=nym-perf-runner@$PROJECT.iam.gserviceaccount.com
SCHED_SA=nym-perf-scheduler@$PROJECT.iam.gserviceaccount.com
LABELS=purpose=nym-perf
here=$(dirname "$(realpath "$0")")
g() { gcloud --project "$PROJECT" "$@"; }

g services enable compute.googleapis.com secretmanager.googleapis.com cloudscheduler.googleapis.com

g storage buckets create "$BUCKET" --location "$REGION" --uniform-bucket-level-access
g storage buckets update "$BUCKET" --update-labels "$LABELS"
# Recordings are big; keep half a year of them.
g storage buckets update "$BUCKET" --lifecycle-file <(echo '{"rule":[{"action":{"type":"Delete"},"condition":{"age":180}}]}')

g iam service-accounts create nym-perf-runner --display-name "nym perf runner"
g iam service-accounts create nym-perf-scheduler --display-name "nym perf scheduler"
g storage buckets add-iam-policy-binding "$BUCKET" --member "serviceAccount:$SA" --role roles/storage.objectAdmin
# Starting a VM that runs as nym-perf-runner needs actAs on it: the scheduler starts the perf VM, the perf VM the iperf3 VM.
for who in "$SCHED_SA" "$SA"; do
  g iam service-accounts add-iam-policy-binding "$SA" --member "serviceAccount:$who" --role roles/iam.serviceAccountUser
done
for s in nym-perf-mnemonic nym-perf-iperf-password nym-perf-iperf-private-key nym-perf-iperf-public-key \
         nym-perf-dumptriage-key nym-perf-dumptriage-compare-key; do
  if g secrets describe "$s" >/dev/null 2>&1; then
    g secrets add-iam-policy-binding "$s" --member "serviceAccount:$SA" --role roles/secretmanager.secretAccessor >/dev/null
  fi
done

g compute instances create nym-perf-iperf --zone "$ZONE" --machine-type e2-small --labels "$LABELS" \
  --image-family ubuntu-2404-lts-amd64 --image-project ubuntu-os-cloud --tags nym-perf-iperf \
  --service-account "$SA" --scopes cloud-platform \
  --metadata-from-file startup-script="$here/iperf-startup.sh"
g compute instances stop nym-perf-iperf --zone "$ZONE" --async  # the perf VM starts it when it needs it
g compute firewall-rules create nym-perf-iperf --allow tcp:5201 --target-tags nym-perf-iperf \
  --source-ranges 0.0.0.0/0 --description "iperf3 for nym perf runs: traffic arrives from Nym exit gateways"
g compute instances add-iam-policy-binding nym-perf-iperf --zone "$ZONE" --member "serviceAccount:$SA" --role roles/compute.instanceAdmin.v1

g compute instances create nym-perf --zone "$ZONE" --machine-type c3-standard-4 --labels "$LABELS" \
  --image-family ubuntu-2404-lts-amd64 --image-project ubuntu-os-cloud --boot-disk-size 200GB --boot-disk-type pd-balanced \
  --service-account "$SA" --scopes cloud-platform \
  --metadata nym-perf-bucket="$BUCKET",nym-perf-iperf-instance=nym-perf-iperf,nym-perf-plan=prepare \
  --metadata-from-file startup-script="$here/startup.sh"

g compute instances add-iam-policy-binding nym-perf --zone "$ZONE" --member "serviceAccount:$SCHED_SA" --role roles/compute.instanceAdmin.v1
g scheduler jobs create http start-nym-perf --location "$REGION" --schedule "0 3 * * 1" --time-zone UTC \
  --uri "https://compute.googleapis.com/compute/v1/projects/$PROJECT/zones/$ZONE/instances/nym-perf/start" --http-method POST \
  --oauth-service-account-email "$SCHED_SA"
echo "Done. The perf VM boots now with plan \"prepare\" (no account needed). Then set metadata nym-perf-plan to smoke.txt, trial.txt or weekly.txt."
