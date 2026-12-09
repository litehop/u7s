#!/usr/bin/env bash
# [Feature:HPA] specs need lower ginkgo parallelism and longer namespace/suite
# caps than the generic defaults in 06-run-sonobuoy.sh. At --procs=16 the
# resource-consumer pods exceed an 8-vCPU node's CPU and never schedule; the
# 10/15 min namespace watchdog kills [Slow] specs that legitimately wait up to
# 15 min per scaling stage. Tests the REAL functions extracted from the script.
set -euo pipefail

SCRIPT="$(dirname "${BASH_SOURCE[0]}")/06-run-sonobuoy.sh"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

PASS=0
FAIL=0
assert() {
  if [ "$2" = "1" ]; then echo "PASS: $1"; PASS=$(( PASS + 1 )); else echo "FAIL: $1"; FAIL=$(( FAIL + 1 )); fi
}
eq() { [ "$1" = "$2" ] && echo 1 || echo 0; }

for fn in is_hpa_focus default_procs watchdog_thresholds suite_timeout_seconds; do
  sed -n "/^${fn}() {/,/^}/p" "$SCRIPT" >> "$TMP/funcs.sh"
done
# shellcheck disable=SC1091
source "$TMP/funcs.sh"

HPA='\[Feature:HPA\]'
assert "HPA focus defaults to 4 procs so consumer pods fit the node's CPU" \
  "$(eq "$(default_procs "$HPA")" 4)"
assert "non-HPA focus keeps the 16-proc default" \
  "$(eq "$(default_procs 'ConfigMap')/$(default_procs '')" "16/16")"
assert "HPA focus raises the namespace watchdog above the 15 min scale-wait timeout" \
  "$(eq "$(watchdog_thresholds "$HPA")" "2700 3600")"
assert "non-HPA focus keeps the 10/15 min watchdog" \
  "$(eq "$(watchdog_thresholds 'ConfigMap')" "600 900")"
assert "HPA focus gets a suite cap long enough for ~8 rounds of 15 min specs" \
  "$(eq "$(suite_timeout_seconds "$HPA")" 10800)"
assert "non-HPA suite cap is unchanged" \
  "$(eq "$(suite_timeout_seconds 'ConfigMap')" 3600)"

echo ""
echo "Results: ${PASS} passed, ${FAIL} failed"
[ "$FAIL" -eq 0 ]
