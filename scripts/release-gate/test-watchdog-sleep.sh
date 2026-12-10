#!/usr/bin/env bash
# The gates' wall-clock watchdogs are `( sleep N; ... ) &` subshells killed with `kill $wd_pid`.
# Killing only the subshell orphans its sleep, which then lingers for up to the full cap and pins
# the run directory. No VM needed.
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=lib.sh
. "$HERE/lib.sh"

PASS=0; FAIL=0
assert() {
  if [ "$2" = 1 ]; then echo "PASS: $1"; PASS=$((PASS + 1)); else echo "FAIL: $1"; FAIL=$((FAIL + 1)); fi
}

# A duration unique to this run so pgrep never matches another process's sleep.
SECS="$((900000 + $$ % 90000))"
OUT="$(mktemp)"
count_sleeps() { pgrep -f "^sleep $SECS\$" | wc -l | tr -d ' '; }
cleanup() { pkill -f "^sleep $SECS\$" 2>/dev/null; rm -f "$OUT"; return 0; }
trap cleanup EXIT

( rg_watchdog_sleep "$SECS"; echo fired >/dev/null ) & wd=$!
sleep 1
assert "watchdog is sleeping before it is killed" "$([ "$(count_sleeps)" = 1 ] && echo 1 || echo 0)"
kill "$wd"; wait "$wd" 2>/dev/null
sleep 0.5
assert "killing the watchdog subshell leaves no orphaned sleep (a leaked sleep outlives the run and pins its worktree)" \
  "$([ "$(count_sleeps)" = 0 ] && echo 1 || echo 0)"

( rg_watchdog_sleep 1; echo done ) >"$OUT" & wd=$!
wait "$wd"
assert "watchdog still runs its body after the sleep elapses" "$(grep -q done "$OUT" && echo 1 || echo 0)"

raw="$(grep -nE '\( *sleep ' "$HERE/burst-gate.sh" "$HERE/upgrade-gate.sh" || true)"
assert "gates use rg_watchdog_sleep, not a bare sleep in a killable subshell: $raw" "$([ -z "$raw" ] && echo 1 || echo 0)"

# bash -> bash -> sleep: three levels with no exec shortcut, and a trailing space on the input
# like `jobs -p | tr '\n' ' '` gives. A tree walk that mis-splits its pid list stops at the
# second level and orphans the sleep (stock macOS bash 3.2 does not exec the last command of a
# subshell, so the gates have this shape there; bash 5 on Linux CI collapses a level).
DEEP="$(mktemp)"
bash -c 'bash -c "sleep '"$SECS"' & echo \$! > '"$DEEP"'; wait; :"; :' & tree=$!
for _ in $(seq 1 40); do [ -s "$DEEP" ] && break; sleep 0.1; done
rg_kill_tree "$tree "; wait "$tree" 2>/dev/null
sleep 0.5
assert "rg_kill_tree reaches a grandchild two levels below the pid (else a limactl start survives a TERMed gate and holds the VM)" \
  "$([ "$(count_sleeps)" = 0 ] && echo 1 || echo 0)"
rm -f "$DEEP"

echo "pass=$PASS fail=$FAIL"
[ "$FAIL" = 0 ]
