# Issues found during the FreeBSD port, for upstream

Found while porting and reviewing the daemon on FreeBSD 15.1 (2026-11 to 2026-12). Each entry says where the problem
is, who it affects, and whether the `freebsd-port-poc` branch fixes it. Commits are on that branch.

## Affect every platform, fixed on the branch

### 1. Any local user can block the daemon's IPC (high)

`nym-ipc/src/authentication/mod.rs`: the accept loop authenticated one connection at a time and waited without a
limit for the client's one-byte query (`AuthenticaticationQuery::recv`). The socket is mode 0666, so any local user
could connect, send nothing, and every later client, the GUI included, waited for ever. SIGTERM then hung as well, as
the wait was outside the shutdown `select!`. A single failed `accept` (for example EMFILE) also ended the server,
because of `stream?`.

Fix (c11457ce6): connections are authenticated concurrently (at most 32 at a time). The query has 10 s and the whole
handshake 90 s, which is longer than the 60 s polkit prompt. Shutdown stays responsive, and failed accepts are logged
and retried. Covered by five tests in `authentication::tests`, which run on Linux and FreeBSD.

### 2. FFI integer widths do not match libwg (medium)

`nym-wg-go/src/wireguard_go.rs` and `netstack.rs`: `wgTurnOn`, `wgNetTurnOn` and Android's `wgTurnOnWithProxyFd`
declare `mtu` and `fd` as Go `int`, which is 64 bits on 64-bit targets. Rust passed `i32`, so the upper half of these
arguments was undefined. It happens to work today because the x86-64 and arm64 code zero-extends 32-bit register
values. It would break with arguments passed on the stack, or with a different compiler.

Fix (eb9b94716): the arguments are declared as `isize`, which has the width of Go's `int` on every target. iOS keeps
its `int32` fd.

### 3. An unreadable config file is replaced by the defaults (high, data loss)

`nym-vpn-lib/src/service/config/config_manager.rs`, `VpnServiceConfigManager::new`: when the JSON or legacy TOML
config cannot be parsed, the daemon starts with the defaults, writes them over the JSON file, and deletes the TOML
file. The user's settings are lost without a trace except one log line. Together with issue 4, every legacy config
that had an exit gateway address was lost on upgrade.

Fix: the unreadable file is renamed to `<name>.unreadable` before the defaults are written. If renaming fails, nothing
is written. Covered by `unreadable_config_files_are_kept`.

### 4. Legacy configs with an exit address do not load, and their test was disabled (medium)

`nym-vpn-lib/src/service/config/entry_exit.rs`: the legacy TOML stored `exit_point.Address` as the serialized
`Recipient` bytes (an array of 96 numbers), but the migration expected a base58 string. Such configs failed to parse,
and then issue 3 deleted them. `test_service_config_migrate_toml_address` was marked
`#[ignore] // Temporarily disabled due to issues with ExitPoint::Address (de)serialisation.` That is the root cause of
the disabled test. Its expected JSON was also stale: it was still v12, but the current layout is v16.

Fix (e2f3bfd56): both forms are accepted (`#[serde(untagged)]`), and `Recipient::try_from_bytes` was added. The test
is updated and enabled again, and a test covers both forms.

### 5. nym-ipc does not build on its own on Linux (low)

`nym-ipc/Cargo.toml` enabled no nix features on Linux. The crate built only through feature unification inside the
workspace, so `cargo test -p nym-ipc --features daemon` failed. Fix (c11457ce6): `socket` and `user` were added.

## Affect every platform, not fixed

- **The polkit tests assume a non-root user.** `install_polkit_policy_errors_when_no_dir_writable` and
  `install_polkit_policy_falls_back_when_primary_unwritable` fail as root. Worse, as root they create
  `/nonexistent/nym-vpn-test-readonly-*` directories with a policy file in them. The tests should create their
  read-only directories in a temporary directory, or skip themselves when run as root.
- **The shutdown handler is installed after the startup network fetch.** In `nym-vpnd`, a SIGTERM sent during the
  first fetch of the network environment is not handled as a clean shutdown. This was found in review and not
  reproduced.
- **Firewall rules have gaps shared with macOS.** The `Blocked` and `Connecting` policies let out no MLD (IPv6
  multicast listener) reports. They also block unicast DHCPv4 renewals to the server's address; only broadcast is
  allowed. Leases are therefore renewed only when they rebind. Linux uses the same model.

## FreeBSD only, fixed on the branch

- **`wgTurnOn` was declared without `mtu` on FreeBSD.** The `cfg(any(linux, macos))` gate shifted every FFI argument
  and crashed the daemon with a Go nil-pointer panic (6dcbcb118). Upstream has the same gate, so every FreeBSD build
  needs this change.
- **pf could be silently bypassed after an administrator reloaded it.** Once the daemon had loaded its main ruleset,
  it never checked it again. After `pfctl -f /etc/pf.conf`, every later policy went into an anchor that nothing
  evaluated, and was reported as applied, so traffic leaked. The reset then emptied the administrator's new ruleset.
  Now the ruleset is checked for every policy, an unprotected one is refused, and a ruleset that is not ours is kept
  (878aa942e).
- **An anchor that only covered part of the traffic was accepted.** An anchor restricted to some traffic
  (`anchor "nym" in on em0`) or placed after `pass quick` rules was accepted. Now `anchor "nym" all` must be the first
  filter rule; scrub rules may come before it (878aa942e).
- **States without ports survived policy changes.** ESP, GRE and IPv6-in-IPv4 states could not be parsed, so they
  were never killed (878aa942e).
- **Routes of other programs were taken over.** When a route already existed, the route manager changed it with
  `route change` and then deleted it on disconnect, even when it belonged to another VPN or to the administrator.
  Now an existing route is taken over only if it is identical (3a1adab70).
- **ENOBUFS on the routing socket switched the manager to polling for good.** It is now treated as a change
  (3a1adab70).
- **A tunN reused after ppp(8), OpenVPN or wireguard-go could still be in IFHEAD mode.** That misframed every mixnet
  packet. The mode is now cleared explicitly (b2816205d).
- **IPv6 tunnel addresses went through duplicate address detection.** That left them tentative for about a second.
  Now DAD and link-local addresses are turned off on the tunnel (b2816205d).
- **Earlier rounds** fixed crash recovery of pf and resolvconf, PPPoE uplinks on `tunN`, IPv6 link-local gateways
  without a zone, failed route batches, and per-state pf kills. See `freebsd-port-handoff.md`.

## Third-party code

- **tun crate 0.8.14, FreeBSD backend:**
  - It deletes an address that does not exist before setting one, which fails with EADDRNOTAVAIL. The port sets the
    address with ifconfig instead.
  - It opens the device without `TUNSIFHEAD`, so the device carries IPv4 only, and mixnet mode has no IPv6 on
    FreeBSD.
  - It does not clear a `TUNSIFHEAD` that an earlier user of the device left set.

  All three should be fixed in the crate.
- **wireguard-go (amneziawg) `CreateTUNFromFile` on FreeBSD:** it turns `TUNSIFHEAD` on. When a later step fails, the
  device stays in that mode. The port closes the fd on that path; clearing the mode, or destroying the device, would be
  cleaner.

## FreeBSD design limits, documented, not fixed

- **A host with its own pf ruleset must add `anchor "nym"` as its first filter rule** (in `/etc/pf.conf`). Otherwise
  the daemon refuses to connect, and the error state cannot block either. macOS inserts its anchor at the head with
  `DIOCCHANGERULE`; doing the same on FreeBSD needs that ioctl from Rust.
- **Hosts that forward traffic** (routers, jails or VMs that use the host as their gateway) lose forwarded traffic
  that does not go through the tunnel, and with `allow_lan` forwarded LAN traffic is blocked as well. The daemon now
  warns when `net.inet.ip.forwarding` or `net.inet6.ip6.forwarding` is set.
- **pf states carry no user.** An existing non-root connection to an endpoint that the policy allows only for root is
  kept.
- **In-tunnel states are not limited while connecting.** The states are not narrowed to the tunnel traffic that the
  `Connecting` policy allows.
- **A restarted daemon leaves the host unblocked.** After a crash, the restarted daemon flushes the anchor, so the
  host is unblocked until it connects again. This is the same as on Linux.
- **A failed connect can leave a tun device behind.** It is reused or destroyed on the next connect.
- **The rc.d script restarts the daemon without a limit** (`daemon -R 2`). Its comment about syslog is misleading.
