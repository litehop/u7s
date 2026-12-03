#!/usr/bin/env bash
# PreToolUse hook for Edit|Write|MultiEdit. Rejects edits to ai/dashboard.md that add a
# hand-typed wall-clock time; the updated: line is stamped by stamp-dashboard-updated.sh.
# Times inside BEGIN AUTO/END AUTO sections and on the updated: line are ignored (the
# tick script writes those directly, never through the Edit tool). A time that
# already exists in the replaced text is not "added", so edits that remove or merely
# touch a stale time are allowed.
set -euo pipefail

INPUT=$(cat)
FILE_PATH=$(printf '%s' "$INPUT" | jq -r '.tool_input.file_path // empty')
case "$FILE_PATH" in
  ai/dashboard.md | */ai/dashboard.md) ;;
  *) exit 0 ;;
esac

NEW=$(printf '%s' "$INPUT" | jq -r '[.tool_input.new_string?, .tool_input.content?, (.tool_input.edits[]?.new_string?)] | map(select(. != null)) | join("\n")')
OLD=$(printf '%s' "$INPUT" | jq -r '[.tool_input.old_string?, (.tool_input.edits[]?.old_string?)] | map(select(. != null)) | join("\n")')
if [ "$(printf '%s' "$INPUT" | jq -r '.tool_name // empty')" = "Write" ] && [ -f "$FILE_PATH" ]; then
  OLD=$(cat "$FILE_PATH")
fi

strip() {
  awk '
    /<!-- BEGIN AUTO/ { skip = 1 }
    !skip && !/^updated:/ { print }
    /<!-- END AUTO/ { skip = 0 }
  '
}

times() {
  strip | { grep -oE '[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}|(^|[^0-9:])[0-2]?[0-9]:[0-5][0-9]( ?JST| ?UTC|Z)' || true; } | sed -E 's/^[^0-9]//' | sort -u
}

ADDED=$(comm -23 <(printf '%s\n' "$NEW" | times) <(printf '%s\n' "$OLD" | times))
if [ -n "$ADDED" ]; then
  printf 'ai/dashboard.md timestamps are hook-owned: do not type wall-clock times. The updated: line is stamped automatically; put event times in the bead/PR, where bd and GitHub record them.\n' >&2
  exit 2
fi
exit 0
