#!/usr/bin/env bash
# Unit test for scripts/vale-report.sh's exit-code contract.
#
# Runs the REAL script as a subprocess with a stub `vale` on PATH that emits
# canned JSON, so the test needs no Vale install and can fail in CI. The
# contract matters because CI runs the script advisory-only: if alerts ever
# made the default mode exit non-zero, every prose nit would block merges; if
# --strict stopped failing on deterministic u7s/ errors, the future gate would
# silently pass; if a Vale crash exited 0, a broken config would look clean.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT="$REPO/scripts/vale-report.sh"

PASS=0
FAIL=0
assert() {
  if [ "$2" = "1" ]; then
    echo "PASS: $1"
    PASS=$(( PASS + 1 ))
  else
    echo "FAIL: $1"
    FAIL=$(( FAIL + 1 ))
  fi
}

SANDBOX="$(mktemp -d)"
trap 'rm -rf "$SANDBOX"' EXIT
mkdir "$SANDBOX/bin"
cat > "$SANDBOX/bin/vale" <<'EOF'
#!/usr/bin/env bash
if [ "${1:-}" = "sync" ]; then exit 0; fi
cat "$STUB_JSON"
exit "${STUB_RC:-0}"
EOF
chmod +x "$SANDBOX/bin/vale"

alert() { # check severity
  printf '{"Check":"%s","Severity":"%s","Line":1,"Span":[1,2],"Message":"m","Match":"x"}' "$1" "$2"
}

# Exit code of the script against canned vale output $1 (JSON) and exit $2.
code() {
  printf '%s' "$1" > "$SANDBOX/out.json"
  set +e
  PATH="$SANDBOX/bin:$PATH" STUB_JSON="$SANDBOX/out.json" STUB_RC="$2" \
    "$SCRIPT" "${@:3}" >/dev/null 2>&1
  local rc=$?
  set -e
  echo "$rc"
}

U7S_ERR="{\"a.md\":[$(alert u7s.FindingsPath error)]}"
U7S_WARN="{\"a.md\":[$(alert u7s.Minimizing warning)]}"
OTHER_ERR="{\"a.md\":[$(alert ai-tells.EmDashUsage error)]}"

assert "clean output passes --strict" \
  "$([ "$(code '{}' 0 --strict)" = 0 ] && echo 1 || echo 0)"
assert "u7s error exits 0 without --strict (advisory must never block)" \
  "$([ "$(code "$U7S_ERR" 0)" = 0 ] && echo 1 || echo 0)"
assert "u7s error fails --strict (deleted-on-close findings file is a broken reference)" \
  "$([ "$(code "$U7S_ERR" 0 --strict)" = 1 ] && echo 1 || echo 0)"
assert "u7s warning does not fail --strict (only deterministic errors gate)" \
  "$([ "$(code "$U7S_WARN" 0 --strict)" = 0 ] && echo 1 || echo 0)"
assert "non-u7s error does not fail --strict (third-party rules are not deterministic)" \
  "$([ "$(code "$OTHER_ERR" 0 --strict)" = 0 ] && echo 1 || echo 0)"
assert "vale crash exits 2 (a broken config must not look clean)" \
  "$([ "$(code '' 1)" = 2 ] && echo 1 || echo 0)"

printf '%s' "$U7S_WARN" > "$SANDBOX/out.json"
OUT="$(PATH="$SANDBOX/bin:$PATH" STUB_JSON="$SANDBOX/out.json" "$SCRIPT" --github 2>&1)"
assert "report lists the u7s rule that fired" \
  "$(grep -q 'u7s.Minimizing' <<<"$OUT" && echo 1 || echo 0)"
assert "--github emits an annotation" \
  "$(grep -q '^::warning file=a.md,line=1' <<<"$OUT" && echo 1 || echo 0)"

# Sync retry: run a copy of the script in a sandbox repo with no synced styles
# so `vale sync` is always invoked, with a stub that fails the first N times.
mkdir -p "$SANDBOX/repo/scripts"
cp "$SCRIPT" "$SANDBOX/repo/scripts/vale-report.sh"
cat > "$SANDBOX/bin/vale-flaky" <<'EOF'
#!/usr/bin/env bash
if [ "${1:-}" = "sync" ]; then
  n=$(( $(cat "$SYNC_COUNT" 2>/dev/null || echo 0) + 1 ))
  echo "$n" > "$SYNC_COUNT"
  [ "$n" -gt "$SYNC_FAILS" ]
  exit $?
fi
echo '{}'
EOF
chmod +x "$SANDBOX/bin/vale-flaky"
mkdir "$SANDBOX/flaky"
cp "$SANDBOX/bin/vale-flaky" "$SANDBOX/flaky/vale"

sync_rc() { # failures-before-success
  rm -f "$SANDBOX/count"
  set +e
  PATH="$SANDBOX/flaky:$PATH" SYNC_COUNT="$SANDBOX/count" SYNC_FAILS="$1" VALE_SYNC_BACKOFF=0 \
    "$SANDBOX/repo/scripts/vale-report.sh" >/dev/null 2>&1
  local rc=$?
  set -e
  echo "$rc"
}
assert "transient sync failures are retried (E100 download flakes must not fail the job)" \
  "$([ "$(sync_rc 2)" = 0 ] && echo 1 || echo 0)"
assert "persistent sync failure still exits 2 (a real outage must stay loud)" \
  "$([ "$(sync_rc 99)" = 2 ] && echo 1 || echo 0)"

mkdir "$SANDBOX/hung"
cat > "$SANDBOX/hung/vale" <<'EOF'
#!/usr/bin/env bash
[ "${1:-}" = "sync" ] && exec sleep 60
echo '{}'
EOF
chmod +x "$SANDBOX/hung/vale"
start=$SECONDS
set +e
PATH="$SANDBOX/hung:$PATH" VALE_SYNC_TIMEOUT=1 VALE_SYNC_BACKOFF=0 \
  "$SANDBOX/repo/scripts/vale-report.sh" >/dev/null 2>&1
hung_rc=$?
set -e
assert "a hung vale sync is killed per attempt and exits 2 (a stalled download must not hang CI)" \
  "$([ "$hung_rc" = 2 ] && [ $(( SECONDS - start )) -lt 30 ] && echo 1 || echo 0)"

echo ""
echo "Results: ${PASS} passed, ${FAIL} failed"
[ "$FAIL" -eq 0 ]
