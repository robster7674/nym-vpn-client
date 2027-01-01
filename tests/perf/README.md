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
  5% apart. That holds up for scenarios whose repeats vary a lot, such as mixnet connects. With fewer than 4 repeats
  on either side (idle, churn, or repeats lost to failures) the test cannot reach p < 0.05, so the change has to be
  at least 20%. A change from 0 (failures, loss) is
  always flagged, and so is a scenario that had results before and has none now.
- **Planted regressions** (`plants/*.patch`, applied at build time and never committed):
  - `connect-sleep` adds 1.5 s of waiting to the connect path. It is checked on warm connects in both modes, since
    mixnet connects may vary too much to show it.
  - `packet-alloc` adds a 256 KiB allocation per packet received from the mixnet (the throughput test downloads).
    Its size is a first guess: calibrate it after the first real runs, so that it is caught but not by a mile.
  `report.md` says whether each was caught. If a patch no longer applies, the build fails loudly: refresh it.

## Running

Everything needs root, for perf and for the tunnel.

```sh
cd tests/perf
sudo python3 -m perfrun self-test --out /tmp/perf-self-test        # perf capture, without nym-vpnd
./build.sh ../.. origin/develop /tmp/bin                           # profiling build of a ref
sudo python3 -m perfrun daemon-check --bin-dir /tmp/bin --out /tmp/daemon-check   # the build's daemon, without an account
sudo NYM_PERF_MNEMONIC=... python3 -m perfrun run --bin-dir /tmp/bin --out /tmp/results/develop --iperf-server <host>
python3 -m perfrun report --current /tmp/results/develop --previous /tmp/results/last-week
sudo ./run-plan.sh ../.. plans/smoke.txt /tmp/results              # several builds in a row
python3 -m unittest discover -s tests -t .                         # the harness's own tests (CI: ci-perf-harness)
```

The build uses release settings (fat LTO, line-tables-only debug info, as shipped) without stripping, and `-C force-frame-pointers=yes`, set through environment
overrides so older refs build the same way, with the Rust version from that ref's `.env`, as its CI built it. Stacks are walked with frame pointers (`--callgraph fp`). Rust's
prebuilt std has no frame pointers, so a few stacks through std are cut short; `--callgraph dwarf` avoids that at
much larger recordings.
A build takes over half an hour, so `build.sh` keeps the binaries per commit and plant (`NYM_PERF_BIN_CACHE`, default
`~/.cache/nym-perf-bin`, zstd-compressed) and reuses them; a change to `build.sh`, to the plant's patch or to the Cargo and rustc settings
in the environment builds again, and entries unused for 30 days are deleted.
Long symbol names are shortened as the perf script text is written: nested generic arguments become `<…>` and
nothing over 400 characters is kept, because perf's inlined frames otherwise make the text hundreds of KB per sample.
On-CPU samples use the `cpu-clock` timer: cloud VMs have no PMU for perf's default `cycles` event.

## Run plans

The plans name `upstream/develop`: in a clone of the fork, add nymtech's repo as the `upstream` remote and fetch it
first (the VM does that at every boot).

A plan has one build per line: `<ref> <label> [perfrun run arguments]`. The label is `clean`, or `plant-<name>`.

| Plan | Contents |
|---|---|
| `plans/smoke.txt` | One short pass over every scenario, to shake out problems before a long plan. Its results (and those of any custom plan) go to `adhoc/` in the bucket, so they are never a weekly baseline. |
| `plans/weekly.txt` | `upstream/develop`, plus its two planted regressions. |
| `plans/trial.txt` | The last five releases oldest first, then `upstream/develop` and its plants. Meant for a test account that only lasts a few days: one pass gives a release-to-release series without waiting for weeks. |

## GCP

`gcp/provision.sh` sets up a project of its own. It spends money, so run it only with the project owner's go-ahead.
Its header lists what the owner sets up first: APIs, the VM service account and the secrets. It creates the following,
all labelled `purpose=nym-perf`:

- a bucket (90-day lifecycle)
- the perf VM: n2-standard-4 with a 60 GB standard disk, small because a stopped VM costs only its disk; startup adds an 8 GB swap file, since linking with fat LTO
  peaks near the VM's 16 GB
- an iperf3 server VM (e2-small, authenticated clients only). The perf VM starts it for each run, looks up its address
  (which changes at every start) and stops it at the end; it powers itself off after 48 hours at the latest.
- a firewall rule for iperf3, which has to be open to the internet because test traffic arrives from Nym exit gateways
- a Cloud Scheduler job that starts the perf VM on Mondays at 03:00 UTC, created paused

`gcp/startup.sh` runs at every boot of the perf VM:

1. Installs packages and rustup (once), and perf for the running kernel (every boot, since kernels change between boots).
2. Reads the secrets.
3. Runs the plan named in the `nym-perf-plan` metadata. Its first clean ref is compared with the last clean ref of the
   newest earlier run in the bucket.
4. Copies the results to the bucket and deletes them from the VM's disk.
5. Copies the boot's log to the bucket (`logs/`) and powers the VM off, whether the run succeeded or not.

With `nym-perf-plan=prepare`, it runs the self-test, builds every line of `plans/trial.txt` and runs `daemon-check` on
each build, all without connecting, so problems show before a test account exists. The log says
`built`/`BUILD FAILED` and `daemon check passed`/`DAEMON CHECK FAILED` per line. The release builds are reused by the
next run; the `upstream/develop` ones only if upstream has not moved since.

The plans build `upstream/develop` and upstream's release tags, which the VM fetches at every boot. Only the harness
and the plants come from this fork's develop, which nothing keeps in sync with upstream.

## DumpTriage

Uploading needs `DUMPTRIAGE_API_KEY`; the optional `DUMPTRIAGE_API_URL` sets the address. Each upload sends
`oncpu.perf-script.txt` (trace type `perf_script_text`) and a `manifest.json` (trigger type `schedule`, tool `perf`).
Each scenario has its own `hostToken`, so the service's automatic baseline for a scenario is its previous upload.

- **Uploaded:** repeat 1 of every clean scenario. Repeat 2 goes up under `-control`, and planted runs under `-plant-<name>`.
- **Comparisons:** these need a full-scope key. Without one, `dumptriage.json` lists them as pending, and
  `perfrun compare --results <dir>` makes them later with `DUMPTRIAGE_COMPARE_KEY`. The VM uses its one full-scope
  key for both.
- **Not uploaded:** off-CPU stacks, because the service doesn't take them yet.
- **Refused uploads** (for example while the service has traces turned off) are listed under `errors`; `perfrun upload`
  sends a finished run again from its folder.

## Secrets on the VM

The test account's mnemonic is passed to `nym-vpnc account set` on the command line, so it is visible to other users of
the VM while that runs. Use a dedicated VM and a dedicated test account.
