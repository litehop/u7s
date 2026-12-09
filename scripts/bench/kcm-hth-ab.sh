#!/usr/bin/env bash
# Rust-vs-Go KCM head-to-head on one Lima VM: R (the Go KCM as install.sh ships it, "G") and H (the
# ported controllers in u7s-kcm, the rest in the Go KCM, "RS") interleaved R,H,R,H,... Each run starts
# from a fresh install (install-teardown.sh, then install-bringup.sh with one tarball built from this
# checkout) and runs kcm-hth-run.sh. A run whose hth.json already exists under <workdir>/kcm-hth-ab is
# skipped, so an interrupted sweep resumes.
#
# Writes docs/benchmarks/<date>-<sha8>-lima-kcm-headtohead/{run-<i>-<mode>/,summary.json}; never
# overwrites an existing directory. A Lima artefact is non-authoritative.
#
# Usage: scripts/bench/kcm-hth-ab.sh --vm <name> --port <N> --kubelet-port <N> [--workdir <dir>]
#          [--runs <per mode, default 3>] [--settle <secs>] [--out-root <dir>]
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
VM=""; PORT=""; KUBELET_PORT=""; WORKDIR="$PWD/temp/u7s"; RUNS=3; SETTLE=60; OUT_ROOT="$ROOT/docs/benchmarks"
while [ $# -gt 0 ]; do
  case "$1" in
    --vm) VM="$2"; shift 2 ;;
    --port) PORT="$2"; shift 2 ;;
    --kubelet-port) KUBELET_PORT="$2"; shift 2 ;;
    --workdir) WORKDIR="$2"; shift 2 ;;
    --runs) RUNS="$2"; shift 2 ;;
    --settle) SETTLE="$2"; shift 2 ;;
    --out-root) OUT_ROOT="$2"; shift 2 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
[ -n "$VM" ] && [ -n "$PORT" ] && [ -n "$KUBELET_PORT" ] \
  || { echo "usage: $0 --vm <name> --port <N> --kubelet-port <N>" >&2; exit 2; }

# shellcheck source=scripts/bench/kcm-hth-lib.sh
. "$HERE/kcm-hth-lib.sh"
# shellcheck source=scripts/conformance/kcm-mode.sh
. "$ROOT/scripts/conformance/kcm-mode.sh"

sha="$(git -C "$ROOT" rev-parse HEAD)"
DIR="$OUT_ROOT/$(date -u +%Y-%m-%d)-${sha:0:8}-lima-kcm-headtohead"
[ ! -e "$DIR" ] || { echo "$DIR already exists; refusing to overwrite (remove it deliberately to rerun)" >&2; exit 1; }
RAW="$WORKDIR/kcm-hth-ab"
mkdir -p "$RAW"

ARTIFACTS="$WORKDIR/install-artifacts"
bash "$ROOT/scripts/release-gate/build-arm64-tarball.sh" "$ARTIFACTS"

kcm_mode_revert_on_exit "$VM"
for i in $(seq 1 "$RUNS"); do
  for mode in R H; do
    [ ! -f "$RAW/run-$i-$mode/hth.json" ] || { echo "==== run $i/$RUNS mode $mode: already done ===="; continue; }
    echo "==== run $i/$RUNS mode $mode ===="
    rm -rf "$RAW/run-$i-$mode"
    bash "$ROOT/scripts/conformance/install-teardown.sh" --vm "$VM" --workdir "$WORKDIR"
    bash "$ROOT/scripts/conformance/install-bringup.sh" --vm "$VM" --port "$PORT" --kubelet-port "$KUBELET_PORT" \
      --workdir "$WORKDIR" --tarball "$ARTIFACTS/u7s-gate-aarch64-unknown-linux-gnu.tar.gz"
    bash "$HERE/kcm-hth-run.sh" --vm "$VM" --mode "$mode" --workdir "$WORKDIR" --settle "$SETTLE" \
      --out "$RAW/run-$i-$mode" --rust-kcm-binary "$ARTIFACTS/u7s-kcm"
  done
done

mkdir -p "$DIR"
for r in "$RAW"/run-*; do
  mkdir -p "$DIR/$(basename "$r")"
  cp "$r/hth.json" "$r/run-meta.env" "$DIR/$(basename "$r")/"
done
kcm_hth_aggregate "$DIR"/run-*/hth.json > "$DIR/summary.json"
kcm_hth_markdown < "$DIR/summary.json" > "$DIR/summary.md"
echo "artefact: $DIR (raw: $RAW)"
