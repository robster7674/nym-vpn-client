#!/usr/bin/env bash
# Cross-builds nym-vpnd, nym-vpnc and libwg for FreeBSD from Linux, optionally with the test binaries.
#
# usage: scripts/freebsd-cross-build.sh <target> [--tests]
#   target: x86_64-unknown-freebsd | aarch64-unknown-freebsd | riscv64gc-unknown-freebsd
#
# Needs clang, lld, llvm-ar, curl, Go (the version libwg's go.mod asks for is fetched by Go itself) and
# rustup. aarch64 and riscv64gc are tier 3 Rust targets without a prebuilt std: they are built with
# nightly and -Zbuild-std. The FreeBSD base system is downloaded once into $FREEBSD_SYSROOT_DIR
# (default build/freebsd-sysroot) and used as the sysroot for C code, cgo and linking.
#
# Output: build/lib/<target>/libwg.a and the usual cargo target directory (CARGO_TARGET_DIR or
# nym-vpn-core/target).
set -euo pipefail

TARGET=${1:?usage: $0 <target> [--tests]}
TESTS=${2:-}
FREEBSD_RELEASE=${FREEBSD_RELEASE:-15.1-RELEASE}
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
SYSROOTS=${FREEBSD_SYSROOT_DIR:-$ROOT/build/freebsd-sysroot}

case "$TARGET" in
    x86_64-unknown-freebsd) dist=amd64/amd64; clang_target=x86_64-unknown-freebsd15; goarch=amd64; extra=() ;;
    aarch64-unknown-freebsd) dist=arm64/aarch64; clang_target=aarch64-unknown-freebsd15; goarch=arm64; extra=() ;;
    riscv64gc-unknown-freebsd)
        dist=riscv/riscv64; clang_target=riscv64-unknown-freebsd15; goarch=riscv64
        extra=(-march=rv64gc -mabi=lp64d) ;;
    *) echo "unsupported target $TARGET" >&2; exit 1 ;;
esac

# The FreeBSD base system as sysroot.
sysroot=$SYSROOTS/$TARGET
if [[ ! -f $sysroot/usr/include/stdio.h ]]; then
    mkdir -p "$sysroot"
    curl -fsSL "https://download.freebsd.org/releases/$dist/$FREEBSD_RELEASE/base.txz" -o "$sysroot.txz"
    tar -xf "$sysroot.txz" -C "$sysroot" ./usr/include ./usr/lib ./lib
    rm "$sysroot.txz"
fi

# clang wrappers: cc with lld for cargo and cc-rs, cc-nold for cgo (Go links the archive itself).
bin=$SYSROOTS/bin-$TARGET
mkdir -p "$bin"
printf '#!/bin/sh\nexec clang --target=%s %s --sysroot=%s -fuse-ld=lld "$@"\n' "$clang_target" "${extra[*]:-}" "$sysroot" > "$bin/cc"
printf '#!/bin/sh\nexec clang++ --target=%s %s --sysroot=%s -fuse-ld=lld "$@"\n' "$clang_target" "${extra[*]:-}" "$sysroot" > "$bin/cxx"
printf '#!/bin/sh\nexec clang --target=%s %s --sysroot=%s "$@"\n' "$clang_target" "${extra[*]:-}" "$sysroot" > "$bin/cc-nold"
chmod +x "$bin/cc" "$bin/cxx" "$bin/cc-nold"

# libwg. Go allows -buildmode=c-archive on freebsd/amd64 only; for arm64 and riscv64 the Go tools
# are rebuilt from a copy of GOROOT with the platform table patched (libwg/goplatform-freebsd.diff).
libwg_dir=$ROOT/wireguard/libwg
out=$ROOT/build/lib/$TARGET
mkdir -p "$out"
goroot=$(cd "$libwg_dir" && go env GOROOT)
if [[ $goarch != amd64 ]]; then
    patched=$ROOT/build/goroot-freebsd
    if [[ ! -f $patched/.patched || $(cat "$patched/.patched") != "$goroot" ]]; then
        rm -rf "$patched"
        mkdir -p "$patched"
        cp -R "$goroot/." "$patched/"
        chmod -R u+w "$patched"
        patch -p1 -f -N -r- -d "$patched" < "$libwg_dir/goplatform-freebsd.diff"
        tooldir=$(GOROOT=$patched GOTOOLCHAIN=local "$goroot/bin/go" env GOTOOLDIR)
        (cd "$patched/src" && GOROOT=$patched GOTOOLCHAIN=local "$goroot/bin/go" build -o "$patched/bin/go" cmd/go)
        for tool in compile link; do
            (cd "$patched/src" && GOROOT=$patched GOTOOLCHAIN=local "$goroot/bin/go" build -o "$tooldir/$tool" cmd/$tool)
        done
        echo "$goroot" > "$patched/.patched"
    fi
    goroot=$patched
fi
(cd "$libwg_dir" && GOROOT=$goroot GOTOOLCHAIN=local GOOS=freebsd GOARCH=$goarch CGO_ENABLED=1 CC="$bin/cc-nold" \
    "$goroot/bin/go" build -trimpath -buildmode c-archive -o "$out/libwg.a")

# Rust.
env_target=$(echo "$TARGET" | tr 'a-z-' 'A-Z_')
export "CC_${TARGET//-/_}=$bin/cc" "CXX_${TARGET//-/_}=$bin/cxx" "AR_${TARGET//-/_}=llvm-ar"
export "CARGO_TARGET_${env_target}_LINKER=$bin/cc"
cargo=(cargo)
if [[ $TARGET != x86_64-unknown-freebsd ]]; then
    cargo=(cargo +nightly)
    build_std=(-Zbuild-std)
    # indexmap 1.x looks for std with an autocfg probe, which cannot see a -Zbuild-std sysroot.
    export "CARGO_TARGET_${env_target}_RUSTFLAGS=--cfg has_std"
else
    build_std=()
fi

cd "$ROOT/nym-vpn-core"
"${cargo[@]}" build "${build_std[@]}" --target "$TARGET" -p nym-vpnd -p nym-vpnc
if [[ $TESTS == --tests ]]; then
    "${cargo[@]}" test --no-run "${build_std[@]}" --target "$TARGET" \
        -p nym-routing -p nym-firewall -p nym-dns -p nym-ipc --features nym-ipc/daemon \
        -p nym-offline-monitor -p nym-vpn-lib -p nym-vpnd --lib --bins
fi
