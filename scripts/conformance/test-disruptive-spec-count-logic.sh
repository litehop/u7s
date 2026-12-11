#!/usr/bin/env bash
# Unit test for disruptive-spec-count.sh: it must select exactly what ginkgo's focus/skip/label
# filters would, because a wrong 0 silently drops the disruptive pass and its coverage.
#
# Exits 0 on success, 1 on any assertion failure.
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
PASS=0
FAIL=0
assert() {
  if [ "$2" = "1" ]; then echo "PASS: $1"; PASS=$(( PASS + 1 )); else echo "FAIL: $1"; FAIL=$(( FAIL + 1 )); fi
}

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
IMG=registry.k8s.io/conformance:v9.9.9
{
  echo "# [Disruptive] specs of $IMG: <text><TAB><gates>"
  printf '[sig-node] Alpha kubelet restart [Disruptive]\t\n'
  printf '[sig-node] Beta kubelet restart [Disruptive] [Flaky]\t\n'
  printf '[sig-node] Gamma gated [Disruptive]\tFeatureGate:Foo\n'
  printf '[sig-node] Delta gated [Disruptive]\tFeatureGate:VolumeAttributesClass\n'
} > "$TMP/list.txt"

count() {
  "$DIR/disruptive-spec-count.sh" --list "$TMP/list.txt" --image "$IMG" --focus "$1" --label-filter "$2" ${3:+--skip "$3"}
}
GATED='(FeatureGate: isSubsetOf {VolumeAttributesClass, SidecarContainers}) && Disruptive'

assert "focus regex picks matching specs only" "$([ "$(count 'Alpha|Beta' Disruptive)" = 2 ] && echo 1 || echo 0)"
assert "a focus matching no spec counts 0" "$([ "$(count 'Pods should get a host IP' Disruptive)" = 0 ] && echo 1 || echo 0)"
assert "the pass's skip regex removes [Flaky] specs" "$([ "$(count 'kubelet' Disruptive '\[Flaky\]')" = 1 ] && echo 1 || echo 0)"
assert "a spec behind a FeatureGate outside the allow-set is not selected" "$([ "$(count 'gated' "$GATED")" = 1 ] && echo 1 || echo 0)"
assert "without the allow-set (unsafe focus) every gated spec is selected" "$([ "$(count 'gated' Disruptive)" = 2 ] && echo 1 || echo 0)"

rc=0; "$DIR/disruptive-spec-count.sh" --list "$TMP/list.txt" --image registry.k8s.io/conformance:v1.0.0 --focus x --label-filter Disruptive >/dev/null 2>&1 || rc=$?
assert "a list generated for another image fails instead of answering from stale data" "$([ "$rc" -ne 0 ] && echo 1 || echo 0)"
rc=0; count x '!Disruptive' >/dev/null 2>&1 || rc=$?
assert "a label filter it cannot evaluate fails instead of guessing" "$([ "$rc" -ne 0 ] && echo 1 || echo 0)"

echo ""
echo "Results: ${PASS} passed, ${FAIL} failed"
[ "$FAIL" -eq 0 ]
