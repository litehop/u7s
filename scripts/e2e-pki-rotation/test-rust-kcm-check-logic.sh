#!/usr/bin/env bash
# Logic test for rust-kcm-check.sh with a stubbed limactl/kubectl. The check exists to prove a
# rotation reached u7s-kcm; each scenario below is a way it used to pass without proving that.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=scripts/e2e-pki-rotation/leaf-rotation.sh
source "$HERE/leaf-rotation.sh"
# shellcheck source=scripts/e2e-pki-rotation/rust-kcm-check.sh
source "$HERE/rust-kcm-check.sh"
POLL_INTERVAL=0.1
RKCM_RELOAD_WAIT=1

PASS=0; FAIL=0
check() {
  local label="$1"; shift
  if "$@"; then echo "PASS: $label"; PASS=$((PASS + 1)); else echo "FAIL: $label"; FAIL=$((FAIL + 1)); fi
}

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

VM=stub-vm; NAME=t
PIDS_FILE="$TMP/pids"; LOG_FILE="$TMP/log"
limactl() {
  case "$*" in
    *pgrep*) cat "$PIDS_FILE" ;;
    *"cat /tmp/u7s-kcm.log"*) cat "$LOG_FILE" ;;
    *) return 1 ;;
  esac
}
k() { return 0; }
fail() { echo "FAIL: $*"; exit 1; }

RELOAD='INFO politeia: TLS material changed on disk generation=1'
set_state() { printf '%s' "$1" >"$PIDS_FILE"; printf '%s\n' "$2" >"$LOG_FILE"; }

# run_scenario <expect-fail-pattern|-> <rust-kcm 0|1> <pids-at-snapshot> <pids-at-check> <log-at-snapshot> <log-at-check>
# Returns 0 when the outcome matches the expectation (a failure containing the pattern, or a clean pass for "-").
run_scenario() {
  local want="$1" rk="$2" out rc=0
  out="$(
    set_state "$3" "$5"
    if [ "$rk" = 1 ]; then RUST_KCM=1; else unset RUST_KCM; fi
    unset RKCM_PID
    rust_kcm_snapshot
    echo "snapshot-passed"
    set_state "$4" "$6"
    rust_kcm_check "rotation"
  )" || rc=$?
  if [ "$want" = - ]; then
    [ "$rc" -eq 0 ] || { echo "$out" >&2; return 1; }
  else
    [ "$rc" -ne 0 ] && grep -qF -- "$want" <<<"$out" || { echo "expected failure containing '$want', rc=$rc: $out" >&2; return 1; }
    if [ "${7:-}" = snapshot ] && grep -qF snapshot-passed <<<"$out"; then
      echo "expected the snapshot itself to fail, but it passed: $out" >&2; return 1
    fi
  fi
}

skipped_snapshot_fails() {
  local out
  out="$(RUST_KCM=1; unset RKCM_PID; rust_kcm_check x)" && return 1
  grep -qF "nothing was checked" <<<"$out"
}

check "a rotation that reloaded TLS material in the one u7s-kcm passes, so a healthy run is not failed" \
  run_scenario - 1 "100" "100" "INFO up" "INFO up
$RELOAD"
check "without --rust-kcm and no u7s-kcm the check is a no-op, so plain rotation runs are unaffected" \
  run_scenario - 0 "" "" "" ""
check "--rust-kcm with no u7s-kcm at snapshot fails, or a crashed u7s-kcm would turn the check into a silent no-op" \
  run_scenario "no u7s-kcm-rust process" 1 "" "" "" "" snapshot
check "--rust-kcm with a skipped snapshot fails at check time, so a no-op cannot report PASS" \
  skipped_snapshot_fails
check "a u7s-kcm restarted during the rotation (pid changed) fails, since a restart reloads certs trivially and proves nothing about pooled connections" \
  run_scenario "restarted, replaced or duplicated" 1 "100" "200" "INFO up" "INFO up
$RELOAD"
check "two u7s-kcm processes fail at snapshot, so the check never silently watches only the first" \
  run_scenario "more than one u7s-kcm-rust" 1 $'100\n101' $'100\n101' "INFO up" "INFO up" snapshot
check "a clean error count with no new reload line fails, so an empty or reworded log cannot pass the check" \
  run_scenario "logged no 'TLS material changed on disk generation=' line" 1 "100" "100" "INFO up
$RELOAD" "INFO up
$RELOAD"
check "a reload line already present before the rotation does not count, only growth does" \
  run_scenario "logged no" 1 "100" "100" "$RELOAD" "$RELOAD"
check "new 'connection closed' ERROR lines fail, the likely symptom of a stale pooled connection" \
  run_scenario "new TLS/connection errors" 1 "100" "100" "INFO up" "INFO up
$RELOAD
ERROR watch: connection closed before message completed"
check "new broken pipe WARN lines fail" \
  run_scenario "new TLS/connection errors" 1 "100" "100" "INFO up" "INFO up
$RELOAD
WARN write: Broken pipe (os error 32)"
check "new unexpected EOF ERROR lines fail" \
  run_scenario "new TLS/connection errors" 1 "100" "100" "INFO up" "INFO up
$RELOAD
ERROR request: unexpected EOF"
check "new ': EOF' ERROR lines fail, the bare form a dropped connection logs" \
  run_scenario "new TLS/connection errors" 1 "100" "100" "INFO up" "INFO up
$RELOAD
ERROR request failed: EOF"
check "an ERROR line merely containing 'thereof' is not a connection error, so unrelated text cannot fail a healthy rotation" \
  run_scenario - 1 "100" "100" "INFO up" "INFO up
$RELOAD
ERROR reconcile: invalid spec or part thereof"
check "pre-existing TLS errors in the log are not blamed on the rotation" \
  run_scenario - 1 "100" "100" "ERROR old tls failure" "ERROR old tls failure
$RELOAD"

echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
