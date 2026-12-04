#!/usr/bin/env bash
# Builds an aarch64 release tarball from the current checkout, in the same flat layout
# as scripts/build-release-tarball.sh (which is x86_64 only), for the Lima arm64 gate VM.
# Also copies install.sh unmodified: the tarball is unsigned, so callers install it with
# --tarball <path> (a file:// URL is always signature-verified).
#
# Usage: build-arm64-tarball.sh <out-dir>
# Requires: cargo-zigbuild + zig, rustup target aarch64-unknown-linux-gnu, curl, shasum, cosign.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT="${1:?usage: $0 <out-dir>}"
TARGET="aarch64-unknown-linux-gnu"
K8S_VERSION="$(grep -m1 '^K8S_VERSION=' "$ROOT_DIR/scripts/build-release-tarball.sh" | cut -d'"' -f2)"
CACHE="${U7S_GATE_CACHE:-$HOME/.cache/u7s/release-gate}/k8s-$K8S_VERSION-arm64"
# shellcheck source=../lib/release-fetch.sh
. "$ROOT_DIR/scripts/lib/release-fetch.sh"
TARBALL_NAME="u7s-gate-$TARGET.tar.gz"

mkdir -p "$OUT" "$CACHE"
STAGE="$(mktemp -d)/u7s-gate-$TARGET"
trap 'rm -rf "$(dirname "$STAGE")"' EXIT
mkdir -p "$STAGE/manifests"

echo "==> cargo zigbuild u7s-apiserver + u7s-scheduler + u7s-kcm ($TARGET)" >&2
cargo zigbuild --release --target "$TARGET.2.35" --manifest-path "$ROOT_DIR/Cargo.toml" \
  -p u7s-apiserver -p u7s-scheduler -p u7s-kcm >&2
cp "$ROOT_DIR/target/$TARGET/release/u7s-apiserver" "$ROOT_DIR/target/$TARGET/release/u7s-scheduler" "$STAGE/"
cp "$ROOT_DIR/target/$TARGET/release/u7s-kcm" "$OUT/u7s-kcm"

for bin in kubelet kube-controller-manager; do
  if [ ! -x "$CACHE/$bin" ]; then
    url="https://dl.k8s.io/release/v${K8S_VERSION}/bin/linux/arm64/${bin}"
    echo "==> fetching $url" >&2
    curl -fL --retry 3 -o "$CACHE/$bin.tmp" "$url"
    expected="$(curl -fsSL --retry 3 "${url}.sha256")"
    actual="$(shasum -a 256 "$CACHE/$bin.tmp" | cut -d' ' -f1)"
    [ "$expected" = "$actual" ] || { echo "error: sha256 mismatch for $bin" >&2; exit 1; }
    chmod +x "$CACHE/$bin.tmp"
    mv "$CACHE/$bin.tmp" "$CACHE/$bin"
  fi
  cp "$CACHE/$bin" "$STAGE/"
done

command -v cosign >/dev/null 2>&1 || { echo "error: cosign not found on PATH -- it verifies kubectl" >&2; exit 1; }
echo "==> fetching kubectl v$K8S_VERSION (sha256 + cosign, verified on every build)" >&2
fetch_k8s_binary "$STAGE" arm64 kubectl

echo "==> fetching CNI plugins v$CNI_PLUGINS_VERSION (pinned sha256)" >&2
fetch_cni_plugins_for_arch "$STAGE/cni-plugins" arm64

install -m 0755 "$ROOT_DIR/scripts/u7s-ca-refresh.sh" "$STAGE/u7s-ca-refresh"
cp "$ROOT_DIR/THIRD_PARTY_LICENSES.md" "$STAGE/"
cp "$ROOT_DIR"/manifests/*.yaml "$STAGE/manifests/"

tar -czf "$OUT/$TARBALL_NAME" -C "$(dirname "$STAGE")" "$(basename "$STAGE")"
echo "$(shasum -a 256 "$OUT/$TARBALL_NAME" | cut -d' ' -f1)  $TARBALL_NAME" > "$OUT/$TARBALL_NAME.sha256"

cp "$ROOT_DIR/scripts/install.sh" "$OUT/install.sh"
chmod +x "$OUT/install.sh"
echo "==> wrote $OUT/$TARBALL_NAME (+ .sha256, install.sh, u7s-kcm)" >&2
