# Issues found during the FreeBSD port, for upstream

Found while porting and reviewing the daemon on FreeBSD 15.1 (2026-11 to 2026-12). Each entry says where the problem
is, who it affects, and whether the `freebsd-port-poc` branch fixes it. Commits are on that branch. Every claim was
checked a second time against `upstream/develop` in December 2026; line numbers refer to that tree.

## Affect other platforms, fixed on the branch

### 1. Any local user can block the daemon's IPC (high)

`nym-ipc/src/authentication/mod.rs`: the accept loop authenticated one connection at a time. After the
authentication check, even for a client it had denied, it waited without a limit for the client's one-byte query
(`AuthenticaticationQuery::recv`, mod.rs:138). Who can connect:

- **Linux:** the Unix socket is mode 0666 (`uds.rs:56`), so any local user can. In release builds a user outside the
  `nym-vpn` group first goes through polkit (up to 60 s), then hits the endless wait.
- **Windows:** the named pipe gives Everyone read and write (`named_pipe.rs:30-37`). The certificate check runs first,
  but the wait follows a denial too, so any local user can block release builds.
- **macOS debug builds without `xpc`:** the same socket, but every local user is already fully authorised there.
- **macOS release (XPC):** not shown either way. The connection is forwarded before `setCodeSigningRequirement`; whether
  an unsigned peer's connection is dropped needs testing on a Mac.

One client that connects and sends nothing makes every later client, the GUI included, wait for ever. On Linux the
IPC server has no shutdown signal of its own (`serve_with_incoming`, command_interface.rs:1608), so SIGTERM then hung
as well until systemd killed the daemon. A single failed `accept` (for example EMFILE) also ended the server, because
of `stream?` (mod.rs:165).

Fix (c11457ce6): connections are authenticated concurrently, at most 32 at a time. The query has 10 s and the whole
handshake 90 s, longer than the 60 s polkit prompt. Shutdown stays responsive, and failed accepts on the Unix socket
are logged and retried after 100 ms. Covered by six tests in `authentication::tests`, which run on Linux and FreeBSD.

Still open:

- The limit of 32 is global, not per user. A local user who keeps reconnecting can keep the slots and the listen
  backlog full, so the GUI is delayed or refused: the one-connection DoS becomes a sustained one that needs effort. A
  per-uid limit (the peer credentials are known on the Unix socket), or reading the query before polkit, would close
  it.
- On Windows a failed accept still ends the server: `named_pipe.rs:74,77` use `?` inside `try_stream!`, which ends the
  stream, and the layer then stops (mod.rs:224).
- The 100 ms pause after a failed accept is outside the `select!`, so shutdown waits for it.

### 2. FFI integer widths do not match libwg (medium)

`nym-wg-go/src/wireguard_go.rs` and `netstack.rs` passed `i32` where libwg takes Go `int`, which is 64 bits on 64-bit
targets:

- `wgTurnOn`: `mtu` on Linux, macOS and Windows; `fd` on Linux, macOS and Android.
- `wgNetTurnOn`: `mtu`, on every platform.
- Android's `wgTurnOnWithProxyFd`: `fd` (its `mtu` is `int32` and matched).

The upper half of these arguments was undefined. It works today because the x86-64 and arm64 code zero-extends 32-bit
register values; it would break with arguments passed on the stack, or with a different compiler. Only 64-bit targets
are affected.

Fix (eb9b94716): the arguments are declared as `isize`, which has the width of Go's `int` on every target. iOS keeps
its `int32` fd. Every other libwg export was checked and matches.

### 3. An unreadable config file is replaced by the defaults (high, data loss)

`nym-vpn-lib/src/service/config/config_manager.rs:61-94`: when the JSON or legacy TOML config cannot be parsed, the
daemon starts with the defaults, writes them over the JSON file, and deletes the TOML file. The user's settings are
lost without a trace except one log line. This has been so since 39a8b642d (2025-09-24). Together with issue 4, every
legacy TOML config with an exit gateway address was lost on the upgrade from a TOML-era daemon.

Fix (16bb33b9b, extended in d4009fa13): the unreadable file is renamed to `<name>.unreadable` (or
`<name>.unreadable.<n>`, so an earlier one is not replaced) before the defaults are written, and if the JSON file was
the unreadable one, a legacy TOML file next to it is read instead of deleted. If renaming fails, nothing is written
and later settings changes stay in memory. Covered by `unreadable_config_files_are_kept` and
`a_legacy_config_is_read_when_the_json_config_is_unreadable`.

Still open: a file kept after a downgrade (written by a newer version) is not restored when the newer version runs
again.

### 4. Config files are written in place (medium, data loss)

`nym-vpn-lib/src/service/config/mod.rs:422-443`, `write_json_config_file`: the file is truncated and then written,
with no temporary file, fsync or rename. A crash or power loss during the write leaves a truncated file, which issue 3
then replaced with the defaults. This is the likely cause of unreadable config files in the field.

Fix (d4009fa13): the config is written to `<name>.tmp`, synced, and renamed over the old file; the directory is synced
after the rename on Unix. Covered by `the_global_config_is_replaced_atomically`.

### 5. An unreadable global config is replaced by the defaults (medium, data loss)

`nym-vpn-lib/src/config.rs:59-67`, `GlobalConfig::read_from_config_dir`: the same pattern as issue 3 for the global
config. Any read or parse error writes the defaults, so `network_name` silently switches to mainnet and
`sentry_monitoring` is reset; the legacy TOML file is deleted on the next start. A failed write of a migrated config
was also treated as a read error.

Fix (d4009fa13): the unreadable file is kept as in issue 3 and the next file is tried; a failed write of the migrated
or default config is logged, and the TOML file is removed only once its contents are written. Covered by
`unreadable_global_config_files_are_kept`.

### 6. Legacy configs with an exit address do not load (medium)

`nym-vpn-lib/src/service/config/entry_exit.rs`: the legacy TOML stored `exit_point.Address` as the serialized
`Recipient` bytes, an array of 96 numbers (identity key, encryption key, gateway). Since 3ad65532c (2025-09-23) the
legacy type expects a base58 string, so such configs fail to parse, and issue 3 then deleted them.
`test_service_config_migrate_toml_address` could not catch this: it had been marked `#[ignore]` since dcd61ec4e
(2025-09-01), for an earlier (de)serialisation problem. Its expected JSON was also stale (v12, the layout is now v16).

Fix (e2f3bfd56): both forms are accepted (`#[serde(untagged)]`), and `Recipient::try_from_bytes` was added. The test
is updated and enabled again, and a test covers both forms. Its expected JSON names the version, so it needs updating
with every config version.

### 7. nym-ipc does not build on its own (low)

`cargo build -p nym-ipc --features daemon` fails on Linux: no nix `socket` and `user` features. The crate built only
through feature unification inside the workspace. Its tests also lack `strum/derive` and tokio's test features on every
platform. Fix (c11457ce6).

### 8. Proxy accept loops spin on errors (low)

`nym-vpn-lib/src/service/socks5/lazy_socks5/mod.rs:156-158`, `nym-vpn-lib/src/service/socks5/http_rpc.rs:129-131`
and `nym-socks5-proxy/src/proxy.rs:303-305` log a failed accept and retry at once. With EMFILE this busy-loops a CPU
core and floods the log. Fix (d4009fa13): a 100 ms pause after a failed accept.

### 9. A rebuilt libwg.a is ignored by cargo (low)

`nym-wg-go/build.rs` links libwg statically on Linux, macOS, iOS and FreeBSD, which bundles the archive into the
crate's rlib, but it tells cargo nothing about the archive. A rebuilt `build/lib/<target>/libwg.a` is therefore not
picked up until something in nym-wg-go itself changes, and the binaries silently keep the old Go code. On the branch
this hid a libwg fix from a test run. Fix (5c0f001b9): `rerun-if-changed` on the archive.

## Affect other platforms, not fixed

- **The polkit tests assume a non-root user (Linux).** `install_polkit_policy_errors_when_no_dir_writable` and
  `install_polkit_policy_falls_back_when_primary_unwritable` in `authentication/linux.rs` fail as root. As root they
  also create `/nonexistent/nym-vpn-test-readonly-*` directories with a policy file in them. The tests should create
  their read-only directories in a temporary directory, or skip themselves when run as root.
- **A signal during the first network fetch kills the daemon.** `nym-vpnd/src/main.rs:185` fetches the network
  environment when there is no cache; `shutdown_handler::install` runs only at main.rs:192. A SIGTERM or SIGINT in
  that window takes the default action and kills the daemon at once. Nothing needs cleaning up yet, so the impact is
  low. The Windows service registers its stop handler first but does not cancel the fetch.
- **Firewall rules block MLD and unicast DHCPv4 renewals, on every desktop platform.** Without `allow_lan`, every
  policy (Connecting, Connected, Blocked) allows only ICMPv6 types 133-137, so MLD reports (130, 131, 132, 143) are
  blocked, and allows DHCPv4 only to 255.255.255.255:67, so unicast renewals to the server are blocked. This is the
  same on macOS (macos.rs:886-1000), Linux (linux.rs:528-633), Windows (`permitdhcp.cpp`, `permitndp.cpp`) and FreeBSD.
  With `allow_lan` both are allowed. Whether a DHCP client is affected depends on whether it renews through a filtered
  socket or through BPF.

- **Shutdown waits for gateway fetches when offline (low).** Without internet, `nym-vpnd` takes 8 to 12 s to stop
  after SIGTERM: the VPN service exits only once its gateway-directory requests (the Fastly front doors) have failed.
  Seen on FreeBSD in a VM without internet; the code is shared, so other platforms likely behave the same. Not looked
  into further.

## FreeBSD only, fixed on the branch

- **`wgTurnOn` was declared without `mtu` on FreeBSD.** The `cfg(any(linux, macos))` gate shifted every FFI argument
  and crashed the daemon with a Go nil-pointer panic (8006d48f1). Upstream has the same gate, so every FreeBSD build
  needs this change.
- **pf could be silently bypassed after an administrator reloaded it.** Once the daemon had loaded its main ruleset,
  it never checked it again. After `pfctl -f /etc/pf.conf`, every later policy went into an anchor that nothing
  evaluated, and was reported as applied, so traffic leaked. The reset then emptied the administrator's new ruleset.
  Now the ruleset is checked for every policy, an unprotected one is refused, and a ruleset that is not ours is kept
  (878aa942e).
- **An anchor that only covered part of the traffic was accepted.** An anchor restricted to some traffic
  (`anchor "nym" in on em0`) or placed after `pass quick` rules was accepted. Now `anchor "nym" all` must be the first
  filter rule; scrub rules may come before it (878aa942e).
- **Translation rules with `pass` and skipped interfaces went unnoticed.** In an administrator's ruleset, `nat pass`,
  `rdr pass` and `binat pass` rules and `set skip on <if>` let traffic around every filter rule, the anchor included.
  The daemon now logs each one when it uses such a ruleset (d4009fa13).
- **States without ports survived policy changes.** ESP, GRE and IPv6-in-IPv4 states could not be parsed, so they
  were never killed (878aa942e).
- **Routes of other programs were taken over.** When a route already existed, the route manager changed it with
  `route change` and then deleted it on disconnect, even when it belonged to another VPN or to the administrator.
  Now an existing route is taken over only if it is identical (3a1adab70).
- **ENOBUFS on the routing socket switched the manager to polling for good.** It is now treated as a change
  (3a1adab70).
- **Mixnet mode carried no IPv6.** The tun crate opened the device without `TUNSIFHEAD`, which on FreeBSD means IPv4
  only. The port vendors the crate with a patch that sets the mode explicitly, on for the mixnet device (927531286).
  The first version of that patch wrote the ethertype into the 4-byte header instead of the address family, so tun(4)
  rejected every outgoing mixnet packet with EAFNOSUPPORT; the root test on a real tun device found it (3dbe175be).
  This also clears a mode that ppp(8), OpenVPN or wireguard-go left set on a reused `tunN`, which misframed every
  mixnet packet (first fixed in b2816205d).
- **IPv6 tunnel addresses went through duplicate address detection.** That left them tentative for about a second.
  Now DAD and link-local addresses are turned off on the tunnel (b2816205d).
- **Disconnecting a WireGuard tunnel hung for good.** wireguard-go destroys the tun interface when it stops
  (`NativeTun.Close` calls `tunDestroy`), and FreeBSD's `tun_destroy` sleeps until every descriptor of the device is
  closed. `connected_tunnel` stopped wireguard-go while it still held its own descriptor of each tun device (to return
  them in the Tombstone), so `wgTurnOff` never returned: the kernel stack shows `tun_destroy` in `cv_wait_sig`. This is
  most likely the `Disconnecting` hang of the first test run. On FreeBSD the daemon now closes its descriptors before
  the stop and returns no devices (5c0f001b9). A caller that passes a blocking fd hung the same way, because its reader
  stayed inside `read(2)` and so kept the device open; libwg now makes the fd non-blocking before handing it over
  (5c0f001b9). Two root tests run a real WireGuard peer in a vnet jail and stop the tunnels.
- **Earlier rounds** fixed crash recovery of pf and resolvconf, PPPoE uplinks on `tunN`, IPv6 link-local gateways
  without a zone, failed route batches, and per-state pf kills. See `freebsd-port-handoff.md`.

## Third-party code

- **tun crate 0.8.14, FreeBSD backend** (`vendor/tun`, see its `NYM-PATCH.md`):
  - It deletes an address that does not exist before setting one, which fails with EADDRNOTAVAIL. The port sets the
    address with ifconfig instead.
  - It opens the device without setting `TUNSIFHEAD`, so the device carries IPv4 only and keeps whatever mode an
    earlier user left. Patched in `vendor/tun` with a `packet_information` platform option; the patch should go to the
    crate, and the vendored copy can then be removed.
- **wireguard-go (amneziawg) `CreateTUNFromFile` on FreeBSD:** it turns `TUNSIFHEAD` on. When a later step fails, the
  device stays in that mode. The port closes the fd on that path; clearing the mode, or destroying the device, would be
  cleaner.
- **wireguard-go (amneziawg) `NativeTun.Close` on FreeBSD** destroys the interface even when the device came from
  `CreateTUNFromFile`, i.e. when the caller owns it. The destroy waits for every other descriptor of the tun, so a
  caller that keeps one hangs in `Close`. On Linux and macOS a device from a file is only closed. Not destroying a
  device it did not create would match those platforms. Also, `Close` wakes its routing-socket reader with
  `shutdown(2)`, which FreeBSD refuses with ENOTCONN on a raw socket; the reader only returns at the next routing
  message. The data-path tests did not hang on it, because the destroy itself produces such messages.

- **Go: `-buildmode=c-archive` is refused on freebsd/arm64 and freebsd/riscv64.** The runtime has the library entry
  points for both (`_rt0_arm64_freebsd_lib`, `_rt0_riscv64_freebsd_lib`), but `internal/platform` lists only
  freebsd/amd64. The build patches the table (`libwg/goplatform-freebsd.diff`); it should be reported to Go.
- **indexmap 1.9 under `-Zbuild-std`** (via schemars 0.8): its build script looks for std with an autocfg probe, which
  cannot see a sysroot built by `-Zbuild-std`, so the crate builds without std and fails. This hits every tier 3
  target cross-built from Linux (arm64 and riscv64 FreeBSD); native builds with the FreeBSD rust package are not
  affected. The cross-build script passes `--cfg has_std`. Moving to indexmap 2 (schemars 1) removes the probe.

## FreeBSD design limits, documented, not fixed

- **A host with its own pf ruleset must add `anchor "nym"` as its first filter rule** (in `/etc/pf.conf`). Otherwise
  the daemon refuses to connect, and the error state cannot block either. macOS inserts its anchor at the head with
  `DIOCCHANGERULE`; doing the same on FreeBSD needs that ioctl from Rust.
- **The ruleset is checked only when a policy is applied.** A `pfctl -f` while connected is noticed at the next policy
  change (reconnect, network change), not at once. Until then the anchor may not be evaluated.
- **Hosts that forward traffic** (routers, jails or VMs that use the host as their gateway) lose forwarded traffic
  that does not go through the tunnel, and with `allow_lan` forwarded LAN traffic is blocked as well. The daemon
  warns when `net.inet.ip.forwarding` or `net.inet6.ip6.forwarding` is set.
- **pf states carry no user.** An existing non-root connection to an endpoint that the policy allows only for root is
  kept.
- **In-tunnel states are not limited while connecting.** The states are not narrowed to the tunnel traffic that the
  `Connecting` policy allows.
- **A restarted daemon leaves the host unblocked.** After a crash, the restarted daemon flushes the anchor, so the
  host is unblocked until it connects again. This is the same as on Linux.
- **A failed connect can leave a tun device behind.** It is reused or destroyed on the next connect.
- **The rc.d script restarts the daemon without a limit** (`daemon -R 2`), two seconds after every exit. The daemon
  logs to `/var/log/nym-vpnd/nym-vpnd.log`; only output before its logger starts reaches syslog. The script's comment
  now says so (3dbe175be).
