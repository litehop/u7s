#!/usr/bin/env bash
# Unit test for junit_spec_totals in _lib.sh.
#
# The run summary once printed "Ran: 497" for a run whose e2e.txt said
# "Ran 460 of 3206 Specs": the junit holds one testcase per suite-level node
# execution (Synchronized{Before,After}Suite once per ginkgo process, Report*
# nodes), and those were counted as ran specs. Baseline comparisons quote
# these numbers, so they must equal ginkgo's own count.
#
# Exits 0 on success, 1 on any assertion failure.
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=scripts/conformance/_lib.sh
source "$DIR/_lib.sh"

PASS=0
FAIL=0
assert() {
  local label="$1" ok="$2"
  if [ "$ok" = "1" ]; then
    echo "PASS: $label"
    PASS=$(( PASS + 1 ))
  else
    echo "FAIL: $label"
    FAIL=$(( FAIL + 1 ))
  fi
}

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# 2 real specs ran (1 passed, 1 failed), 1 skipped, plus 4 passed suite nodes
# (2 ginkgo procs). tests = 2 + 1 + 4 = 7.
cat > "$TMP/mixed.xml" <<'EOF'
<testsuites tests="7" disabled="1" errors="0" failures="1" time="1.0">
  <testsuite name="Kubernetes e2e suite" tests="7" disabled="0" skipped="1" errors="0" failures="1">
    <testcase name="[ReportBeforeSuite]" classname="Kubernetes e2e suite" status="passed" time="0.03"></testcase>
    <testcase name="[SynchronizedBeforeSuite]" classname="Kubernetes e2e suite" status="passed" time="0.03"></testcase>
    <testcase name="[sig-a] spec one" classname="Kubernetes e2e suite" status="passed" time="1"></testcase>
    <testcase name="[sig-b] spec two" classname="Kubernetes e2e suite" status="failed" time="1"></testcase>
    <testcase name="[sig-c] spec three" classname="Kubernetes e2e suite" status="skipped" time="0"></testcase>
    <testcase name="[SynchronizedAfterSuite]" classname="Kubernetes e2e suite" status="passed" time="0.0"></testcase>
    <testcase name="[ReportAfterSuite] Kubernetes e2e suite report" classname="Kubernetes e2e suite" status="passed" time="0.03"></testcase>
  </testsuite>
</testsuites>
EOF
assert "suite-level nodes are not counted as ran specs, so the summary equals e2e.txt's 'Ran N of M'" \
  "$([ "$(junit_spec_totals "$TMP/mixed.xml")" = "2 1" ] && echo 1 || echo 0)"

# A failed suite node is not a spec but must still fail the run.
cat > "$TMP/suitefail.xml" <<'EOF'
<testsuites tests="2" disabled="0" errors="0" failures="1" time="1.0">
  <testsuite name="Kubernetes e2e suite" tests="2" disabled="0" skipped="0" errors="0" failures="1">
    <testcase name="[SynchronizedBeforeSuite]" classname="Kubernetes e2e suite" status="failed" time="0.03"></testcase>
    <testcase name="[sig-a] spec one" classname="Kubernetes e2e suite" status="passed" time="1"></testcase>
  </testsuite>
</testsuites>
EOF
assert "a failed suite node still counts in failures so a broken BeforeSuite cannot read green" \
  "$([ "$(junit_spec_totals "$TMP/suitefail.xml")" = "2 1" ] && echo 1 || echo 0)"

# The printed run summary is what operators and workers read; a "Passed: 0" there
# for a run whose e2e.txt says "SUCCESS! -- 25 Passed" sends them chasing a failure
# that did not happen.
{
  echo '<testsuites tests="30" disabled="0" errors="0" failures="0" time="1.0">'
  echo '  <testsuite name="Kubernetes e2e suite" tests="30" disabled="0" skipped="3" errors="0" failures="0">'
  echo '    <testcase name="[SynchronizedBeforeSuite]" classname="Kubernetes e2e suite" status="passed" time="0.03"></testcase>'
  echo '    <testcase name="[SynchronizedAfterSuite]" classname="Kubernetes e2e suite" status="passed" time="0.03"></testcase>'
  for i in $(seq 1 25); do echo "    <testcase name=\"[sig-a] spec $i\" classname=\"Kubernetes e2e suite\" status=\"passed\" time=\"1\"></testcase>"; done
  for i in 1 2 3; do echo "    <testcase name=\"[sig-b] skipped $i\" classname=\"Kubernetes e2e suite\" status=\"skipped\" time=\"0\"></testcase>"; done
  echo '  </testsuite>'
  echo '</testsuites>'
} > "$TMP/passed25.xml"
echo "SUCCESS! -- 25 Passed | 0 Failed | 0 Pending | 3181 Skipped" > "$TMP/e2e.txt"
E2E_PASSED="$(sed -n 's/^SUCCESS! -- \([0-9]*\) Passed.*/\1/p' "$TMP/e2e.txt")"
SUMMARY="$(print_results_summary "$TMP/passed25.xml")"
assert "printed summary shows e2e.txt's passed count ($E2E_PASSED), not 0" \
  "$([ "$(printf '%s\n' "$SUMMARY" | sed -n 's/^  Passed: //p')" = "$E2E_PASSED" ] && echo 1 || echo 0)"

has_note() { case "$(print_results_summary "$1" "$2")" in *"selects no [Disruptive] spec"*) echo 1 ;; *) echo 0 ;; esac; }
# A direct --pass disruptive run whose focus selects nothing must say so: a bare "Passed: 0"
# reads as a result, and nothing ran.
{
  echo '<testsuites tests="2" disabled="0" errors="0" failures="0" time="1.0">'
  echo '  <testsuite name="Kubernetes e2e suite" tests="2" disabled="0" skipped="0" errors="0" failures="0">'
  echo '    <testcase name="[SynchronizedBeforeSuite]" classname="Kubernetes e2e suite" status="passed" time="0.03"></testcase>'
  echo '    <testcase name="[SynchronizedAfterSuite]" classname="Kubernetes e2e suite" status="passed" time="0.03"></testcase>'
  echo '  </testsuite>'
  echo '</testsuites>'
} > "$TMP/empty.xml"
assert "an empty disruptive pass says the focus selects no [Disruptive] spec" \
  "$(has_note "$TMP/empty.xml" disruptive)"
assert "an empty parallel pass carries no such note" \
  "$(has_note "$TMP/empty.xml" parallel | tr 01 10)"
assert "a disruptive pass that ran specs carries no note" \
  "$(has_note "$TMP/passed25.xml" disruptive | tr 01 10)"

# The script's final line is its exit computation; running it verbatim proves
# --no-unpack (which skips the junit branch) cannot exit 0 after a failed run.
SCRIPT_06="$(cd "$(dirname "$0")" && pwd)/06-run-sonobuoy.sh"
FINAL_LINE="$(tail -n 1 "$SCRIPT_06")"
exit_of() { ( SONOBUOY_EXIT="$1"; [ -n "${2:-}" ] && FAILURES="$2"; eval "$FINAL_LINE" ); }
rc=0; exit_of 2 || rc=$?
assert "sonobuoy infra failure exits non-zero even when the junit branch is skipped (--no-unpack)" \
  "$([ "$rc" = "2" ] && echo 1 || echo 0)"
rc=0; exit_of 0 || rc=$?
assert "clean run exits 0" "$([ "$rc" = "0" ] && echo 1 || echo 0)"
rc=0; exit_of 0 3 || rc=$?
assert "spec failures exit 10 so run-all.sh can tell them from infra failure" \
  "$([ "$rc" = "10" ] && echo 1 || echo 0)"

echo ""
echo "Results: ${PASS} passed, ${FAIL} failed"
if [ "$FAIL" -gt 0 ]; then
  exit 1
fi
