# Performance runs for nym-vpnd

Weekly, on a dedicated Linux VM: builds nym-vpnd for profiling, drives it through fixed scenarios with `nym-vpnc`,
records each run with `perf`, and compares the week with the last one. Results go to a GCS bucket. Optionally, the
on-CPU traces also go to DumpTriage, which picks a baseline and compares the two.

## What a run records

| Scenario | Repeats | Measures | Recorded |
|---|---|---|---|
| `connect-cold-{mixnet,two-hop}` | 5 | `connect_s` after a daemon restart | on-CPU and off-CPU |
| `connect-warm-{mixnet,two-hop}` | 5 | `connect_s` with the daemon warm | on-CPU and off-CPU |
| `throughput-{mixnet,two-hop}` | 5 | iperf3 `mbps`, `cpu_ms_per_mbyte` | on-CPU |
| `latency-{mixnet,two-hop}` | 5 | `rtt_ms_p50`, `rtt_ms_p95`, jitter, loss | not recorded |
| `idle-{mixnet,two-hop}` | 1 | 30 min connected: CPU, RSS growth, fds | on-CPU at 99 Hz |
| `churn-mixnet` | 1 | 50 connect/disconnect cycles: failures, leaks | on-CPU at 99 Hz |

Every run also records the daemon's CPU time, RSS, threads and fds from `/proc`.

Each run's folder (`<results>/<ref>/<label>/<scenario>/<repeat>/`) holds:

- **On-CPU recording:** `oncpu.data`, `oncpu.perf-script.txt`, `oncpu.folded`, `oncpu.svg`.
- **Off-CPU recording:** `offcpu.data`, plus `offcpu.folded` and `offcpu.svg` in microseconds of waiting per stack.
- **Metrics:** `metrics.json`.

Each ref's folder also holds `summary.json`, `report.md` and the binaries the run used (`bin-<label>/`, with symbols).

Why off-CPU: a slow connect is mostly waiting on the network, gateway lookups and DNS, not CPU, so the on-CPU flamegraph
of a connect is nearly empty. The off-CPU flamegraph shows where the wait was.

## Controls

- **Same commit:** each scenario runs 5 times on the same build, and `report.md` shows the spread between repeats.
  A change is flagged when two runs' repeats differ by a Mann-Whitney U test (p < 0.05) and the medians are at least
  5% apart. That holds up for scenarios whose repeats vary a lot, such as mixnet connects. For a scenario run fewer than
  3 times (idle, churn) a test says nothing, so the change has to be at least 20%. A change from 0 (failures, loss) is
  always flagged, and so is a scenario that had results before and has none now.
- **Planted regressions** (`plants/*.patch`, applied at build time and never committed):
  - `connect-sleep` adds 1.5 s of waiting to the connect path. It is checked on warm connects in both modes, since
    mixnet connects may vary too much to show it.
  - `packet-alloc` adds a 64 KiB allocation per packet received from the mixnet (the throughput test downloads).
  `report.md` says whether each was caught. If a patch no longer applies, the build fails loudly: refresh it.

## Running

Everything needs root, for perf and for the tunnel.

```sh
cd tests/perf
sudo python3 -m perfrun self-test --out /tmp/perf-self-test        # perf capture, without nym-vpnd
./build.sh ../.. origin/develop /tmp/bin                           # profiling build of a ref
sudo NYM_PERF_MNEMONIC=... python3 -m perfrun run --bin-dir /tmp/bin --out /tmp/results/develop --iperf-server <host>
python3 -m perfrun report --current /tmp/results/develop --previous /tmp/results/last-week
sudo ./run-plan.sh ../.. plans/smoke.txt /tmp/results              # several builds in a row
python3 -m unittest discover -s tests -t .                         # the harness's own tests
```

The build uses release settings plus full debug info and `-C force-frame-pointers=yes`, set through environment
overrides so older refs build the same way, with the Rust version from that ref's `.env`, as its CI built it. Stacks are walked with frame pointers (`--callgraph fp`). Rust's
prebuilt std has no frame pointers, so a few stacks through std are cut short; `--callgraph dwarf` avoids that at
much larger recordings.

## Run plans

A plan has one build per line: `<ref> <label> [perfrun run arguments]`. The label is `clean`, or `plant-<name>`.

| Plan | Contents |
|---|---|
| `plans/smoke.txt` | One short pass over every scenario, to shake out problems before a long plan. |
| `plans/weekly.txt` | `develop`, plus its two planted regressions. |
| `plans/trial.txt` | The last five releases oldest first, then `develop` and its plants. Meant for a test account that only lasts a few days: one pass gives a release-to-release series without waiting for weeks. |

## GCP

`gcp/provision.sh` creates the following, all labelled `purpose=nym-perf`. It spends money, so run it only with the
project owner's go-ahead.

- a bucket
- a runner service account
- the perf VM (c3-standard-4)
- an iperf3 server VM (e2-small, authenticated clients only). The perf VM starts it for each run, looks up its address
  (which changes at every start) and stops it at the end; it powers itself off after 24 hours at the latest.
- a firewall rule for iperf3, which has to be open to the internet because test traffic arrives from Nym exit gateways
- a Cloud Scheduler job that starts the perf VM on Mondays at 03:00 UTC

`gcp/startup.sh` runs at every boot of the perf VM:

1. Installs the toolchains (once), and perf for the running kernel (every boot, since kernels change between boots).
2. Reads the secrets.
3. Runs the plan named in the `nym-perf-plan` metadata. Its first clean ref is compared with the last clean ref of the
   newest earlier run in the bucket.
4. Copies the results to the bucket, deletes them from the VM's disk and powers the VM off.

With `nym-perf-plan=prepare`, it runs the self-test and builds every line of `plans/trial.txt` without connecting, so
everything is ready before a test account exists.

## DumpTriage

Uploading needs `DUMPTRIAGE_API_KEY`, an upload-scope key; the optional `DUMPTRIAGE_API_URL` sets the address. Each
upload sends `oncpu.perf-script.txt` (trace type `perf_script_text`) and a `manifest.json` (trigger type `schedule`,
tool `perf`). Each scenario has its own `hostToken`, so the service's automatic baseline for a scenario is its previous
upload.

- **Uploaded:** repeat 1 of every clean scenario. Repeat 2 goes up under `-control`, and planted runs under `-plant-<name>`.
- **Comparisons:** these need a full-scope key, so `dumptriage.json` lists them as pending. `perfrun compare --results <dir>`
  makes them with `DUMPTRIAGE_COMPARE_KEY`; the runner does it right away if that key is set.
- **Not uploaded:** off-CPU stacks, because the service doesn't take them yet. `perfrun upload` can send a finished run later.

## Secrets on the VM

The test account's mnemonic is passed to `nym-vpnc account set` on the command line, so it is visible to other users of
the VM while that runs. Use a dedicated VM and a dedicated test account.
