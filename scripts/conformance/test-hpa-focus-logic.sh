#!/usr/bin/env bash
# [Feature:HPA] specs need lower ginkgo parallelism and a longer namespace
# watchdog than the generic defaults in 06-run-sonobuoy.sh. At --procs=16 the
# resource-consumer pods exceed an 8-vCPU node's CPU and never schedule; the
# 10/15 min watchdog kills the decision-stability specs (10 min stasis plus two
# scale stages). Tests the REAL functions extracted from the script.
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
assert "HPA focus defaults to 3 procs: 4 procs x 5 pods x 500m over-commits the 8-vCPU node and leaves pods Pending" \
  "$(eq "$(default_procs "$HPA")" 3)"
assert "non-HPA focus keeps the 16-proc default" \
  "$(eq "$(default_procs 'ConfigMap')/$(default_procs '')" "16/16")"
assert "mixed focus keeps generic procs/watchdog so non-HPA specs are not slowed to 3 procs or given a 35 min namespace life" \
  "$(eq "$(default_procs "ConfigMap|$HPA")/$(watchdog_thresholds "$HPA|ConfigMap")" "16/600 900")"
assert "repeated pure HPA alternatives still count as an HPA focus" \
  "$(eq "$(default_procs "($HPA|$HPA)")" 3)"
assert "HPA watchdog outlasts the 1491 s measured decision-stability spec but stays under 35 min" \
  "$(eq "$(watchdog_thresholds "$HPA")" "1800 2100")"
assert "non-HPA focus keeps the 10/15 min watchdog" \
  "$(eq "$(watchdog_thresholds 'ConfigMap')" "600 900")"
assert "HPA focus keeps the generic 3600 s suite cap (measured run 2966 s)" \
  "$(eq "$(suite_timeout_seconds "$HPA")" 3600)"
assert "non-HPA suite cap is unchanged" \
  "$(eq "$(suite_timeout_seconds 'ConfigMap')" 3600)"

echo ""
echo "Results: ${PASS} passed, ${FAIL} failed"
[ "$FAIL" -eq 0 ]
