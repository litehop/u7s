#!/usr/bin/env bash
# Test for scripts/evacuate-e2e-archive.sh against a fixture repo + linked worktree.
# The script is the only sanctioned write into the mayor checkout, so the refuse cases
# (source outside temp/e2e, traversal, symlink escape, overwrite, main checkout) are what
# keep it from becoming an arbitrary-copy primitive.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT="$REPO/scripts/evacuate-e2e-archive.sh"

PASS=0
FAIL=0
assert() {
  if [ "$2" = "1" ]; then echo "PASS: $1"; PASS=$((PASS + 1)); else echo "FAIL: $1"; FAIL=$((FAIL + 1)); fi
}

tmp="$(realpath "$(mktemp -d)")"
trap 'rm -rf "$tmp"' EXIT
main="$tmp/main"
wt="$tmp/wt"
git init -q "$main"
git -C "$main" -c user.name=t -c user.email=t@t commit -q --allow-empty -m init
git -C "$main" worktree add -q "$wt" -b wt-branch

mkdir -p "$wt/temp/e2e/run1" "$tmp/outside"
echo data > "$wt/temp/e2e/run1/log"
echo tar > "$wt/temp/e2e/run1.tar.gz"
echo secret > "$tmp/outside/secret"
echo secret > "$wt/not-e2e"
ln -s "$tmp/outside" "$wt/temp/e2e/escape"

run() { (cd "$1" && shift && bash "$SCRIPT" "$@") 2>&1; }

out="$(run "$wt" temp/e2e/run1)" && rc=0 || rc=$?
assert "copies a run dir and prints its destination" "$([ "$rc" = 0 ] && [ "$out" = "$main/temp/e2e/run1" ] && [ -f "$main/temp/e2e/run1/log" ] && echo 1 || echo 0)"

run "$wt" temp/e2e/run1.tar.gz >/dev/null && rc=0 || rc=$?
assert "copies a tarball (evidence archives are usually tarred)" "$([ "$rc" = 0 ] && [ -f "$main/temp/e2e/run1.tar.gz" ] && echo 1 || echo 0)"

out="$(run "$wt" temp/e2e/run1)" && rc=0 || rc=$?
assert "refuses an existing destination so earlier evidence is never overwritten" "$([ "$rc" != 0 ] && [[ "$out" == *'already exists'* ]] && echo 1 || echo 0)"

out="$(run "$wt" not-e2e)" && rc=0 || rc=$?
assert "refuses a source outside temp/e2e" "$([ "$rc" != 0 ] && [ ! -e "$main/temp/e2e/not-e2e" ] && echo 1 || echo 0)"

out="$(run "$wt" temp/e2e/../../not-e2e)" && rc=0 || rc=$?
assert "refuses ../ traversal that textually starts in temp/e2e" "$([ "$rc" != 0 ] && [ ! -e "$main/temp/e2e/not-e2e" ] && echo 1 || echo 0)"

out="$(run "$wt" temp/e2e/escape)" && rc=0 || rc=$?
assert "refuses a symlink in temp/e2e pointing outside it" "$([ "$rc" != 0 ] && [ ! -e "$main/temp/e2e/outside" ] && echo 1 || echo 0)"

mkdir -p "$main/temp/e2e/x"
out="$(run "$main" temp/e2e/x)" && rc=0 || rc=$?
assert "refuses to run from the main checkout" "$([ "$rc" != 0 ] && [[ "$out" == *'main checkout'* ]] && echo 1 || echo 0)"

echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
