#!/usr/bin/env bash
# Cross-build u7s-kcm (release, aarch64 Linux, as the lima VMs run) for run-all.sh --rust-kcm.
# Prints the binary path on stdout; build output goes to stderr.
#
# Needs cargo-zigbuild + zig and `rustup target add aarch64-unknown-linux-gnu`.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
TARGET="aarch64-unknown-linux-gnu"

TARGET_DIR_ARGS=()
if [[ -n "${U7S_TARGET_DIR:-}" ]]; then
  TARGET_DIR_ARGS=(--target-dir "$U7S_TARGET_DIR")
fi

cargo zigbuild --release --target "$TARGET.2.35" -p u7s-kcm --manifest-path "$REPO/Cargo.toml" "${TARGET_DIR_ARGS[@]+"${TARGET_DIR_ARGS[@]}"}" >&2
echo "${U7S_TARGET_DIR:-$REPO/target}/$TARGET/release/u7s-kcm"
