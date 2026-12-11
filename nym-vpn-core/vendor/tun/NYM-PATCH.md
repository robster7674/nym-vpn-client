# Vendored tun 0.8.14

This is tun 0.8.14 from crates.io (https://github.com/meh/rust-tun), WTFPL, with one change for
FreeBSD, used through `[patch.crates-io]` in the workspace `Cargo.toml`.

## The change

`src/platform/freebsd/`: `PlatformConfig` gets `packet_information(bool)`, as on macOS. The device
sets `TUNSIFHEAD` to match when it is opened, and the reader and writer add and strip the 4-byte
address family header. Without the header, a FreeBSD tun device carries IPv4 only and drops IPv6.
The mode is set either way, because a tun device keeps it until it is destroyed.

`src/platform/posix/split.rs`: the header written on FreeBSD is the address family (`AF_INET`,
`AF_INET6`) in network byte order. The crate wrote an ethertype there (0x0800, 0x86DD), which
tun(4) rejects with EAFNOSUPPORT; nothing noticed, because the mode was never on.

Other platforms are unchanged. The examples, flake files and lock file of the crate are left out,
and `src/lib.rs` allows all lints, as Cargo does for a crates.io dependency.

## Removing it

Upstream tun 0.8.17 still hard-codes the mode off on FreeBSD and writes the ethertype. Once a
release has both fixed, drop
`vendor/tun` and the `[patch.crates-io]` entry.
