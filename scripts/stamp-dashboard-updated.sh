#!/usr/bin/env bash
# PostToolUse hook for Edit|Write|MultiEdit. After any edit to ai/dashboard.md, rewrites the
# frontmatter updated: line to the current JST time, so the mayor never types it. Touches
# nothing else; does nothing when the file has no frontmatter updated: line.
set -euo pipefail

FILE_PATH=$(jq -r '.tool_input.file_path // empty')
case "$FILE_PATH" in
  ai/dashboard.md | */ai/dashboard.md) ;;
  *) exit 0 ;;
esac
[ -f "$FILE_PATH" ] || exit 0

STAMP=$(TZ=Asia/Tokyo date '+%Y-%m-%dT%H:%M JST')
TMP=$(mktemp)
trap 'rm -f "$TMP"' EXIT
awk -v stamp="$STAMP" '
  NR == 1 { fm = ($0 == "---") }
  NR > 1 && fm && $0 == "---" { fm = 0 }
  fm && /^updated:/ { print "updated: " stamp; next }
  { print }
' "$FILE_PATH" > "$TMP"
cmp -s "$TMP" "$FILE_PATH" || cat "$TMP" > "$FILE_PATH"
exit 0
