#!/usr/bin/env bash
# Startup script of the iperf3 server VM. Needs the secrets nym-perf-iperf-private-key and nym-perf-iperf-password.
# It must be reachable from the internet, because the test traffic arrives from Nym exit gateways, so it takes
# authenticated clients only. The perf VM stops it when its run ends; it powers itself off after 48 hours in case that
# never happens (the trial plan alone can take about a day).
set -euo pipefail
# First, so that no later failure can leave an internet-facing VM running.
shutdown -h +2880 "iperf3 server: 48 hours are up"
umask 077
# No one answers package prompts here (iperf3 asks whether to run as a daemon): take the defaults.
export DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a
dpkg --configure -a
secret() { gcloud secrets versions access latest --secret "$1"; }

# Reachable from the internet before any credential check, so always the latest packaged iperf3.
apt-get update && apt-get install -y iperf3 && apt-get install -y --only-upgrade iperf3
install -d -m 700 /etc/iperf3
secret nym-perf-iperf-private-key > /etc/iperf3/private.pem
# iperf3's credentials file: user,sha256(password-with-"{user}"-prefix)
printf 'nym-perf,%s\n' "$(printf '{nym-perf}%s' "$(secret nym-perf-iperf-password)" | sha256sum | cut -d' ' -f1)" > /etc/iperf3/users.csv

iperf3 -s --rsa-private-key-path /etc/iperf3/private.pem --authorized-users-path /etc/iperf3/users.csv
