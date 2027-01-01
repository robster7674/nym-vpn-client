#!/usr/bin/env bash
# Builds nym-vpnd and nym-vpnc at a git ref for profiling: release, with full symbols and frame pointers,
# optionally with a planted regression from plants/. Works for older refs too: the profile is set through
# environment overrides, not a Cargo profile the ref may not have.
#
#   build.sh <repo> <ref> <bin-dir> [plant]
set -euo pipefail

repo=$(realpath "$1") ref=$2 bin_dir=$(realpath -m "$3") plant=${4:-}
here=$(dirname "$(realpath "$0")")

# Finished binaries are kept under what determines them (commit, plant patch, this script and so its build settings,
# machine type) and reused: with fat LTO a build takes over half an hour whatever the target directory still holds.
commit=$(git -C "$repo" rev-parse --verify -q "$ref^{commit}") || { echo "unknown ref $ref" >&2; exit 2; }
patch=""
if [[ -n "$plant" ]]; then
  patch=$here/plants/$plant.patch
  [[ -f "$patch" ]] || { echo "no plants/$plant.patch" >&2; exit 2; }
fi
# The settings also cover what the caller's environment would change in the build.
settings=$({ cat "$(realpath "$0")" ${patch:+"$patch"}; env | sort | grep -E '^(RUSTFLAGS|RUSTC[A-Z_]*|CARGO_(PROFILE|BUILD|ENCODED)_[A-Z_]*)=' || true; } \
  | sha256sum | cut -c1-12)
cache=${NYM_PERF_BIN_CACHE:-$HOME/.cache/nym-perf-bin}
entry=$cache/$commit-${plant:-clean}-$settings-$(uname -m)
# Entries hold the binaries zstd-compressed: built for profiling, nym-vpnd alone is about 780 MB.
binaries=(nym-vpnd nym-vpnc)
# Entries unused for 30 days go, and so do interrupted copies; nothing else in the folder is touched.
prune() {
  [[ -d "$cache" ]] || return 0
  find "$cache" -mindepth 1 -maxdepth 1 -regextype posix-extended -regex '.*/([0-9a-f]{40}-[^/]*|\.tmp\.[^/]*)' -mtime +30 \
    -exec rm -rf {} + || true
}
restore() {
  mkdir -p "$bin_dir" || return 1
  for b in "${binaries[@]}"; do
    zstd -dqf "$entry/$b.zst" -o "$bin_dir/$b" && chmod +x "$bin_dir/$b" || return 1
  done
  cp "$entry/COMMIT" "$entry/PLANT" "$bin_dir/"
}
if [[ -f "$entry/nym-vpnd.zst" && -f "$entry/nym-vpnc.zst" && -f "$entry/COMMIT" && -f "$entry/PLANT" ]]; then
  if restore; then
    echo "reusing the build of ${commit:0:12} ${plant:-clean}"
    touch "$entry"  # entries are dropped by age since their last use
    prune
    exit 0
  fi
  echo "WARNING: the cached build of ${commit:0:12} ${plant:-clean} does not decompress: building again" >&2
  rm -rf "$entry"
fi

work=$(mktemp -d)
trap 'git -C "$repo" worktree remove --force "$work/src" 2>/dev/null || true; rm -rf "$work"' EXIT

git -C "$repo" worktree add --detach -q "$work/src" "$commit"
if [[ -n "$plant" ]]; then
  git -C "$work/src" apply --3way "$patch" \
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
    arch=$(uname -m); arch=${arch/x86_64/amd64}; arch=${arch/aarch64/arm64}
    # Checked against Go's published SHA-256, and extracted aside, so a cut-off download never looks like a toolchain.
    url=${NYM_PERF_GO_URL:-https://dl.google.com/go}/go$go_version.linux-$arch.tar.gz
    rm -rf "$goroot" "$goroot.tmp"
    mkdir -p "$goroot.tmp"
    curl -sSfL -o "$goroot.tmp.tar.gz" "$url"
    echo "$(curl -sSfL "$url.sha256")  $goroot.tmp.tar.gz" | sha256sum -c --quiet - \
      || { echo "go$go_version download does not match its checksum" >&2; rm -rf "$goroot.tmp" "$goroot.tmp.tar.gz"; exit 2; }
    tar -xzf "$goroot.tmp.tar.gz" -C "$goroot.tmp" --strip-components 1
    rm -f "$goroot.tmp.tar.gz"
    mv "$goroot.tmp" "$goroot"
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
echo "$commit" > "$bin_dir/COMMIT"
echo "$plant" > "$bin_dir/PLANT"

# Into the cache by rename, so an interrupted copy never looks like an entry. A full disk here costs the reuse, not
# the build.
tmp=""
{ mkdir -p "$cache" && tmp=$(mktemp -d "$cache/.tmp.XXXXXX") \
  && zstd -q -T0 "$bin_dir/nym-vpnd" -o "$tmp/nym-vpnd.zst" && zstd -q -T0 "$bin_dir/nym-vpnc" -o "$tmp/nym-vpnc.zst" \
  && cp "$bin_dir/COMMIT" "$bin_dir/PLANT" "$tmp/" && rm -rf "$entry" && mv "$tmp" "$entry"; } || { echo "WARNING: could not keep the build in $cache" >&2; rm -rf "${tmp:-/nonexistent}"; }
prune
