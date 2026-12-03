#!/usr/bin/env bash
# Unit test for scripts/guard-dashboard-timestamps.sh (PreToolUse) and
# scripts/stamp-dashboard-updated.sh (PostToolUse). Runs the real scripts with
# hook-shaped JSON on stdin.
#
# Why: the mayor kept typing estimated future wall-clock times into ai/dashboard.md;
# the operator then reads a wrong "last updated". The clock must be hook-owned.
set -uo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
GUARD="$REPO/scripts/guard-dashboard-timestamps.sh"
STAMP="$REPO/scripts/stamp-dashboard-updated.sh"

PASS=0
FAIL=0
assert() {
  if [ "$2" = "1" ]; then echo "PASS: $1"; PASS=$((PASS + 1)); else echo "FAIL: $1"; FAIL=$((FAIL + 1)); fi
}

SANDBOX=$(mktemp -d)
trap 'rm -rf "$SANDBOX"' EXIT
mkdir -p "$SANDBOX/ai"
DASH="$SANDBOX/ai/dashboard.md"
OTHER="$SANDBOX/ai/other.md"

edit_json() { # file old new
  jq -n --arg f "$1" --arg o "$2" --arg n "$3" '{tool_name: "Edit", tool_input: {file_path: $f, old_string: $o, new_string: $n}}'
}
guard_rc() { printf '%s' "$1" | bash "$GUARD" >/dev/null 2>"$SANDBOX/err"; echo $?; }

# --- PreToolUse guard ---
rc=$(guard_rc "$(edit_json "$DASH" "x" "done (operator 16:15 JST)")")
assert "guard rejects 'HH:MM JST' (estimated times mislead the operator)" "$([ "$rc" = 2 ] && echo 1 || echo 0)"
assert "guard message says timestamps are hook-owned" "$(grep -q 'timestamps are hook-owned' "$SANDBOX/err" && echo 1 || echo 0)"

rc=$(guard_rc "$(edit_json "$DASH" "x" "at 2026-12-03T16:15 merged")")
assert "guard rejects ISO datetime with time" "$([ "$rc" = 2 ] && echo 1 || echo 0)"

rc=$(guard_rc "$(edit_json "$DASH" "x" "at 09:05Z merged")")
assert "guard rejects HH:MMZ" "$([ "$rc" = 2 ] && echo 1 || echo 0)"

rc=$(guard_rc "$(edit_json "$DASH" "x" "closed 2026-12-03")")
assert "guard allows date without time" "$([ "$rc" = 0 ] && echo 1 || echo 0)"

rc=$(guard_rc "$(edit_json "$DASH" "old (16:15 JST) text" "old text")")
assert "guard allows an edit that removes a stale time" "$([ "$rc" = 0 ] && echo 1 || echo 0)"

rc=$(guard_rc "$(edit_json "$DASH" "a (16:15 JST)" "b (16:15 JST)")")
assert "guard allows editing a line whose existing time is unchanged" "$([ "$rc" = 0 ] && echo 1 || echo 0)"

rc=$(guard_rc "$(edit_json "$DASH" "x" "<!-- BEGIN AUTO: prs -->
merged 16:15 JST
<!-- END AUTO: prs -->")")
assert "guard ignores AUTO sections" "$([ "$rc" = 0 ] && echo 1 || echo 0)"

rc=$(guard_rc "$(jq -n --arg f "$DASH" '{tool_name:"Write", tool_input:{file_path:$f, content:"---\nupdated: 2026-12-03T01:36 JST\n---\nbody\n"}}')")
assert "guard ignores the updated: line in a Write" "$([ "$rc" = 0 ] && echo 1 || echo 0)"

rc=$(guard_rc "$(jq -n --arg f "$DASH" '{tool_name:"MultiEdit", tool_input:{file_path:$f, edits:[{old_string:"a",new_string:"b"},{old_string:"c",new_string:"at 4:05 UTC"}]}}')")
assert "guard checks every MultiEdit edit" "$([ "$rc" = 2 ] && echo 1 || echo 0)"

rc=$(guard_rc "$(edit_json "$OTHER" "x" "at 16:15 JST")")
assert "guard ignores non-dashboard files" "$([ "$rc" = 0 ] && echo 1 || echo 0)"

# --- PostToolUse stamp ---
printf -- '---\nupdated: 2000-01-01T00:00 JST\n---\nbody 1\nupdated: keep me\n' > "$DASH"
stamp_json() { jq -n --arg f "$1" '{tool_name: "Edit", tool_input: {file_path: $f}}'; }
stamp_json "$DASH" | bash "$STAMP"
line=$(sed -n 2p "$DASH")
assert "stamp rewrites updated: to JST now" "$(printf '%s' "$line" | grep -qE '^updated: [0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2} JST$' && [ "$line" != "updated: 2000-01-01T00:00 JST" ] && echo 1 || echo 0)"
assert "stamp leaves every other line alone (body 'updated:' included)" "$([ "$(sed -n '1p;3,$p' "$DASH")" = "$(printf -- '---\n---\nbody 1\nupdated: keep me')" ] && echo 1 || echo 0)"

before=$(cat "$DASH")
stamp_json "$DASH" | bash "$STAMP"
assert "stamp is idempotent within the same minute" "$([ "$(cat "$DASH")" = "$before" ] && echo 1 || echo 0)"

printf 'no frontmatter\nupdated: x\n' > "$DASH"
stamp_json "$DASH" | bash "$STAMP"
assert "stamp adds nothing without frontmatter" "$([ "$(cat "$DASH")" = "$(printf 'no frontmatter\nupdated: x')" ] && echo 1 || echo 0)"

printf -- '---\nupdated: 2000-01-01T00:00 JST\n---\n' > "$OTHER"
stamp_json "$OTHER" | bash "$STAMP"
assert "stamp ignores non-dashboard files" "$([ "$(sed -n 2p "$OTHER")" = "updated: 2000-01-01T00:00 JST" ] && echo 1 || echo 0)"

echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
