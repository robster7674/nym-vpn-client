#!/usr/bin/env bash
# Builds nym-vpnd and nym-vpnc at a git ref for profiling: release, with full symbols and frame pointers,
# optionally with a planted regression from plants/. Works for older refs too: the profile is set through
# environment overrides, not a Cargo profile the ref may not have.
#
#   build.sh <repo> <ref> <bin-dir> [plant]
set -euo pipefail

repo=$(realpath "$1") ref=$2 bin_dir=$3 plant=${4:-}
here=$(dirname "$(realpath "$0")")
work=$(mktemp -d)
trap 'git -C "$repo" worktree remove --force "$work/src" 2>/dev/null || true; rm -rf "$work"' EXIT

git -C "$repo" worktree add --detach -q "$work/src" "$ref"
if [[ -n "$plant" ]]; then
  git -C "$work/src" apply --3way "$here/plants/$plant.patch" \
    || { echo "plant $plant does not apply to $ref: refresh plants/$plant.patch" >&2; exit 2; }
fi

cd "$work/src"
# Each ref with the Rust and Go its CI used, so a release is profiled as it shipped.
rust_version=$(sed -n 's/^RUST_VERSION=//p' .env)
if [[ -n "$rust_version" ]]; then
  rustup toolchain install --profile minimal "$rust_version"
  export RUSTUP_TOOLCHAIN=$rust_version
fi
go_version=$(sed -n 's/^GOLANG_VERSION=//p' .env)
if [[ -n "$go_version" && "$(go env GOVERSION 2>/dev/null)" != "go$go_version" ]]; then
  goroot="${NYM_PERF_GO_CACHE:-$HOME/.cache/nym-perf-go}/go$go_version"
  if [[ ! -x "$goroot/bin/go" ]]; then
    mkdir -p "$goroot"
    arch=$(uname -m); arch=${arch/x86_64/amd64}; arch=${arch/aarch64/arm64}
    curl -sSfL "https://go.dev/dl/go$go_version.linux-$arch.tar.gz" | tar -xz -C "$goroot" --strip-components 1
  fi
  export PATH="$goroot/bin:$PATH"
fi
./wireguard/build-wireguard-go.sh
cd nym-vpn-core
# line-tables-only, as releases ship: enough for named, inlined frames. Full debuginfo with fat LTO took rustc past 15 GB.
export CARGO_PROFILE_RELEASE_DEBUG=line-tables-only CARGO_PROFILE_RELEASE_STRIP=none CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO=off
export RUSTFLAGS="${RUSTFLAGS:-} -C force-frame-pointers=yes"
# Shared between builds: each ref is a fresh checkout, so its own crates rebuild, but dependencies built with the same
# toolchain are reused. Cleared when the disk runs low, since every toolchain leaves its own artifacts.
export CARGO_TARGET_DIR="${NYM_PERF_TARGET_DIR:-$HOME/.cache/nym-perf-target}"
mkdir -p "$CARGO_TARGET_DIR"
if (( $(df --output=avail -k "$CARGO_TARGET_DIR" | tail -1) < 20 * 1024 * 1024 )); then
  echo "under 20 GB free: clearing $CARGO_TARGET_DIR"
  rm -rf "${CARGO_TARGET_DIR:?}"/*
fi
cargo build --release --locked -p nym-vpnd -p nym-vpnc

mkdir -p "$bin_dir"
cp "$CARGO_TARGET_DIR/release/nym-vpnd" "$CARGO_TARGET_DIR/release/nym-vpnc" "$bin_dir/"
git -C "$work/src" rev-parse HEAD > "$bin_dir/COMMIT"
echo "$plant" > "$bin_dir/PLANT"
