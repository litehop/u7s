#!/usr/bin/env bash
# Guard: every `pkill -f` / `pgrep -f` (and any `killall`) under scripts/ must
# build its pattern with workdir_kill_pattern (scripts/_kill-pattern.sh), or be
# an explicitly allowlisted fixed-name / test-only site. A hand-rolled
# `pkill -f "...${WORKDIR}"` is an unanchored substring match: it also kills
# another live stack whose workdir merely contains this one (suffix/prefix
# collision, or a '.' in the path acting as a wildcard), tearing down a peer
# worker's cluster. Each new raw site re-introduced the bug; this makes the next
# one fail CI instead.
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"

PASS=0
FAIL=0
assert_true() {
  local label="$1"
  shift
  if "$@"; then echo "PASS: $label"; PASS=$(( PASS + 1 )); else echo "FAIL: $label"; FAIL=$(( FAIL + 1 )); fi
}

# "<path relative to scripts/>::<ERE matched against the offending line>::why".
# Matching an entry exempts that line only; a new raw line in the same file
# still fails unless it also matches.
ALLOW=(
  'conformance/reset.sh::pgrep -f "\$pattern"::pattern is workdir_kill_pattern output (assigned on the previous line)'
  '_kill-pattern.sh::pgrep -f "\$pattern"::pattern is workdir_kill_pattern output (assigned on the previous line)'
  'worktree-hygiene.sh::pgrep -f "\$pattern"::pattern is the literal target another wait loop was written against; matched only to prove a target is alive'
  'worktree-hygiene.sh::pgrep -f -- "\$pattern"::pattern is the literal target another wait loop was written against; matched only to prove a target is alive'
  'worktree-hygiene.sh::^[[:space:]]*ps -u .*\| grep -E "\(while\|until\) \.\*pgrep -f"::text search over ps output for wait loops; no pgrep issued'
  'worktree-hygiene.sh::^[[:space:]]*if \[\[ "\$before" =~ \$lead_re \]\] && \[\[ "\$rest" == \*"pgrep -f"\*::substring test over a ps command line; no pgrep issued'
  'worktree-hygiene.sh::local re=.*pgrep -f::regex over a wait loop command line; no pgrep issued'
  'conformance/reset.sh::sudo pkill -f (kubelet|kube-controller-manager|.u7s-kcm-rus\[t\].|sonobuoy)::fixed process names inside the guest VM, no path'
  'conformance/reset.sh::pkill -f .\[(k|s|u)\]::fixed bracketed process names inside the guest VM, no path'
  'conformance/lima-unrig.sh::pkill -f "\[(k|u)\]::fixed bracketed process names inside the guest VM, no host workdir path'
  'conformance/test-lima-unrig-logic.sh::pkill -f::asserts on lima-unrig.sh'"'"'s guest-VM pkill text via a fake limactl; issues no pkill of its own'
  'conformance/04-start-kcm.sh::kube-controller-manager-\[0-9\]::fixed binary-name pattern inside the guest VM, no path'
  'conformance/test-host-only-kill-scope-logic.sh::pkill -f "\$(APISERVER|KONNECTIVITY)_PATTERN"::pattern variables are workdir_kill_pattern output'
  'conformance/test-kcm-supervisor-logic.sh::FAKE_PATTERN::pattern is the test'"'"'s own sleeper binary path, no workdir'
  'conformance/test-kcm-supervisor-logic.sh::pgrep -f "\$pattern"::helper over the test'"'"'s own fixed sleeper patterns'
  'test-restart-kill-scope-logic.sh::.::asserts on and extracts the real scripts'"'"' lines; issues no pkill of its own pattern'
  'test-worktree-hygiene-logic.sh::.::asserts on dry-run output text; issues no real pkill'
  'test-kill-sites-logic.sh::.::extracts and drives the real scripts'"'"' lines against its own sleepers'
  'release-gate/burst-gate.sh::pkill -KILL -f "\$RG_VM_KILL_PATTERN"::runs inside the gate'"'"'s dedicated VM against a line-anchored fixed /var/tmp/rg/*.sh pattern, no host workdir'
  'release-gate/upgrade-gate.sh::pkill -KILL -f "\$RG_VM_KILL_PATTERN"::runs inside the gate'"'"'s dedicated VM against a line-anchored fixed /var/tmp/rg/*.sh pattern, no host workdir'
  'release-gate/test-burst-gate-logic.sh::for cmd in .bash -c sudo pkill::fixture command strings fed to the kill pattern regex; no pkill is run'
  'release-gate/test-watchdog-sleep.sh::sleep \$SECS::pattern is the test'"'"'s own unique sleep duration, no workdir'
  'test-kill-pattern-guard-logic.sh::.::fixtures for this guard'
)

# flagged_lines <file>: non-comment commands (backslash continuations joined)
# that run pkill/pgrep with -f/--full, or any killall, unless the pattern
# argument is itself a workdir_kill_pattern call or a variable assigned from
# one earlier in the file. Prints "line_no:line" (first physical line).
flagged_lines() {
  local joined n line arg var wkp_vars=" "
  joined="$(sed -E "s/[[:space:]]+#.*$//" "$1" | awk '
    { if (sub(/\\$/, "")) { if (!start) start = NR; buf = buf $0; next }
      print (start ? start : NR) ":" buf $0; buf = ""; start = 0 }
    END { if (start) print start ":" buf }')"
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    n="${line%%:*}"; line="${line#*:}"
    [[ "$line" =~ ^[[:space:]]*# ]] && continue
    # A line that starts with echo/printf only prints text (e.g. a hint naming
    # pkill); it is not a kill, unless a ; && || | separator introduces a kill
    # command later on the line (text containing "; pkill" is flagged too).
    if [[ "$line" =~ ^[[:space:]]*(echo|printf)[[:space:]] ]] \
      && ! [[ "$line" =~ [\;\&\|][[:space:]]*(pkill|pgrep|killall)([^A-Za-z0-9_-]|$) ]]; then
      continue
    fi
    if [[ "$line" =~ ([A-Za-z_][A-Za-z0-9_]*)=\"?\$\(workdir_kill_pattern ]]; then
      wkp_vars+="${BASH_REMATCH[1]} "
    fi
    if [[ "$line" =~ (^|[^A-Za-z0-9_-])killall([^A-Za-z0-9_-]|$) ]]; then
      printf '%s:%s\n' "$n" "$line"; continue
    fi
    [[ "$line" =~ (^|[^A-Za-z0-9_-])(pkill|pgrep)[[:space:]]([^\|\;\&]*[[:space:]])?(-[A-Za-z0-9]*f|--full)([^A-Za-z0-9_-]|$)(.*)$ ]] || continue
    arg="${BASH_REMATCH[6]#"${BASH_REMATCH[6]%%[![:space:]]*}"}"
    if [[ "$arg" =~ ^\"?\$\(workdir_kill_pattern([^A-Za-z0-9_]|$) ]]; then continue; fi
    if [[ "$arg" =~ ^\"?\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?\"?([^A-Za-z0-9_]|$) ]]; then
      var="${BASH_REMATCH[1]}"
      [[ "$wkp_vars" == *" $var "* ]] && continue
    fi
    printf '%s:%s\n' "$n" "$line"
  done <<< "$joined"
}

# unallowed_lines <rel-path> <file>: flagged lines no ALLOW entry covers.
unallowed_lines() {
  local rel="$1" file="$2" line entry e_path e_re ok
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    ok=0
    for entry in "${ALLOW[@]}"; do
      e_path="${entry%%::*}"
      e_re="${entry#*::}"; e_re="${e_re%%::*}"
      [ "$e_path" = "$rel" ] || continue
      if [[ "${line#*:}" =~ $e_re ]]; then ok=1; break; fi
    done
    [ "$ok" = 1 ] || printf '%s:%s\n' "$rel" "$line"
  done < <(flagged_lines "$file")
}

# --- the real tree ---------------------------------------------------------
OFFENDERS=""
while IFS= read -r f; do
  rel="${f#"$DIR"/}"
  OFFENDERS+="$(unallowed_lines "$rel" "$f")"$'\n'
done < <(find "$DIR" -type f -name '*.sh' | sort)
if [ -n "${OFFENDERS//$'\n'/}" ]; then
  echo "unanchored pkill/pgrep -f sites (use workdir_kill_pattern from scripts/_kill-pattern.sh):" >&2
  printf '%s\n' "$OFFENDERS" | grep -v '^$' >&2
fi
assert_true "no pkill/pgrep -f under scripts/ builds a path pattern without workdir_kill_pattern" [ -z "${OFFENDERS//$'\n'/}" ]

# --- the guard itself must be able to fail ---------------------------------
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
cat > "$T/bad.sh" <<'EOF'
pkill -f "u7s-scheduler.*${WORKDIR}/kubeconfig" 2>/dev/null || true
if pgrep -f "konnectivity-server.*${WORKDIR}" >/dev/null; then :; fi
  pkill -9 -f "$WORKDIR"
killall u7s-apiserver
x=$(pgrep -f "limactl hostagent.*${ha_sock}")
EOF
cat > "$T/good.sh" <<'EOF'
# pkill -f "$WORKDIR" in a comment is not a kill
pkill -f "$(workdir_kill_pattern scheduler "$WORKDIR")" 2>/dev/null || true
pkill -9 -P "$pid"
pat="$(workdir_kill_pattern apiserver "$WORKDIR")"
pkill --full "$pat"
pkill \
  -f \
  "$(workdir_kill_pattern kcm "$WORKDIR")"
EOF
assert_true "guard flags every raw pkill/pgrep -f and killall line (5 of 5)" \
  [ "$(flagged_lines "$T/bad.sh" | wc -l | tr -d ' ')" = 5 ]
cat > "$T/long.sh" <<'EOF'
pkill --full "$WORKDIR"
EOF
assert_true "guard flags the long option --full, which is -f spelled out and kills the same peer stacks" \
  [ "$(flagged_lines "$T/long.sh" | wc -l | tr -d ' ')" = 1 ]
cat > "$T/cont.sh" <<'EOF'
pkill -9 \
  -f "u7s.*${WORKDIR}"
EOF
assert_true "guard flags a pkill whose -f sits on a backslash-continued line, reported at the first line" \
  [ "$(flagged_lines "$T/cont.sh")" = '1:pkill -9   -f "u7s.*${WORKDIR}"' ]
cat > "$T/subst.sh" <<'EOF'
pkill -f "$WORKDIR"; x=$(workdir_kill_pattern a "$WORKDIR")
pkill -f "u7s-$(workdir_kill_pattern a "$WORKDIR")-extra"
EOF
assert_true "a raw pattern is still flagged when workdir_kill_pattern merely appears elsewhere on the line" \
  [ "$(flagged_lines "$T/subst.sh" | wc -l | tr -d ' ')" = 2 ]
cat > "$T/squote.sh" <<'EOF'
pkill -f '$(workdir_kill_pattern scheduler "$WORKDIR")'
EOF
assert_true "a single-quoted \$(workdir_kill_pattern ...) is flagged: pkill would get the literal unexpanded text and match nothing, silently leaving the peer-safe kill a no-op" \
  [ "$(flagged_lines "$T/squote.sh" | wc -l | tr -d ' ')" = 1 ]
cat > "$T/echo.sh" <<'EOF'
echo "  pkill -TERM -f '$(workdir_kill_pattern apiserver "$(cd "$WORKDIR" && pwd)")'"
  printf 'pkill -f %s\n' "$WORKDIR"
EOF
assert_true "an echo/printf hint naming pkill -f is not flagged: it prints text, and flagging it forced a per-line allowlist entry" \
  [ -z "$(flagged_lines "$T/echo.sh")" ]
cat > "$T/echo-then-kill.sh" <<'EOF'
echo "stopping"
pkill -f "$WORKDIR"
EOF
assert_true "a real raw pkill right after an echo is still flagged" \
  [ "$(flagged_lines "$T/echo-then-kill.sh")" = '2:pkill -f "$WORKDIR"' ]
cat > "$T/echo-chain.sh" <<'EOF'
echo x; pkill -f "$WORKDIR"
echo x && pkill --full "$WORKDIR"
printf x | pgrep -f "$WORKDIR"
EOF
assert_true "a real kill chained after an echo/printf on one line is still flagged (3 of 3), else the echo skip hides raw kills from the guard" \
  [ "$(flagged_lines "$T/echo-chain.sh" | wc -l | tr -d ' ')" = 3 ]
assert_true "run-all.sh passes the guard with no allowlist entry" \
  [ -z "$(unallowed_lines "conformance/run-all.sh" "$DIR/conformance/run-all.sh")" ]
sed -E 's/\$\(workdir_kill_pattern [a-z-]+ "\$WORKDIR_ABS"\)/$WORKDIR_ABS/' "$DIR/conformance/run-all.sh" > "$T/run-all-raw.sh"
assert_true "run-all.sh's real pkill lines stay guarded: made raw they are flagged (the echo skip must not blind the guard to them)" \
  [ "$(flagged_lines "$T/run-all-raw.sh" | wc -l | tr -d ' ')" -ge 2 ]
assert_true "guard accepts workdir_kill_pattern lines, comments and pkill -P" \
  [ -z "$(flagged_lines "$T/good.sh")" ]
assert_true "an un-allowlisted file with a raw line is reported" \
  [ -n "$(unallowed_lines "conformance/new-script.sh" "$T/bad.sh")" ]
assert_true "an allowlist entry for one file does not cover another file" \
  [ -n "$(unallowed_lines "conformance/reset.sh" "$T/bad.sh")" ]

echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
