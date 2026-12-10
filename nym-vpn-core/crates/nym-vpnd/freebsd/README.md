# NymVPN daemon on FreeBSD

Status: proof of concept, see `docs/freebsd-port-prd.md`.

## Build

```sh
pkg install git protobuf go127 cmake pkgconf gmake bash rust
export PATH=/usr/local/go127/bin:$PATH
./wireguard/build-wireguard-go.sh        # from the repository root
cd nym-vpn-core && cargo build --release -p nym-vpnd -p nym-vpnc
```

`wireguard-go` needs `-buildmode=c-archive`. Go lists it for FreeBSD/amd64 only, so on arm64 and
riscv64 the build script builds the Go tools from a patched copy of GOROOT
(`libwg/goplatform-freebsd.diff`).

Supported architectures: amd64, arm64 (aarch64) and riscv64. To cross-build from Linux instead,
`scripts/freebsd-cross-build.sh <target> [--tests]` downloads the FreeBSD base system as sysroot and
builds libwg and the binaries; arm64 and riscv64 are tier 3 Rust targets and use nightly with
`-Zbuild-std`.

## Install

```sh
install -m 755 target/release/nym-vpnd target/release/nym-vpnc /usr/local/bin/
install -m 755 crates/nym-vpnd/freebsd/nym_vpnd /usr/local/etc/rc.d/
pw groupadd nym-vpn
pw groupmod nym-vpn -m "$USER"
sysrc nym_vpnd_enable=YES
service nym_vpnd start
nym-vpnc status
```

## Notes

- The kill switch uses pf. The rules go into the `nym` anchor.
  - If pf is disabled or has no rules, the daemon loads a ruleset that only evaluates the anchor
    while a policy is active, and empties it (and disables pf again) afterwards.
  - If pf has rules of its own, add `anchor "nym"` as the first filter rule, for example in
    `/etc/pf.conf`. Without it the daemon refuses to connect rather than replace your rules.
  - When the policy changes, only the connections the new policy does not allow are cut.
- DNS is set through `resolvconf(8)`.
- Routes are managed with `route(8)`. A default route through the tunnel is installed as two /1
  routes, so the system default route is never changed.
- If the daemon dies, the next start removes the rules it left in the `nym` anchor and its
  `resolvconf` records. daemon(8) restarts it automatically.
- Split tunnelling is not supported.
