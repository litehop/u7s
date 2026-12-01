#!/usr/bin/env bash
# Static kill-scope check for the script suite: every test that really executes run-all.sh,
# reset.sh or u7s-start.sh must (1) pass a per-test-unique --workdir (derived from mktemp or $$),
# because the default $PWD/temp/u7s is a parallel worker's live stack and these scripts kill
# by workdir, and (2) have written a stub limactl file and put its directory first on PATH
# before the invocation, because the real limactl reaches live VMs.
# The decoy guard (test-suite-does-not-kill-live-stacks-logic.sh) proves this dynamically but
# stubs limactl itself, so only this check catches a test regressing to the real limactl.
#
# Opt-outs, each with a mandatory reason, apply to ONE invocation: the comment sits on the
# same logical line or in the comment block directly above it, for invocations that exit
# before the relevant kill path:
#   # kill-scope-ok: <reason>          exempts the --workdir rule
#   # limactl-unreachable: <reason>    exempts the limactl-stub rule
#
# Detected forms: direct/bare/relative path, VAR=val and bash/sh/exec/env prefixes, source or
# `.`, timeout/sudo/xargs/nohup/time wrappers, `bash -c '...'`, array commands, and a script
# held in a variable assigned from its path.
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

# Variables in $1 assigned (transitively) from mktemp, one per line.
mktemp_vars() {
  local assigns known=" " n rhs k changed=1
  assigns=$(sed -nE 's/^[[:space:]]*(local |export |declare )?([A-Za-z_][A-Za-z_0-9]*)=(.*)$/\2\t\3/p' "$1")
  while [ "$changed" = 1 ]; do
    changed=0
    while IFS=$'\t' read -r n rhs; do
      [ -n "$n" ] && [[ "$known" != *" $n "* ]] || continue
      if [[ "$rhs" == *mktemp* || "$rhs" == *'$$'* ]]; then
        known+="$n "; changed=1; continue
      fi
      for k in $known; do
        if [[ "$rhs" =~ \$\{?$k([^A-Za-z_0-9]|$) ]]; then known+="$n "; changed=1; break; fi
      done
    done <<<"$assigns"
  done
  tr ' ' '\n' <<<"$known" | grep -v '^$'
}

# Success if the --workdir value in $1 (an invocation) is mktemp-derived; vars in $2.
workdir_unique() {
  local text="$1" vars="$2" val first
  val=$(sed -nE 's/.*--workdir[ =]+("[^"]*"|[^ ]*).*/\1/p' <<<"$text" | head -1)
  val="${val//\"/}"
  [ -n "$val" ] || return 1
  case "$val" in
    *'$(mktemp'*) return 0 ;;
  esac
  first=$(sed -nE 's/^\$\{?([A-Za-z_][A-Za-z_0-9]*).*/\1/p' <<<"$val")
  [ -n "$first" ] && grep -qxF "$first" <<<"$vars"
}

# Success if a stub limactl file was actually written (redirect, cp, ln, install or mv onto the
# stub path; merely naming it, e.g. `echo "$T/bin/limactl" >&2`, does not count) and its directory
# is first on PATH, set in the invoking shell, at line $2 of $1. Subshell groups closed before the
# invocation are dropped, since a PATH set there does not survive.
stub_limactl_before() {
  local f="$1" line="$2" text="$3" head body dirs d lastpath
  head=$(head -n $(( line - 1 )) "$f" | grep -vE "^[[:space:]]*#" | tr -d '{}' | tr -d '"')
  text=$(tr -d '{}' <<<"$text" | tr -d '"')
  body=$(printf '%s\n%s\n' "$head" "$text")
  dirs=$(grep -E '(>>?[[:space:]]*[^ >&]*/limactl([[:space:]]|$)|(cp|ln|install|mv)[[:space:]][^;&|]*[[:space:]][^ ]*/limactl([[:space:]]|$))' <<<"$body" \
    | sed -nE 's#^.*[[:space:]>]([^ >&]*)/limactl([[:space:]]|$).*#\1#p' | sort -u)
  [ -n "$dirs" ] || return 1
  head=$(tr '\n' ' ' <<<"$head" | sed -E -e ':a' -e 's/(^|[^$])\([^()]*\)/\1 /' -e 'ta')
  lastpath=$(printf '%s %s\n' "$head" "$text" | grep -oE 'PATH=[^ ]*:\$PATH' | tail -1)
  [ -n "$lastpath" ] || return 1
  lastpath="${lastpath#PATH=}"
  while IFS= read -r d; do
    [ -n "$d" ] || continue
    case "$lastpath" in "$d":*) return 0 ;; esac
  done <<<"$dirs"
  return 1
}

# Prints "<file>:<line>: <message>" per violation.
check_file() {
  local f="$1" vars tok
  vars=$(grep -E '^[[:space:]]*[A-Za-z_0-9]+=.*(run-all|reset|u7s-start)\.sh[}"]*$' "$f" \
    | sed -E 's/^[[:space:]]*([A-Za-z_]+)=.*/\1/' | sort -u | paste -sd'|' -)
  tok='([^ "()]*/)?(run-all|reset|u7s-start)\.sh'
  [ -n "$vars" ] && tok="($tok|\\\$\\{?($vars)\\}?)"
  local cmd_pos='(^[[:space:]]*((then|do|if|else)[[:space:]]+)?|[;&|(`!][[:space:]]*|[[:space:]](then|do|if|else)[[:space:]]+)'
  local env_pfx='([A-Za-z_0-9]+=("[^"]*"|[^ ]*)[[:space:]]+)*'
  local wrap='((timeout[[:space:]]+(-[^ ]+[[:space:]]+([0-9][0-9a-z.]*[[:space:]]+)?)*[0-9][0-9a-z.]*|sudo|xargs|nohup|command|time|env|exec|bash|sh|source|\.|"?\$\{?[A-Z_]*BASH\}?"?)[[:space:]]+(-[^ ]+[[:space:]]+)*)*'
  local direct="${cmd_pos}${env_pfx}${wrap}\"?${tok}\"?([[:space:]]|\$)"

  local hits
  hits=$(INVOKE_RE="$direct" awk '
    BEGIN { re = ENVIRON["INVOKE_RE"] }
    /^[[:space:]]*#/ { prev = prev $0 "\n"; next }
    {
      cur = cur $0
      if ($0 ~ /\\$/) { sub(/\\$/, "", cur); if (!start) start = NR; next }
      if (!start) start = NR
      code = cur
      sub(/[[:space:]]+#.*$/, "", code)
      if (code ~ re) {
        okw = (cur ~ /# kill-scope-ok: ?[^ ]/ || prev ~ /# kill-scope-ok: ?[^ ]/)
        okl = (cur ~ /# limactl-unreachable: ?[^ ]/ || prev ~ /# limactl-unreachable: ?[^ ]/)
        print start "\t" okw "\t" okl "\t" cur
      }
      cur = ""; start = 0; prev = ""
    }' "$f")
  [ -n "$hits" ] || return 0

  local mkvars line okw okl text
  mkvars=$(mktemp_vars "$f")
  while IFS=$'\t' read -r line okw okl text; do
    if [ "$okw" != 1 ] && ! workdir_unique "$text" "$mkvars"; then
      echo "$f:$line: runs a kill-capable script without a per-test-unique --workdir (needs a mktemp-derived path; the default \$PWD/temp/u7s is a live stack): ${text:0:100}"
    fi
    if [ "$okl" != 1 ] && ! stub_limactl_before "$f" "$line" "$text"; then
      echo "$f:$line: runs a kill-capable script without a stub limactl file written and its directory first on PATH before the call (or add '# limactl-unreachable: <reason>' above it): ${text:0:100}"
    fi
  done <<<"$hits"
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
  assert_true "every test that runs run-all.sh/reset.sh/u7s-start.sh uses a unique temp --workdir and a stub limactl" false
else
  assert_true "every test that runs run-all.sh/reset.sh/u7s-start.sh uses a unique temp --workdir and a stub limactl" true
fi

# Fixtures: each rule must fail when broken, or it guards nothing.
GOOD='T=$(mktemp -d)
RUN_ALL="$REPO/scripts/conformance/run-all.sh"
mkdir -p "$T/bin"; printf "#!/bin/sh\n" > "$T/bin/limactl"
PATH="$T/bin:$PATH" bash "$RUN_ALL" --stack-only --workdir "$T/wd" >out 2>&1'
fx() { printf '%s\n' "$2" > "$T/$1.sh"; check_file "$T/$1.sh"; }
flagged() { grep -qE "$2" <<<"$1"; }
not() { ! "$@"; }

assert_true "fixture with mktemp workdir and a stub limactl passes" [ -z "$(fx good "$GOOD")" ]

out=$(fx no-workdir "${GOOD/ --workdir \"\$T\/wd\"/}")
assert_true "dropping --workdir is reported with file and line" flagged "$out" 'no-workdir\.sh:4: .*--workdir'

out=$(fx default-workdir "${GOOD/--workdir \"\$T\/wd\"/--workdir \"\$PWD/temp/u7s\"}")
assert_true "an explicit but default --workdir is rejected" flagged "$out" 'default-workdir\.sh:4: .*--workdir'

out=$(fx shared-workdir "${GOOD/--workdir \"\$T\/wd\"/--workdir /var/tmp/shared}")
assert_true "a shared absolute --workdir outside temp/u7s is rejected (not per-test-unique)" flagged "$out" 'shared-workdir\.sh:4: .*--workdir'

out=$(fx unset-workdir "${GOOD/--workdir \"\$T\/wd\"/--workdir \"\$WD\"}")
assert_true "an --workdir variable never derived from mktemp is rejected" flagged "$out" 'unset-workdir\.sh:4: .*--workdir'

CHAIN='T=$(mktemp -d)
BASE="$T/sandbox"
WD="$BASE/wd"
mkdir -p "$T/bin"; printf "#!/bin/sh\n" > "$T/bin/limactl"
PATH="$T/bin:$PATH" bash "$REPO/scripts/conformance/run-all.sh" --workdir "$WD"'
assert_true "a workdir derived transitively from mktemp passes" [ -z "$(fx chain "$CHAIN")" ]

out=$(fx real-limactl "$(printf '%s\n' 'T=$(mktemp -d)' 'RESET="$REPO/scripts/conformance/reset.sh"' 'bash "$RESET" --host-only --workdir "$T/wd"')")
assert_true "no stub limactl on PATH is reported (real limactl reaches live VMs)" flagged "$out" 'real-limactl\.sh:3: .*limactl'

out=$(fx comment-only "$(printf '%s\n' 'T=$(mktemp -d)' '# limactl is stubbed elsewhere' 'PATH="$T/bin:$PATH"' 'bash "$REPO/scripts/conformance/run-all.sh" --workdir "$T/wd"')")
assert_true "a limactl comment plus a PATH prepend without a stub file is rejected" flagged "$out" 'comment-only\.sh:4: .*limactl'

out=$(fx stub-after "$(printf '%s\n' 'T=$(mktemp -d)' 'PATH="$T/bin:$PATH" bash "$REPO/scripts/conformance/run-all.sh" --workdir "$T/wd"' 'printf x > "$T/bin/limactl"')")
assert_true "a stub written only after the invocation does not count" flagged "$out" 'stub-after\.sh:2: .*limactl'

out=$(fx stub-not-first "$(printf '%s\n' 'T=$(mktemp -d)' 'printf x > "$T/bin/limactl"' 'PATH="$T/bin:$PATH"' 'PATH="$T/other:$PATH"' 'bash "$REPO/scripts/conformance/run-all.sh" --workdir "$T/wd"')")
assert_true "a stub directory pushed behind another PATH entry is not first" flagged "$out" 'stub-not-first\.sh:5: .*limactl'

out=$(fx echo-not-write "$(printf '%s\n' 'T=$(mktemp -d)' 'echo "$T/bin/limactl" >&2' 'PATH="$T/bin:$PATH" bash "$REPO/scripts/conformance/run-all.sh" --workdir "$T/wd"')")
assert_true "echoing the stub path to stderr is not writing a stub" flagged "$out" 'echo-not-write\.sh:3: .*limactl'

out=$(fx subshell-path "$(printf '%s\n' 'T=$(mktemp -d)' 'printf x > "$T/bin/limactl"' '( PATH="$T/bin:$PATH"; true )' 'bash "$REPO/scripts/conformance/run-all.sh" --workdir "$T/wd"')")
assert_true "a PATH set in a closed subshell does not reach the invocation" flagged "$out" 'subshell-path\.sh:4: .*limactl'

out=$(fx subshell-invocation "$(printf '%s\n' 'T=$(mktemp -d)' 'printf x > "$T/bin/limactl"' '( PATH="$T/bin:$PATH"; bash "$REPO/scripts/conformance/run-all.sh" --workdir "$T/wd" )')")
assert_true "a PATH set inside the subshell that runs the invocation counts" [ -z "$out" ]

out=$(fx start "$(printf '%s\n' 'T=$(mktemp -d)' 'bash scripts/u7s-start.sh --background')")
assert_true "a direct u7s-start.sh path without --workdir is caught" flagged "$out" 'start\.sh:2: .*--workdir'

PER_INV='T=$(mktemp -d)
# limactl-unreachable: only parses flags
# kill-scope-ok: rejects the flag before any kill
bash "$REPO/scripts/conformance/run-all.sh" --bogus
bash "$REPO/scripts/conformance/run-all.sh" --other'
out=$(fx per-invocation "$PER_INV")
assert_true "an opt-out exempts only the invocation it sits above" \
  [ "$(grep -c 'per-invocation\.sh:' <<<"$out")" = 2 ] && flagged "$out" 'per-invocation\.sh:5: .*--workdir' && flagged "$out" 'per-invocation\.sh:5: .*limactl'
assert_true "the opted-out invocation itself is not flagged" not flagged "$out" 'per-invocation\.sh:4:'

out=$(fx optout-inline "$(printf '%s\n' 'T=$(mktemp -d)' 'bash "$REPO/scripts/conformance/run-all.sh" --bogus # kill-scope-ok: bad flag exits early # limactl-unreachable: same')")
assert_true "same-line opt-outs pass" [ -z "$out" ]

out=$(fx reasonless "$(printf '%s\n' 'T=$(mktemp -d)' '# kill-scope-ok:' 'bash "$REPO/scripts/conformance/run-all.sh" --bogus')")
assert_true "an opt-out without a reason does not exempt" flagged "$out" 'reasonless\.sh:3:'

assert_true "a script name inside a trailing comment is not an invocation" \
  [ -z "$(fx comment-mention 'mkdir -p "$D"  # first run (u7s-start.sh line ~116)')" ]

assert_true "reading a script (grep) is not an invocation" \
  [ -z "$(fx grep-only 'grep -q foo "$REPO/scripts/conformance/run-all.sh"')" ]

# Invocation forms: each must be detected as a kill-capable call (workdir rule fires).
form() { # name, line
  local out
  out=$(fx "form-$1" "$(printf '%s\n' 'T=$(mktemp -d)' 'RUN_ALL="$REPO/scripts/conformance/run-all.sh"' "$2")")
  assert_true "detects $1 form" flagged "$out" "form-$1\\.sh:3: .*--workdir"
}
form source 'source "$RUN_ALL" --stack-only'
form dot '. "$REPO/scripts/conformance/run-all.sh"'
form timeout 'timeout 60 bash "$RUN_ALL" --stack-only'
form timeout-flag 'timeout -k 5 60 "$RUN_ALL" --stack-only'
form sudo 'sudo bash "$REPO/scripts/conformance/reset.sh" --host-only'
form xargs 'echo x | xargs -n1 bash "$REPO/scripts/conformance/run-all.sh"'
form nohup 'nohup "$RUN_ALL" --stack-only &'
form bash-c 'bash -c "$REPO/scripts/conformance/run-all.sh --stack-only"'
form bash-c-single "bash -c 'cd x && \"\$REPO/scripts/conformance/reset.sh\" --host-only'"
form array 'CMD=(bash "$REPO/scripts/conformance/run-all.sh" --stack-only)'
form bare-after-cd 'cd "$REPO/scripts/conformance" && run-all.sh --stack-only'
form bare-semicolon 'cd "$REPO/scripts/conformance"; ./reset.sh --host-only'

echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
