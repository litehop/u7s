#!/usr/bin/env bash
# Static kill-scope check for the script suite: every test that really executes run-all.sh,
# reset.sh or u7s-start.sh must (1) pass an explicit --workdir, because the default
# $PWD/temp/u7s is a parallel worker's live stack and these scripts kill by workdir, and
# (2) put a stub limactl first on PATH, because the real one reaches live VMs.
# The decoy guard (test-suite-does-not-kill-live-stacks-logic.sh) proves this dynamically but
# stubs limactl itself, so only this check catches a test regressing to the real limactl.
#
# Opt-outs, each with a mandatory reason, for invocations that exit before any kill path:
#   <invocation> ... # kill-scope-ok: <reason>     (same logical line, or the line above)
#   # limactl-unreachable: <reason>                (anywhere in the file)
# shellcheck disable=SC2016  # fixtures and regexes hold literal $ on purpose
set -uo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"

PASS=0
FAIL=0
assert_true() {
  local label="$1"
  shift
  if "$@"; then echo "PASS: $label"; PASS=$(( PASS + 1 )); else echo "FAIL: $label"; FAIL=$(( FAIL + 1 )); fi
}

# Prints "<file>:<line>: <message>" per violation.
check_file() {
  local f="$1" vars tok
  vars=$(grep -E '^[[:space:]]*[A-Za-z_0-9]+=.*(run-all|reset|u7s-start)\.sh[}"]*$' "$f" \
    | sed -E 's/^[[:space:]]*([A-Za-z_]+)=.*/\1/' | sort -u | paste -sd'|' -)
  tok='[^ "()]*/(run-all|reset|u7s-start)\.sh'
  [ -n "$vars" ] && tok="($tok|\\\$\\{?($vars)\\}?)"
  # Command position (line start, after ; & | ( ` ! or a keyword), optional VAR=val prefixes and
  # interpreter, then the script.
  local cmd_pos='(^|[;&|(`!]|then|do|if|else)[[:space:]]*'
  local env_pfx='([A-Za-z_0-9]+=("[^"]*"|[^ ]*)[[:space:]]+)*'
  local interp='((bash|sh|exec|env|"?\$\{?[A-Z_]*BASH\}?"?)[[:space:]]+)?'
  local invoke_re="${cmd_pos}${env_pfx}${interp}\"?${tok}\"?([[:space:]]|\$)"

  local hits
  hits=$(INVOKE_RE="$invoke_re" awk '
    BEGIN { re = ENVIRON["INVOKE_RE"] }
    /^[[:space:]]*#/ { prev = prev $0 "\n"; next }
    {
      cur = cur $0
      if ($0 ~ /\\$/) { sub(/\\$/, "", cur); if (!start) start = NR; next }
      if (!start) start = NR
      if (cur ~ re) {
        ok = (cur ~ /# kill-scope-ok: ?[^ ]/ || prev ~ /# kill-scope-ok: ?[^ ]/)
        print start "\t" ok "\t" cur
      }
      cur = ""; start = 0; prev = ""
    }' "$f")
  [ -n "$hits" ] || return 0

  local line ok text
  while IFS=$'\t' read -r line ok text; do
    [ "$ok" = 1 ] && continue
    if ! grep -qE -- '--workdir[ =]+"?[^ ]' <<<"$text" || grep -qE -- '--workdir[ =]+"?[^ ]*temp/u7s' <<<"$text"; then
      echo "$f:$line: runs a kill-capable script without an explicit temp --workdir (default \$PWD/temp/u7s is a live stack): ${text:0:100}"
    fi
  done <<<"$hits"

  if ! grep -qE '# limactl-unreachable: ?[^ ]' "$f"; then
    if ! grep -q 'limactl' "$f" || ! grep -qE 'PATH="\$[{A-Za-z_][^":]*:\$PATH"' "$f"; then
      echo "$f:${hits%%$'\t'*}: runs a kill-capable script without a stub limactl first on PATH (needs a limactl stub and PATH=\"\$STUBS:\$PATH\", or a '# limactl-unreachable: <reason>' comment)"
    fi
  fi
}

T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT

# Repository scan: this is the check that runs on every PR.
VIOLATIONS=""
SCANNED=0
while IFS= read -r f; do
  [ "$(basename "$f")" = "$(basename "$0")" ] && continue
  [ "$(basename "$f")" = test-suite-does-not-kill-live-stacks-logic.sh ] && continue
  SCANNED=$(( SCANNED + 1 ))
  v="$(check_file "$f")"
  [ -z "$v" ] || VIOLATIONS+="$v"$'\n'
done < <(find "$DIR" -type f -name 'test-*.sh' | sort)
assert_true "scanned the script tests (a broken discovery would guard nothing)" [ "$SCANNED" -gt 40 ]
if [ -n "$VIOLATIONS" ]; then
  echo "$VIOLATIONS"
  assert_true "every test that runs run-all.sh/reset.sh/u7s-start.sh uses a temp --workdir and a stub limactl" false
else
  assert_true "every test that runs run-all.sh/reset.sh/u7s-start.sh uses a temp --workdir and a stub limactl" true
fi

# Fixtures: the check must fail when either rule is broken, or it guards nothing.
GOOD='RUN_ALL="$REPO/scripts/conformance/run-all.sh"
mkdir -p "$T/bin"; printf "#!/bin/sh\n" > "$T/bin/limactl"
PATH="$T/bin:$PATH" bash "$RUN_ALL" --stack-only --workdir "$T/wd" >out 2>&1'
printf '%s\n' "$GOOD" > "$T/good.sh"
assert_true "fixture with temp --workdir and stub limactl passes" [ -z "$(check_file "$T/good.sh")" ]

printf '%s\n' "${GOOD/ --workdir \"\$T\/wd\"/}" > "$T/no-workdir.sh"
out=$(check_file "$T/no-workdir.sh")
assert_true "dropping --workdir is reported with file and line (a default workdir kills a live stack)" \
  grep -qE "no-workdir\.sh:3: .*--workdir" <<<"$out"

printf '%s\n' "${GOOD/--workdir \"\$T\/wd\"/--workdir \"\$PWD/temp/u7s\"}" > "$T/default-workdir.sh"
assert_true "an explicit but default --workdir is rejected" \
  grep -q "default-workdir.sh:3:" <<<"$(check_file "$T/default-workdir.sh")"

printf '%s\n' 'RESET="$REPO/scripts/conformance/reset.sh"' 'bash "$RESET" --host-only --workdir "$T/wd"' > "$T/real-limactl.sh"
out=$(check_file "$T/real-limactl.sh")
assert_true "no stub limactl on PATH is reported (real limactl reaches live VMs)" \
  grep -q "real-limactl.sh:2: .*limactl" <<<"$out"

printf '%s\n' 'bash scripts/u7s-start.sh --background' > "$T/start.sh"
assert_true "a direct u7s-start.sh path without --workdir is caught" \
  grep -q "start.sh:1: .*--workdir" <<<"$(check_file "$T/start.sh")"

printf '%s\n' '# limactl-unreachable: only parses flags' '# kill-scope-ok: rejects the flag before any kill' 'bash "$REPO/scripts/conformance/run-all.sh" --bogus' > "$T/optout.sh"
assert_true "documented opt-outs pass" [ -z "$(check_file "$T/optout.sh")" ]

printf '%s\n' 'grep -q foo "$REPO/scripts/conformance/run-all.sh"' > "$T/grep-only.sh"
assert_true "reading a script (grep) is not an invocation" [ -z "$(check_file "$T/grep-only.sh")" ]

echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
