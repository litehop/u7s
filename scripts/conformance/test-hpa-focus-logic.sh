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

for fn in is_hpa_focus hpa_split pass_list default_procs watchdog_thresholds suite_timeout_seconds build_filter_args; do
  sed -n "/^${fn}() {/,/^}/p" "$SCRIPT" >> "$TMP/funcs.sh"
done
grep '^HPA_HEAVY_SPECS=' "$SCRIPT" >> "$TMP/funcs.sh"
# shellcheck disable=SC1091
source "$TMP/funcs.sh"

HPA='\[Feature:HPA\]'
assert "heavy pass runs at 2 procs: the 5- and 7-pod specs peak at 12 of the node's 14 consumer-pod slots, so they can never over-commit it" \
  "$(eq "$(default_procs "$HPA" heavy)" 2)"
assert "the rest of an HPA focus stays at 3 procs: 4 procs left three 1->3->5 specs with 'only N pods started' on the 14-slot node" \
  "$(eq "$(default_procs "$HPA" parallel)" 3)"
assert "--unsafe-focus cannot skip specs, so it keeps the single 3-proc pass that fits the node" \
  "$(eq "$(default_procs "$HPA" parallel 1)/$(pass_list "$HPA" 1)" "3/disruptive parallel")"
assert "HPA focus runs a heavy pass between disruptive and parallel (run-all.sh reads the LAST pass's results)" \
  "$(eq "$(pass_list "$HPA" 0)" "disruptive heavy parallel")"
assert "non-HPA focus never gets a heavy pass" \
  "$(eq "$(pass_list 'ConfigMap' 0)/$(pass_list '' 0)" "disruptive parallel/disruptive parallel")"
assert "non-HPA focus keeps the 16-proc default" \
  "$(eq "$(default_procs 'ConfigMap' parallel)/$(default_procs '' parallel)" "16/16")"
assert "mixed focus keeps generic procs/watchdog so non-HPA specs are not slowed to 3 procs or given a 35 min namespace life" \
  "$(eq "$(default_procs "ConfigMap|$HPA" parallel)/$(watchdog_thresholds "$HPA|ConfigMap")" "16/600 900")"
assert "repeated pure HPA alternatives still count as an HPA focus" \
  "$(eq "$(default_procs "($HPA|$HPA)" parallel)" 3)"

# The heavy regex must pick exactly the 5->3->1 specs and the 7-pod percentage
# spec, and the parallel pass must skip exactly that set: otherwise a spec runs
# twice or in neither pass.
matches() { printf '%s\n' "$2" | grep -Eq "$1" && echo 1 || echo 0; }
# HPA_HEAVY_SPECS is a ginkgo (RE2) regex; the bracket escapes behave the same in ERE.
S5='[sig-autoscaling] [Feature:HPA] Horizontal pod autoscaling (scale resource: CPU) ReplicaSet Should scale from 5 pods to 3 pods and then from 3 pods to 1 pod [Slow]'
S7='[sig-autoscaling] [Feature:HPA] Horizontal pod autoscaling (non-default behavior) with scale limited by percentage should scale down no more than given percentage of current Pods per minute'
S1='[sig-autoscaling] [Feature:HPA] Horizontal pod autoscaling (scale resource: CPU) ReplicaSet Should scale from 1 pod to 3 pods and then from 3 pods to 5 pods [Slow]'
SP='[sig-autoscaling] [Feature:HPA] Horizontal pod autoscaling (non-default behavior) with scale limited by number of Pods rate should scale down no more than given number of Pods per minute'
SX='[sig-apps] Something else should scale down no more than given percentage of current Pods per minute'
assert "heavy regex selects the 5-pod start spec and the 7-pod percentage spec" \
  "$(eq "$(matches "$HPA_HEAVY_SPECS" "$S5")$(matches "$HPA_HEAVY_SPECS" "$S7")" 11)"
assert "heavy regex leaves the 1->3->5 ramp, the by-number rate spec and non-HPA specs in the parallel pass" \
  "$(eq "$(matches "$HPA_HEAVY_SPECS" "$S1")$(matches "$HPA_HEAVY_SPECS" "$SP")$(matches "$HPA_HEAVY_SPECS" "$SX")" 000)"

filter_args() {
  (
    PASS="$1"; PROCS=4; HEAVY_SKIP="$2"
    FEATUREGATE_LABEL_FILTER='FeatureGate: isSubsetOf {A}'
    JSON_REPORT_PATH=/r.json; NODES=(n)
    build_filter_args 1
    printf '%s\n' "${FILTER_ARGS[@]}"
  )
}
case "$(filter_args parallel "$HPA_HEAVY_SPECS")" in
  *"--e2e-skip=\[Flaky\]|\[Disruptive\]|$HPA_HEAVY_SPECS"*) assert "parallel pass skips the heavy specs so they run once, in the heavy pass" 1 ;;
  *) assert "parallel pass skips the heavy specs so they run once, in the heavy pass" 0 ;;
esac
case "$(filter_args heavy "")" in
  *"--e2e-skip=\[Flaky\]|\[Disruptive\]"*) assert "heavy pass still skips [Flaky]/[Disruptive]" 1 ;;
  *) assert "heavy pass still skips [Flaky]/[Disruptive]" 0 ;;
esac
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
