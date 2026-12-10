# FreeBSD port: handoff

Written for: an engineer (or agent) taking the FreeBSD port from "daemon builds and a tunnel comes up" to a client that
carries traffic, cleans up after itself and is fit for an upstream PR.

Tracking issue: robster7674/nym-vpn-client#1. PRD: [freebsd-port-prd.md](freebsd-port-prd.md). Branch
`freebsd-port-poc` (draft PR #11). Fork only: nothing goes upstream without Rob's explicit approval (#10).

## Where it stands (2026-12-10)

Everything that can be tested without a Nym account is done and passes on FreeBSD 15.1 amd64 and riscv64. The one
thing left is a full end-to-end run against the Nym network with a test account, on amd64, arm64 and riscv64:
[freebsd-e2e.sh](freebsd-e2e.sh) does it and reports each check as PASS or FAIL.

| Area | State | Tested by |
| --- | --- | --- |
| Build: nym-vpnd, nym-vpnc, libwg (amd64, arm64, riscv64) | done | `scripts/freebsd-cross-build.sh`; CI workflow `ci-nym-vpn-core-freebsd.yml` (not run yet, see below) |
| riscv64: every suite above, root tests and data-path tests included, daemon and rc.d | done | FreeBSD 15.1 riscv64 in QEMU (emulated), see "Sixth round" |
| Daemon as an rc.d service, IPC over the Unix socket, group check | done | VM: service start/stop, `kill -9` restart, status as a non-root member, stalled clients |
| WireGuard data path, one hop (wireguard-go on tun) | done | root test against a real WireGuard peer in a vnet jail: IPv4, IPv6, UDP back into the host |
| WireGuard data path, two hops (netstack entry, in-tunnel proxies, exit on tun) | done | root test against two peers in a vnet jail: ping and TCP through both hops |
| WireGuard disconnect (wgTurnOff) | fixed this round | both data-path tests stop their tunnels; the tun devices are gone afterwards |
| Mixnet device: IPv4 and IPv6 on tun with IFHEAD | done | root test on a real tun device |
| Routing: /1 split, PF_ROUTE monitor, takeover rules, PPPoE uplinks | done | 22 tests, 4 of them as root |
| Firewall: pf anchor, kill switch, state kills, crash recovery, ruleset checks | done | 37 tests, 6 of them as root against the real pfctl |
| DNS: resolvconf, crash recovery | done | 6 tests, 2 of them as root |
| Offline monitor | done | 7 tests |
| Config: atomic writes, unreadable files kept | done | Linux and FreeBSD tests |
| Real gateways, account, bandwidth, DNS through the tunnel, leaks, reconnect, network change | **open** | needs a test account: `freebsd-e2e.sh` |
| arm64 | builds and starts; test suites not run on arm64 yet; **not connected yet** | the suites and `freebsd-e2e.sh` on the arm64 VM |
| riscv64 against the Nym network | **open** | `freebsd-e2e.sh` on riscv64 hardware or a VM with network access |

Coverage of the production lines in the port's FreeBSD files: 96.1% (894 of 930). Upstream-facing findings are in
[freebsd-upstream-issues.md](freebsd-upstream-issues.md).

## First test run on a cloud VM (2026-11-09, FreeBSD 15.1 amd64)

Works, verified on the test VM:
- `nym-vpnd` and `nym-vpnc` build, run as an rc.d service and talk to each other.
- Account is added and reads `ReadyToConnect`. Gateways list.
- WireGuard two-hop connect (after #12 and the tun address fix): `tun0` (entry) and `tun1` (exit) come up with IPv4 and
  IPv6 addresses, the default route moves to `tun1`, and the pf `nym` anchor loads the kill switch.
- Error state keeps traffic blocked; `disconnect` from the error state restores routes, `resolv.conf` and pf.

Not working, seen in the second retest (`~/wg1.log` on the VM):
1. **No traffic through the tunnel.** `curl https://ipinfo.io/ip` returned nothing. Inconclusive on its own because DNS
   also failed. Retest with an IP literal (`curl http://1.1.1.1`, `ping 1.1.1.1`, and over IPv6) and check the WireGuard
   handshake on both hops.
2. **DNS.** `resolv.conf` is not changed on connect (still the GCP metadata resolver). The anchor has
   `block return out quick proto {tcp,udp} ... port = domain` ahead of `pass quick on tun0/tun1 all`, so port 53 is
   blocked inside the tunnel as well. Decide what the design is (resolver on the tunnel, or a local forwarder) and make
   `nym-dns` and the pf rules agree. Phase 2 is not done.
3. **`nym-vpnc disconnect` hangs in `Disconnecting`.** After 8 s the state was still `Disconnecting`, the default route
   (`10.164.0.1`) was still missing, `tun0`/`tun1` host routes were still present, and 29 anchor rules were still
   loaded. Something later cleared it (DHCP renewed at 16:40, 27 minutes after) but SSH never came back and the VM
   needed a reset. Find what blocks teardown (`wgTurnOff`, tun device destroy, or the route restore). The daemon log is
   not in `/var/log/daemon.log` in a useful form, so first make the rc.d `daemon -S` logging reach a file you can read.
4. **A daemon crash leaves the host without a default route** (#13). Nothing repairs it on the next start.

Not tested yet: mixnet mode, reconnect, network-change handling, IPv6 leak checks, anything on arm64 (the daemon builds
and starts there, see #2, but no connect was tried).

## Changes after the retest (2026-12-09, not yet run on a VM)

A code review of the branch found likely causes for items 1, 3 and 4 above. The fixes below are on the branch. They
cross-compile and pass clippy for `x86_64-unknown-freebsd`, and their unit tests pass, but none of them has run on
FreeBSD yet. Retest everything above, starting with items 1 and 3.

- **Default route** (items 3 and 4, #13): `nym-routing` installed `0.0.0.0/0` through the tunnel with `route change`,
  which overwrote the system default route, and later deleted it. A default route through the tunnel is now installed
  as `0.0.0.0/1` + `128.0.0.0/1` (and `::/1` + `8000::/1`), so the system default route is never touched.
- **Routing loop** (item 1): once the tunnel carried the default route, the 1-second poller took `tun1` as the new
  system default and re-added the entry gateway's host route through the tunnel. Default routes are now read from
  `netstat -rn` and tunnel interfaces are ignored.
- **`TUNSIFHEAD`** (item 1): wireguard-go's `CreateTUNFromFile` does not put the tun device into IFHEAD mode, but its
  `Read`/`Write` expect the 4-byte address family header, so every packet was shifted by 4 bytes. libwg now sets
  `TUNSIFHEAD` before handing the fd to wireguard-go (`wireguard/libwg/tun_prepare_freebsd.go`). Worth reporting to
  wireguard-go.
- **Route polling**: replaced by a `PF_ROUTE` socket that wakes the manager on route, address and interface changes,
  with a 60-second fallback poll.
- **pf**:
  - Only the states the new policy would not allow are killed, as on macOS. `pfctl -F states` cut every connection on
    the host.
  - The main ruleset is replaced only when pf is disabled or has no rules. A ruleset with rules of its own and no
    `anchor "nym"` now fails the policy (`AnchorNotReferenced`) instead of being replaced and restored from
    `/etc/pf.conf`, which would wipe a router's rules (OPNsense does not load its rules from `/etc/pf.conf`).
  - `pass quick on lo0 all` comes first in the anchor, so the DNS block does not catch the local resolver.
  - Rules left in the anchor by a crashed daemon are flushed when the firewall starts.
- **DNS**: `*.nym` resolvconf records left by a crashed daemon are removed when the DNS monitor starts. Item 2 may be a
  consequence of item 1; retest before changing the design.
- **IPC**: the group check now also runs in debug builds (#5).
- The two `unused mut` warnings are fixed and the daemon passes clippy for FreeBSD.

### Run on FreeBSD 15.1 in QEMU (2026-12-09)

The branch was cross-built from Linux (daemon, CLI, libwg with cgo, test binaries) and run in a FreeBSD 15.1-RELEASE
amd64 VM under QEMU. The VM had no route to the Nym network, so nothing was connected. Results:

- All unit tests and all root-only (`#[ignore]`) tests pass: nym-routing 7 (including the routing socket and the /1
  split), nym-firewall 10 (including applying and resetting a policy, keeping a ruleset with the anchor, and refusing
  one without it), nym-dns 2, nym-vpnd 1 (core limit).
- Killing the process that holds a tun device removes the /1 routes through it, and the system default route stays.
  The interface itself stays, down, and is reused.
- `nym-vpnd` starts from the rc.d script and answers `nym-vpnc status`.
- After `kill -9`, daemon(8) restarts `nym-vpnd`, and the new daemon removes rules left in the `nym` anchor and a stale
  `*.nym` resolvconf record.

Still to check with the Nym network: traffic, DNS and disconnect (items 1 to 3), and the mixnet mode.

To run the same in QEMU: download `FreeBSD-15.1-RELEASE-amd64-ufs.qcow2.xz` from download.freebsd.org, build libwg with
`CGO_ENABLED=1 GOOS=freebsd CC=<clang wrapper with the sysroot>` and the Rust binaries with that wrapper as
`CARGO_TARGET_X86_64_UNKNOWN_FREEBSD_LINKER` (add `-fuse-ld=lld`), put them on an ISO, and boot with
`qemu-system-x86_64 -nographic -cdrom payload.iso`. At the loader prompt, `set console=comconsole` before `boot`, or the
kernel console goes to the emulated screen.

### Second review (2026-12-09)

Fixed, with unit tests, and run in the QEMU VM (routing 10, firewall 14, DNS 2, IPC 12 tests pass, also as a
non-root user for IPC):

- pf: a ruleset that is loaded while pf is disabled is no longer replaced and later emptied. Any non-empty main
  ruleset without the `nym` anchor is refused.
- Routing: an IPv6 link-local gateway is passed to route(8) with its zone (`fe80::1%em0`). A failed batch in
  `add_routes` no longer leaves its earlier routes in the required set.
- `set_ipv6_addr` checks the exit status of ifconfig. libwg closes the tun fd when `TUNSIFHEAD` fails.
- Mixnet mode carries no IPv6 on FreeBSD for now: the tun crate opens the device without `TUNSIFHEAD`, so the
  device drops every non-IPv4 packet. pf blocks IPv6 instead, and applications fall back to IPv4.
- nym-ipc tests compile with the `daemon` feature (strum `derive` in dev-dependencies).

Third round (2026-12-09), fixing what the second review left open and what a further review found:

- PPPoE through ppp(8): a default route on `tunN` is used as the uplink when there is no physical one, and counts as
  physical, not as a competing VPN. The VPN's own routes are /1 halves, which netstat never lists as `default`.
- pf state kills: states are read with `pfctl -s states -vv`. Where two hosts share an allowed state (the tunnel to the
  gateway), the disallowed states between them are killed one by one with `pfctl -k id -k <id>/<creatorid>`; otherwise
  all states between them at once. The entry gateway is allowed only on its own port, and DNS states to a LAN resolver
  are killed, as the rules block new ones.
- Crash recovery: what the firewall changes outside the anchor is kept in `/var/run/nym-vpnd.pf`. A restarted daemon
  empties the main ruleset and disables pf again if the ruleset is still its own; a ruleset an admin loaded since is
  left alone. `reset_policy` no longer fails when pf is already disabled.
- Routing: a failed batch undoes only its own routes, and a routing socket error falls back to polling instead of
  stopping the route manager. DNS reset carries on with the other records when resolvconf cannot be started.

Known limits:

- pf states carry no user, so an existing non-root connection to an endpoint the policy allows only for root (the
  entry gateway port, the API) is kept. New ones are blocked by the rules.
- Mixnet mode carries no IPv6 (see above). IPv6 DNS servers are still configured, and their queries are refused by pf,
  so lookups fall back to IPv4 servers.

Test coverage (2026-12-09): 84.5% of the production lines in the FreeBSD files (940 of 1,112), measured with
`-C instrument-coverage` builds run in the QEMU VM, root-only tests included: tun_ipv6 100%, firewall 91.6%, DNS 84.3%,
routing 80.7%, IPC authentication 55.8%, offline monitor 54.3%. The gaps are mostly pfctl, route(8) and resolvconf
failure paths and the reactions to a changing uplink.

To measure it: build the tests with `CARGO_TARGET_X86_64_UNKNOWN_FREEBSD_RUSTFLAGS="-C instrument-coverage"`, run them
on FreeBSD with `LLVM_PROFILE_FILE=/tmp/cov/%p-%m.profraw`, copy the profiles back, and run `llvm-profdata merge` and
`llvm-cov report` from the rustup `llvm-tools` component on the same binaries.

### Fourth round (2026-12-09): more bugs, upstream merge, coverage

Upstream `develop` was merged (8 commits, no conflicts). A further review found more bugs. Each one is listed, with
the commit that fixes it, in [freebsd-upstream-issues.md](freebsd-upstream-issues.md), which is written for upstream.
The most serious:

- Any local user could block every IPC client, and the daemon's shutdown, by connecting and sending nothing. This
  affects all platforms.
- After an administrator reloaded pf, policies went into an anchor that nothing evaluated, so traffic leaked while the
  daemon reported the firewall as applied.
- An unreadable config file was replaced by the defaults and the legacy TOML deleted. A legacy config with an exit
  address was always unreadable, which is also why upstream disabled `test_service_config_migrate_toml_address`.
  Both are fixed and the test is enabled again.

Coverage tests were added where the FreeBSD files were below 90%:

- DNS failure paths, using a fake resolvconf.
- IPC: secondary groups, and clients on the real socket.
- Offline monitor: following a removed and restored default route.
- Routing: refresh, failed batches, and the takeover of existing routes.

Results in the QEMU VM (FreeBSD 15.1), with root-only tests included:

| Suite | Passed |
| --- | --- |
| routing | 15 |
| firewall | 22 |
| DNS | 6 |
| IPC | 21 |
| offline monitor | 2 |
| nym-vpnd | 1 |
| nym-vpn-lib | 129 (the re-enabled config test included) |
| IPC, as a normal user | 20 |
| DNS, as a normal user | 4 |

Every suite leaves pf disabled with no rules, the default route in place, and no tun device behind. The installed
daemon answered `nym-vpnc status` while three clients connected and sent nothing, and it stopped in 4 s with those
clients still connected. The previous daemon binary, still running from an earlier boot, blocked in the same check,
which reproduced the IPC bug. After `kill -9`, the restarted daemon removed the stale anchor rules and the resolvconf
record.

Coverage of production lines in the FreeBSD files rose from 84.5% to 89.7% (958 of 1,068; the IPC accept loop is now
counted too):

| File | Coverage |
| --- | --- |
| tun_ipv6 | 100% |
| DNS | 100% |
| routing | 91.5% |
| firewall | 89.5% |
| IPC authentication | 89.1% |
| offline monitor | 78.4% |
| IPC accept loop | 71.7% |

A test for `AuthenticationMaterial::new`, added after that run, covers about 13 more lines of the accept loop. What
remains is mostly pfctl and route(8) failure paths, and error branches that a running system cannot reach: a user name
with a NUL byte, or `getgrouplist` failing.

Two traps in the VM runs: the host disk filled up during a run, which made the VM's disk writes fail and a run hang;
and the VM's own root filesystem filled with payload copies from earlier runs. Clean both between runs.

### Fifth round (2026-12-10): data path, disconnect hang, CI

- **WireGuard disconnect hung for good.** wireguard-go destroys the tun interface when it stops, and FreeBSD's
  `tun_destroy` sleeps until every descriptor of the device is closed. `connected_tunnel` still held its own
  descriptors (for the Tombstone), so `wgTurnOff` never returned; `procstat -kk` shows `tun_destroy` in `cv_wait_sig`.
  This is most likely item 3 of the first run ("disconnect hangs in Disconnecting"). On FreeBSD the descriptors are now
  closed before the stop, and libwg makes the fd non-blocking so a reader cannot hold the device open either
  (5c0f001b9).
- **Mixnet packets were rejected.** The vendored tun patch wrote the ethertype as the IFHEAD header instead of the
  address family; tun(4) answered EAFNOSUPPORT. Fixed (3dbe175be), found by the root test on a real device.
- **A rebuilt libwg.a was ignored by cargo** until nym-wg-go itself changed. The build script now tracks it.
- **Config files** are written atomically, and an unreadable one is kept as `<name>.unreadable[.N]` instead of being
  overwritten; the global config gets the same treatment. Proxy accept loops pause after an error (d4009fa13).
- **Fault injection.** The pfctl, route(8), netstat and sysctl paths now go through a test seam with fake scripts, so
  their failure paths are tested; the offline monitor gets a fake route manager (cc22d4f66).
- **Data-path tests.** Two root tests build a vnet jail with an epair and real wg(4) peers: one hop with wireguard-go
  on a tun device, and two hops as `connected_tunnel` builds them (netstack entry, in-tunnel UDP and TCP proxies, exit
  tunnel on tun). Both stop their tunnels and check that the tun devices are gone.
- **CI.** `.github/workflows/ci-nym-vpn-core-freebsd.yml` builds libwg, runs clippy, builds the binaries and runs every
  FreeBSD suite with the root tests in a FreeBSD 15.1 VM (vmactions/freebsd-vm). It has not run yet: this fork has run
  no Actions for the branch since 2026-11-09, and a manual dispatch needs the workflow on the default branch. Enable
  Actions for pull requests on the fork, or run it once the workflow reaches `develop`.
- **E2E script.** `freebsd-e2e.sh` was rewritten: both modes, the exit address against the uplink's, IPv6 leaks, DNS and resolver bypass, LAN
  allow/block, reconnect, network change, disconnect cleanup, and a crash while connected. It reads the uplink from the
  system, takes the mnemonic from a root-only file without logging it, and restores the network from a watchdog.
- **Logging.** As a service the daemon logs to `/var/log/nym-vpnd/nym-vpnd.log`; only output from before its logger
  starts reaches syslog. The rc.d script's comment now says so.

Results in the QEMU VM (FreeBSD 15.1), root-only tests included:

| Suite | As root | As a normal user |
| --- | --- | --- |
| routing | 22 | 18 (4 need root) |
| firewall | 37 | 31 (6 need root) |
| DNS | 6 | 4 (2 need root) |
| IPC | 23 | 22 (1 needs root) |
| offline monitor | 7 | |
| nym-vpnd | 1 | |
| nym-vpn-lib | 134, both data-path tests included | |

Every suite leaves pf disabled with no rules, the default route in place, and no tun device, jail or epair behind.
The daemon answers at once, answers a non-root group member while three clients stall, and restarts cleanly after
`kill -9`, as a plain process and under the rc.d script. It takes 8 to 12 s to stop in the VM, which has no internet:
the VPN service waits for its gateway-directory fetches to give up. That is not FreeBSD-specific.

Coverage of production lines (lines before the test module; root tests included):

| File | Fourth round | Now |
| --- | --- | --- |
| tun_ipv6 | 100% | 100% |
| DNS | 100% | 100% |
| firewall | 89.5% | 97.7% |
| IPC accept loop (`authentication/mod.rs`) | 71.7% | 96.3% |
| routing | 91.5% | 94.0% |
| offline monitor | 78.4% | 94.0% |
| IPC authentication (`authentication/freebsd.rs`) | 89.1% | 92.3% |

What is left needs a kernel fault (a routing socket that cannot be opened or read) or cannot happen on a running
system (a user name with a NUL byte, `getgrouplist` failing, an authentication that times out in a test that does not
wait 10 s). The patched lines of the vendored tun crate are all covered.

### Sixth round (2026-12-10): RISC-V

The port builds and passes every test on FreeBSD 15.1 riscv64, in QEMU (`virt` machine, OpenSBI and U-Boot, 4
emulated harts, 6 GB). Nothing in the port's own code needed changing. What it took:

- **Go**: `-buildmode=c-archive` is refused on freebsd/riscv64 as on freebsd/arm64, although the runtime has the
  entry point. The platform patch now covers both (`libwg/goplatform-freebsd.diff`), and `build-wireguard-go.sh`
  applies it for `riscv64gc-unknown-freebsd`. On FreeBSD it now reads the architecture with `uname -p` (`uname -m`
  says `riscv`).
- **Rust**: `riscv64gc-unknown-freebsd` (like `aarch64-unknown-freebsd`) is tier 3, without a prebuilt std, so a
  cross-build uses nightly with `-Zbuild-std`. One dependency, indexmap 1.9 via schemars 0.8, then misdetects std and
  needs `--cfg has_std`. A native build on a riscv64 FreeBSD host with the rust package needs neither.
- **`scripts/freebsd-cross-build.sh <target> [--tests]`** does all of it from Linux: it downloads the FreeBSD base
  system as sysroot, writes clang wrappers, builds the patched Go tools and libwg, and builds the daemon, the CLI and
  the test binaries. Tested for riscv64gc and aarch64. The CI workflow has a `cross-build` job for both.

Results on riscv64 (all pass; emulated, so slower):

| Suite | As root | As a normal user |
| --- | --- | --- |
| routing | 22 | 18 |
| firewall | 37 | 31 |
| DNS | 6 | 4 |
| IPC | 23 | 22 |
| offline monitor | 7 | |
| nym-vpnd | 1 | |
| nym-vpn-lib | 134, both WireGuard data-path tests and the mixnet device test included | |

The daemon answers a non-root group member while three clients stall, restarts cleanly after `kill -9`, and runs
under the rc.d script (start, restart by daemon(8) after `kill -9`, stop). No suite leaves pf rules, routes, tun
devices, jails or epairs behind. Coverage was not measured on riscv64; the code is the same as on amd64.

One trap: an out-of-memory kill of QEMU on the host left the guest's UFS root inconsistent, and the next boot
stopped in single-user mode. `fsck -y /dev/gpt/rootfs` from the single-user shell repaired it.

### Cross-checking without a VM

`cargo check` and `cargo clippy` for FreeBSD work from Linux with a FreeBSD sysroot for the C dependencies (aws-lc):

```sh
rustup target add x86_64-unknown-freebsd
mkdir -p ~/freebsd-sysroot && cd ~/freebsd-sysroot
curl -O https://download.freebsd.org/releases/amd64/15.1-RELEASE/base.txz
tar -xf base.txz ./usr/include ./usr/lib ./lib
printf '#!/bin/sh\nexec clang --target=x86_64-unknown-freebsd15 --sysroot=%s "$@"\n' ~/freebsd-sysroot > ~/bin/fbsd-cc
chmod +x ~/bin/fbsd-cc
export CC_x86_64_unknown_freebsd=~/bin/fbsd-cc AR_x86_64_unknown_freebsd=llvm-ar
cargo clippy --target x86_64-unknown-freebsd -p nym-vpnd -p nym-vpnc
```

Linking works the same way with `-fuse-ld=lld` in the wrapper and libwg built with cgo against the sysroot; see the
QEMU section above.

## Bugs found on the way, all fixed on the branch

- `tun` crate FreeBSD backend deletes an address that does not exist before setting one (`EADDRNOTAVAIL`): the address is
  now set with `ifconfig` (003f30116).
- `wgTurnOn` was declared and called without `mtu` on FreeBSD, shifting all FFI arguments and crashing the daemon with a
  Go nil-pointer panic (#12, 6dcbcb118). Linux/macOS code is unchanged. Upstream `nymtech/nym-vpn-client` has the same
  `cfg(any(linux, macos))` gate, so any FreeBSD build needs this change; it is not in any Nym release.

## Test environment

- amd64 and arm64: FreeBSD 15.1 cloud VMs. Access details are kept outside the repository. Stop both VMs when idle.
- Source is `~/src/nym-vpn-client` on the VM. Build with `cargo build -p nym-vpnd -p nym-vpnc` in `nym-vpn-core`
  (debug build, about 3 minutes, binaries are 3 GB), then `sudo install` into `/usr/local/bin` and
  `sudo service nym_vpnd restart`. rc.d script: `crates/nym-vpnd/freebsd/nym_vpnd`.
- Test run: [freebsd-e2e.sh](freebsd-e2e.sh), as root: `sh freebsd-e2e.sh [wireguard] [mixnet]`. Start it detached
  with `daemon -f -o /root/e2e.out sh freebsd-e2e.sh`; `nohup ... &` over SSH did not start it.

### Things that cost hours

- **The kill switch cuts your SSH session** as soon as the tunnel is up (inbound replies go out through the blocked
  interface). Always start a watchdog first, and never `kill` it unless disconnect has verifiably finished. In the second
  run the script killed its own watchdog after `disconnect` hung, which is why the VM stayed dark.
- If the VM is unreachable and its serial console log shows dhclient `No route to host`, a reset from the cloud
  console is the only way back. The disk survives.
- Do not trust `grep nym /var/log/messages`: the hostname contains `nym`.
- The core dump from the crash is `/nym-vpnd.core` (346 MB, ELF64 `ET_CORE`, OSABI FreeBSD). Cores contain the account
  and WireGuard keys; treat them as secrets.

## What is left

Only the end-to-end run needs anything that is not in the repository: a funded test account.

1. On the amd64 VM: build and install the branch, start the service, then
   `NYM_MNEMONIC_FILE=/root/mnemonic daemon -f -o /root/e2e.out sh freebsd-e2e.sh`. Check that every line is PASS.
   Watch `/var/log/nym-vpnd/nym-vpnd.log` during the disconnect: it should take seconds now.
2. The same on the arm64 VM, after running the test suites there once (they have only run on amd64 and riscv64).
3. The same on riscv64, on hardware or in a VM with network access (the QEMU VM here had none).
4. Then, outside the code: report the upstream issues (with Rob's approval, #10), coordinate with Lennet's os-nymvpn,
   and take PR #11 out of draft.

Decisions that do not block a release: #6 (`if_wg` instead of wireguard-go) and #8 (split tunnelling).
