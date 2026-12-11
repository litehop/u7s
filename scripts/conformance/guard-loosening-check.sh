#!/usr/bin/env bash
# Compares the pinned conformance inputs in the working tree with a base ref and fails only on
# mechanically detectable loosening of a locked target; those changes need the operator's OK.
# Tightening and neutral changes pass. 06-run-sonobuoy.sh and kcm-mode.sh carry pass/fail logic
# that cannot be judged mechanically: a notice asks the reviewer to state loosen/tighten/neutral.
#
# Usage: scripts/conformance/guard-loosening-check.sh --base <ref> [--root <dir>]
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BASE=""
while [ $# -gt 0 ]; do
  case "$1" in
    --base) BASE="$2"; shift 2 ;;
    --root) ROOT="$2"; shift 2 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
[ -n "$BASE" ] || { echo "usage: $0 --base <ref> [--root <dir>]" >&2; exit 2; }
git -C "$ROOT" rev-parse --verify --quiet "$BASE^{commit}" >/dev/null \
  || { echo "guard-loosening-check: unknown base ref: $BASE" >&2; exit 2; }

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
LOOSE=0
loosened() { echo "LOOSENS $1: $2" >&2; LOOSE=1; }

# Writes the base version to $TMP/base, returns 1 if the file is new (nothing to loosen).
load_base() { git -C "$ROOT" show "$BASE:$1" > "$TMP/base" 2>/dev/null; }
load_head() { [ -f "$ROOT/$1" ] || { loosened "$1" "file deleted"; return 1; }; }
body() { grep -v -E '^[[:space:]]*(#|$)' "$1" | sort -u || true; }
# file<TAB>focus per entry of the focus registry.
focus_pairs() {
  awk '/^- file:/ { sub(/^- file:[ \t]*/, ""); f = $0 }
       /^[ \t]+focus:/ { sub(/^[ \t]+focus:[ \t]*/, ""); print f "\t" $0 }' "$1" | sort
}

f=scripts/conformance/kcm-baseline-specs.txt
if load_base "$f" && load_head "$f"; then
  removed="$(comm -23 <(body "$TMP/base") <(body "$ROOT/$f") | wc -l | tr -d ' ')"
  [ "$removed" -eq 0 ] || loosened "$f" "$removed spec line(s) removed (first: $(comm -23 <(body "$TMP/base") <(body "$ROOT/$f") | head -1))"
fi

f=scripts/conformance/disruptive-specs.txt
if load_base "$f" && load_head "$f"; then
  removed="$(comm -23 <(body "$TMP/base") <(body "$ROOT/$f") | wc -l | tr -d ' ')"
  [ "$removed" -eq 0 ] || loosened "$f" "$removed disruptive spec row(s) removed (first: $(comm -23 <(body "$TMP/base") <(body "$ROOT/$f") | head -1 | cut -c1-80))"
fi

f=scripts/conformance/kcm-baseline-failures.txt
if load_base "$f" && load_head "$f"; then
  added="$(comm -13 <(body "$TMP/base") <(body "$ROOT/$f"))"
  [ -z "$added" ] || loosened "$f" "expected failure(s) added: $(echo "$added" | head -3 | tr '\n' '|')"
fi

f=scripts/conformance/kcm-pod-bytes.txt
if load_base "$f" && load_head "$f"; then
  old="$(grep -v -E '^[[:space:]]*(#|$)' "$TMP/base" | head -1 | tr -d '[:space:]')"
  new="$(grep -v -E '^[[:space:]]*(#|$)' "$ROOT/$f" | head -1 | tr -d '[:space:]')"
  if ! [[ "$old" =~ ^[0-9]+$ && "$new" =~ ^[0-9]+$ ]]; then
    loosened "$f" "first non-comment line is not an integer (base '$old', now '$new')"
  elif [ "$new" -gt "$old" ]; then
    loosened "$f" "bytes per pod budget raised $old -> $new"
  fi
fi

f=.githooks/sensitive-conformance-focus.yaml
if load_base "$f" && load_head "$f"; then
  focus_pairs "$TMP/base" > "$TMP/base.pairs"
  focus_pairs "$ROOT/$f" > "$TMP/head.pairs"
  while IFS=$'\t' read -r file focus; do
    new="$(awk -F'\t' -v k="$file" '$1 == k { print $2; found = 1 } END { exit !found }' "$TMP/head.pairs")" \
      || { loosened "$f" "guarded file entry removed: $file"; continue; }
    [ "$new" = "$focus" ] || loosened "$f" "focus changed for $file (cannot be judged tighter mechanically)"
  done < "$TMP/base.pairs"
fi

f=scripts/conformance/sonobuoy-plugin-e2e.yaml
if load_base "$f" && load_head "$f"; then
  cmp -s "$TMP/base" "$ROOT/$f" || loosened "$f" "content changed (focus, skip, command or image cannot be judged mechanically)"
fi

f=scripts/conformance/guard.sha256
if load_base "$f" && load_head "$f"; then
  gone="$(comm -23 <(awk '{print $2}' "$TMP/base" | sort -u) <(awk '{print $2}' "$ROOT/$f" | sort -u) | head -1)"
  [ -z "$gone" ] || loosened "$f" "pin line removed for $gone"
fi

# The check, its test, its workflow and the pin tooling define what counts as loosening.
for f in scripts/conformance/guard-loosening-check.sh scripts/conformance/test-guard-loosening-logic.sh \
  .github/workflows/guard-loosening.yaml scripts/conformance/guard-check.sh; do
  if load_base "$f" && load_head "$f"; then
    cmp -s "$TMP/base" "$ROOT/$f" || loosened "$f" "guard tooling changed (a PINNED list removal included)"
  fi
done

for f in scripts/conformance/06-run-sonobuoy.sh scripts/conformance/kcm-mode.sh; do
  if ! git -C "$ROOT" diff --quiet "$BASE" -- "$f" 2>/dev/null; then
    echo "NOTICE $f changed: not judged mechanically; the reviewer must state loosen/tighten/neutral for it." >&2
  fi
done

if [ "$LOOSE" -ne 0 ]; then
  echo "guard-loosening-check: loosening of a locked conformance target detected; needs the operator's OK" >&2
  exit 1
fi
echo "guard-loosening-check: no mechanically detectable loosening vs $BASE"
